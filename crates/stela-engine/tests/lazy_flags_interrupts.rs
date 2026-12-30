//! Architectural flags at a native loop's budget exit, exception entry and ERET.
#![cfg(all(
    feature = "test-support",
    feature = "std",
    target_arch = "x86_64",
    target_os = "linux"
))]

use anyhow::Result;
use stela_compiler::{
    GuestAddress, GuestState, Options, TargetCpu,
    block::{BlockProfile, CompilationPlan, Features, MAX_BLOCK_INSTRUCTIONS},
    x86_64::NativeSystem,
};
use stela_engine::machine::{DeviceError, Devices, Host, Lines, Machine, Stop,
    exception::Pstate, system::Register};

#[path = "support/store_host.rs"]
#[allow(dead_code, reason = "this test uses only the interrupt-side host fixture")]
mod store_host;
use store_host::{Mapping, NativeHost, machine_with_devices};

const PROGRAM: [u32; 8] = [
    0xb100_0400, // adds x0,x0,#1
    0xeb09_001f, // cmp x0,x9
    0x5400_0040, // b.eq to the subs
    0x9100_054a, // add x10,x10,#1
    0xf100_0442, // subs x2,x2,#1
    0x54ff_ff61, // b.ne to the adds
    0xf100_043f, // cmp x1,#1
    0xd420_0000, // brk #0
];
const SENTINEL: u32 = 0xb000_0000;
const FLAGS: u64 = 0xf000_0000;
const ITERATIONS: u64 = MAX_BLOCK_INSTRUCTIONS as u64 + 1;

#[derive(Default)]
struct TestLines {
    irq: bool,
}

impl Devices for TestLines {
    fn read(&mut self, _: usize, _: u64, _: u8, _: u64) -> Result<u64, DeviceError> {
        Err(DeviceError::NoDevice)
    }

    fn write(&mut self, _: usize, _: u64, _: u8, _: u64, _: u64) -> Result<(), DeviceError> {
        Err(DeviceError::NoDevice)
    }

    fn lines(&mut self, _: usize, _: u64) -> Lines {
        Lines { irq: self.irq, ..Lines::default() }
    }
}

type Fixture = Machine<NativeHost, TestLines>;

const PROGRAM_JOIN_READS: [u32; 9] = [
    0xb100_0400, // adds x0,x0,#1
    0xeb09_001f, // cmp x0,x9
    0x5400_0040, // b.eq to the csinc
    0x9100_054a, // add x10,x10,#1
    0x9a8b_156b, // csinc x11,x11,x11,ne (cinc x11,x11,eq)
    0xf100_0442, // subs x2,x2,#1
    0x54ff_ff41, // b.ne to the adds
    0xf100_043f, // cmp x1,#1
    0xd420_0000, // brk #0
];

fn new_machine(code: &Mapping, data: &Mapping, loops: bool, joined: bool, timer: bool) -> Result<Fixture> {
    new_machine_for(code, data, &PROGRAM, loops, joined, timer)
}

fn new_machine_for(
    code: &Mapping,
    data: &Mapping,
    words: &[u32],
    loops: bool,
    joined: bool,
    timer: bool,
) -> Result<Fixture> {
    let pstate = Pstate { el: 1, sp: true, daif: 0, ..Pstate::reset(1) };
    let mut machine = machine_with_devices(
        code, data, words, TargetCpu::detect(), TestLines::default(), pstate,
    )?;
    machine.set_regions(false);
    machine.set_self_loops(loops);
    machine.cpu.state.x[0] = u64::MAX - 2;
    machine.cpu.state.x[2] = ITERATIONS;
    machine.cpu.state.x[9] = if joined { u64::MAX - 1 } else { ITERATIONS };
    machine.cpu.state.nzcv = SENTINEL;
    if timer {
        machine.cpu.registers.set(Register::CNTV_CVAL_EL0, 0, 10);
        machine.cpu.registers.set(Register::CNTV_CTL_EL0, 0, 1);
    }
    Ok(machine)
}

fn assert_architecture(fast: &Fixture, reference: &Fixture) {
    assert_eq!(fast.cpu.pc, reference.cpu.pc);
    assert_eq!(fast.cpu.retired, reference.cpu.retired);
    let actual = &fast.cpu.state;
    let expected = &reference.cpu.state;
    assert_eq!(actual.x, expected.x);
    assert_eq!(actual.v, expected.v);
    assert_eq!(actual.sp, expected.sp);
    assert_eq!(actual.nzcv, expected.nzcv);
}

fn vector_for(machine: &Fixture, timer: bool) -> u64 {
    let vector = machine.cpu.registers.get(Register::VBAR_EL1, 0);
    vector + if timer { 0x300 } else { 0x280 }
}

fn take_interrupt(machine: &mut Fixture, timer: bool, pc: u64) -> (u64, u64) {
    let vector = vector_for(machine, timer);
    let handler = [
        0xd538_4014u32, // mrs x20,spsr_el1
        0xd538_4035,    // mrs x21,elr_el1
        0xeb1f_03ff,    // cmp xzr,xzr; distinct handler flags
        if timer { 0xd51b_e33f } else { 0xd503_201f }, // msr cntv_ctl_el0,xzr or nop
        0xd69f_03e0,    // eret
    ];
    let handler: Vec<_> = handler.into_iter().flat_map(u32::to_le_bytes).collect();
    assert!(machine.host.write_ram(vector, &handler));
    if timer {
        machine.host.advance_to(10);
    } else {
        machine.devices.irq = true;
    }
    let retired = machine.cpu.retired;
    machine.set_breakpoints(&[vector]);
    assert_eq!(
        machine.run(machine.statistics.blocks + 16),
        Stop::Breakpoint(vector),
        "timer={timer}: interrupt before the next loop instruction"
    );
    assert_eq!(machine.cpu.retired, retired);
    let saved = machine.cpu.registers.get(Register::SPSR_EL1, 0);
    assert_eq!(saved & FLAGS, 0x2000_0000);
    assert_eq!(saved & 0x1f, 5); // EL1h
    assert_eq!(machine.cpu.registers.get(Register::ELR_EL1, 0), pc);

    // The test device acknowledges the external level once entry is visible.
    machine.devices.irq = false;
    let eret = vector + 16;
    machine.set_breakpoints(&[eret]);
    assert_eq!(machine.run(machine.statistics.blocks + 16), Stop::Breakpoint(eret));
    let seen = (machine.cpu.state.x[20], machine.cpu.state.x[21]);
    assert_eq!(seen, (saved, pc));
    assert_eq!(machine.cpu.state.nzcv, 0x6000_0000);
    if timer {
        assert_eq!(machine.cpu.registers.get(Register::CNTV_CTL_EL0, 0) & 1, 0);
    }

    machine.set_breakpoints(&[pc]);
    assert_eq!(machine.run(machine.statistics.blocks + 16), Stop::Breakpoint(pc));
    assert_eq!(u64::from(machine.cpu.state.nzcv), saved & FLAGS);
    assert_eq!(machine.cpu.pstate.el, 1);
    seen
}

#[test]
fn native_loop_budget_preserves_flags_through_irq_fiq_and_eret() -> Result<()> {
    let code = Mapping::new()?;
    let data = Mapping::new()?;
    for timer in [false, true] {
        for joined in [false, true] {
            let mut fast = new_machine(&code, &data, true, joined, timer)?;
            let mut reference = new_machine(&code, &data, false, joined, timer)?;
            assert_eq!(fast.run(1), Stop::Budget);
            let cut = fast.cpu.retired;
            assert_eq!(fast.cpu.pc, code.0);
            assert!(cut > PROGRAM.len() as u64, "one budgeted block did not run a native loop");
            let iterations = ITERATIONS - fast.cpu.state.x[2];
            assert!(iterations > 1 && iterations < ITERATIONS);
            // The true inner branch skips exactly one increment.
            assert_eq!(fast.cpu.state.x[10], iterations - u64::from(joined));
            assert_eq!(fast.cpu.state.nzcv, 0x2000_0000);

            while reference.cpu.retired < cut {
                assert_eq!(reference.run(reference.statistics.blocks + 1), Stop::Budget);
            }
            assert_architecture(&fast, &reference);
            assert_eq!(
                take_interrupt(&mut fast, timer, code.0),
                take_interrupt(&mut reference, timer, code.0),
            );
            assert_architecture(&fast, &reference);

            let finish = code.0 + (PROGRAM.len() as u64 - 1) * 4;
            for machine in [&mut fast, &mut reference] {
                machine.set_breakpoints(&[finish]);
                assert_eq!(
                    machine.run(machine.statistics.blocks + 4 * ITERATIONS),
                    Stop::Breakpoint(finish)
                );
            }
            assert_architecture(&fast, &reference);
            assert_eq!(fast.cpu.state.x[2], 0);
        }
    }
    Ok(())
}


fn count_nzcv_stores(code: &[u8]) -> usize {
    let offset = (core::mem::offset_of!(GuestState, nzcv) as u32).to_le_bytes();
    // `flag_word::store_captured`: mov word ptr [rdi + offset_of!(GuestState, nzcv)], ax
    let pattern16 = [0x66, 0x89, 0x87, offset[0], offset[1], offset[2], offset[3]];
    // `flag_word::store`: mov dword ptr [rdi + offset_of!(GuestState, nzcv)], eax
    let pattern32 = [0x89, 0x87, offset[0], offset[1], offset[2], offset[3]];
    let stores16 = code.windows(pattern16.len()).filter(|w| *w == pattern16).count();
    let stores32 = code.windows(pattern32.len()).filter(|w| *w == pattern32).count();
    let unprefixed32 = stores32.saturating_sub(stores16);
    stores16 + unprefixed32
}

#[test]
fn join_overwriting_nzcv_emits_fewer_flag_stores_than_join_reading_nzcv() -> Result<()> {
    let options = Options::new(BlockProfile::new(Features::SYSTEM_MODE), TargetCpu::detect())
        .with_native_system(NativeSystem {
            self_loops: true,
            ..NativeSystem::NONE
        });

    let src_overwrites: Vec<u8> = PROGRAM[..6].iter().flat_map(|w| w.to_le_bytes()).collect();
    let src_reads: Vec<u8> = PROGRAM_JOIN_READS[..7].iter().flat_map(|w| w.to_le_bytes()).collect();

    let compiled_overwrites =
        CompilationPlan::new(&src_overwrites, GuestAddress(0x1000), &options)?.compile()?;
    let compiled_reads =
        CompilationPlan::new(&src_reads, GuestAddress(0x1000), &options)?.compile()?;

    assert!(compiled_overwrites.self_loop, "join-overwrites-NZCV variant did not compile as self-loop");
    assert!(compiled_reads.self_loop, "join-reads-NZCV variant did not compile as self-loop");

    let overwrites_stores = count_nzcv_stores(&compiled_overwrites.native.x86_64_code);
    let reads_stores = count_nzcv_stores(&compiled_reads.native.x86_64_code);
    eprintln!(
        "PR65 machine-code NZCV stores: join_overwrites={overwrites_stores}, join_reads={reads_stores}"
    );
    assert!(reads_stores > 0, "expected join-reads-NZCV to store GuestState.nzcv");
    assert!(
        overwrites_stores < reads_stores,
        "expected join-overwrites-NZCV ({overwrites_stores}) < join-reads-NZCV ({reads_stores})"
    );
    Ok(())
}

#[test]
fn join_reading_nzcv_preserves_flags_and_reader_through_irq_fiq_and_eret() -> Result<()> {
    let code = Mapping::new()?;
    let data = Mapping::new()?;
    for timer in [false, true] {
        for joined in [false, true] {
            let mut fast = new_machine_for(&code, &data, &PROGRAM_JOIN_READS, true, joined, timer)?;
            let mut reference =
                new_machine_for(&code, &data, &PROGRAM_JOIN_READS, false, joined, timer)?;
            assert_eq!(fast.run(1), Stop::Budget);
            let cut = fast.cpu.retired;
            assert_eq!(fast.cpu.pc, code.0);
            assert!(cut > PROGRAM_JOIN_READS.len() as u64);
            let iterations = ITERATIONS - fast.cpu.state.x[2];
            assert!(iterations > 1 && iterations < ITERATIONS);
            assert_eq!(fast.cpu.state.x[10], iterations - u64::from(joined));
            assert_eq!(fast.cpu.state.x[11], u64::from(joined));
            assert_eq!(fast.cpu.state.nzcv, 0x2000_0000);

            while reference.cpu.retired < cut {
                assert_eq!(reference.run(reference.statistics.blocks + 1), Stop::Budget);
            }
            assert_architecture(&fast, &reference);
            assert_eq!(
                take_interrupt(&mut fast, timer, code.0),
                take_interrupt(&mut reference, timer, code.0),
            );
            assert_architecture(&fast, &reference);

            let finish = code.0 + (PROGRAM_JOIN_READS.len() as u64 - 1) * 4;
            for machine in [&mut fast, &mut reference] {
                machine.set_breakpoints(&[finish]);
                assert_eq!(
                    machine.run(machine.statistics.blocks + 4 * ITERATIONS),
                    Stop::Breakpoint(finish)
                );
            }
            assert_architecture(&fast, &reference);
            assert_eq!(fast.cpu.state.x[2], 0);
            assert_eq!(fast.cpu.state.x[11], u64::from(joined));
        }
    }
    Ok(())
}
