//! Native ordinary-memory sequences preserve cached inputs over every split.
#![cfg(all(
    feature = "test-support",
    feature = "std",
    target_arch = "x86_64",
    target_os = "linux"
))]
use anyhow::Result;
use stela_compiler::{GuestState, TargetCpu};
use stela_engine::machine::{Host, Stop, system::Register};
#[path = "support/store_host.rs"]
mod store_host;
use std::sync::atomic::{AtomicBool, Ordering};
use store_host::{Mapping, machine, machine_pair_16k};

const HOST_PAGE: u64 = 4096;
const MAPPING_BYTES: u64 = 4 * HOST_PAGE;
const PREFIX: u32 = 0x9100_04a5; // add x5,x5,#1
const SUFFIX: u32 = 0x9100_04c6; // add x6,x6,#1
const VECTOR: [u64; 2] = [0xfedc_ba98_7654_3210, 0x0123_4567_89ab_cdef];

/// First transfer and a later transfer that reuses the same input. Pairs
/// exercise both XMM sources.
fn cases() -> Vec<(&'static str, Vec<u32>, Vec<u8>, u64)> {
    let vector = VECTOR
        .into_iter()
        .flat_map(u64::to_le_bytes)
        .collect::<Vec<_>>();
    let mut cases = vec![];
    for (name, store, bytes) in [
        ("str b", 0x3900_0001, 1),
        ("str h", 0x7900_0001, 2),
        ("str w", 0xb900_0001, 4),
        ("str x", 0xf900_0001, 8),
        ("str s", 0xbd00_0000, 4),
        ("str d", 0xfd00_0000, 8),
        ("str q", 0x3d80_0000, 16),
    ] {
        // The second store uses X2, so both addresses can be independently
        // placed across or away from a boundary in the same native block.
        cases.push((
            name,
            vec![store, store | (2 << 5)],
            vector[..bytes].to_vec(),
            0,
        ));
    }
    for (name, store, bytes, writeback) in [
        ("stp w", 0x2900_0801, 8, 0),           // stp w1,w2,[x0]
        ("stp x", 0xa900_0801, 16, 0),          // stp x1,x2,[x0]
        ("stp s", 0x2d00_0400, 8, 0),           // stp s0,s1,[x0]
        ("stp d", 0x6d00_0400, 16, 0),          // stp d0,d1,[x0]
        ("stp q", 0xad00_0400, 32, 0),          // stp q0,q1,[x0]
        ("stp q repeated", 0xad00_0000, 32, 0), // stp q0,q0,[x0]
        ("stnp q", 0xac00_0400, 32, 0),         // stnp q0,q1,[x0]
        ("stp q post", 0xac81_0400, 32, 32),    // stp q0,q1,[x0],#32
    ] {
        // The later Q0 store must still use the complete architectural V0.
        cases.push((
            name,
            vec![store, 0x3d80_0060],
            match name {
                "stp w" | "stp s" => [VECTOR[0] as u32, VECTOR[1] as u32]
                    .into_iter()
                    .flat_map(u32::to_le_bytes)
                    .collect(),
                "stp q repeated" => vector.iter().copied().cycle().take(bytes).collect(),
                _ => VECTOR
                    .into_iter()
                    .chain(VECTOR.into_iter().rev())
                    .flat_map(u64::to_le_bytes)
                    .take(bytes)
                    .collect(),
            },
            writeback,
        ));
    }
    cases
}

fn initial_state(address: u64, later: u64, name: &str) -> GuestState {
    let mut state = GuestState {
        x: std::array::from_fn(|index| 0x1234_5678_9abc_def0_u64.rotate_left(index as u32)),
        v: std::array::from_fn(|index| [index as u64 ^ VECTOR[0], index as u64 ^ VECTOR[1]]),
        nzcv: 0xa000_0000,
        fpcr: 0x0400_0000,
        fpsr: 0x0800_0000,
        ..GuestState::default()
    };
    state.x[0] = address;
    state.x[1] = VECTOR[0];
    state.x[2] = if matches!(name, "stp w" | "stp x") {
        VECTOR[1]
    } else {
        later
    };
    state.x[3] = later;
    state.v[0] = VECTOR;
    state.v[1] = [VECTOR[1], VECTOR[0]];
    state
}

fn assert_memory(data: &Mapping, writes: &[(u64, &[u8])], context: &str) {
    let mut expected = vec![0xa5; MAPPING_BYTES as usize];
    for &(address, bytes) in writes {
        let start = (address - data.0) as usize;
        expected[start..start + bytes.len()].copy_from_slice(bytes);
    }
    assert_eq!(
        data.read(data.0, MAPPING_BYTES as usize).unwrap(),
        expected,
        "{context}"
    );
}

#[test]
fn every_store_split_preserves_sources_and_later_in_block_effects() -> Result<()> {
    let data = Mapping::new()?;
    let code = Mapping::new()?;
    for target in [TargetCpu::Baseline, TargetCpu::detect()] {
        for (name, stores, first, writeback) in cases() {
            let words = [vec![PREFIX], stores, vec![SUFFIX]].concat();
            let mut machine = machine(&code, &data, &words, target)?;
            let mut compiled = None;
            for split in 0..first.len() {
                // Split 0 is aligned; every other value is the accessible
                // prefix before a 4 KiB boundary, with both pages writable.
                let address = data.0 + HOST_PAGE - split as u64;
                assert!(data.write(data.0, &vec![0xa5; MAPPING_BYTES as usize]));
                let initial = initial_state(address, data.0 + 2 * HOST_PAGE + 64, name);
                machine.cpu.state = initial.clone();
                machine.cpu.pc = code.0;
                let retired = machine.cpu.retired;
                assert_eq!(
                    machine.run(machine.statistics.blocks + 64),
                    Stop::Breakpoint(code.0 + words.len() as u64 * 4),
                    "{name} split {split}"
                );
                let mut expected = initial;
                expected.x[0] += writeback;
                expected.x[5] += 1;
                expected.x[6] += 1;
                assert_eq!(machine.cpu.state, expected, "{name} split {split}");
                assert_eq!(
                    machine.cpu.retired - retired,
                    words.len() as u64,
                    "{name} split {split}"
                );
                assert_eq!(
                    data.read(address, first.len()).unwrap(),
                    first,
                    "first {name} split {split}"
                );
                let later = if name.starts_with("stp") || name.starts_with("stnp") {
                    expected.x[3]
                } else {
                    expected.x[2]
                };
                let output = if name.starts_with("stp") || name.starts_with("stnp") {
                    VECTOR
                        .into_iter()
                        .flat_map(u64::to_le_bytes)
                        .collect::<Vec<_>>()
                } else {
                    first.clone()
                };
                assert_eq!(
                    data.read(later, output.len()).unwrap(),
                    output,
                    "later {name} split {split}"
                );
                assert_memory(&data, &[(address, &first), (later, &output)], name);
                let first_compiled = *compiled.get_or_insert(machine.statistics.compiled);
                assert_eq!(
                    machine.statistics.compiled, first_compiled,
                    "cached {name} split {split}"
                );
            }
        }
    }
    Ok(())
}

#[test]
fn fault_continuation_keeps_pc_and_writeback() -> Result<()> {
    let data = Mapping::new()?;
    let code = Mapping::new()?;
    for target in [TargetCpu::Baseline, TargetCpu::detect()] {
        for (name, stores, first, writeback) in cases() {
            let words = [vec![PREFIX], stores, vec![SUFFIX]].concat();
            let mut machine = machine(&code, &data, &words, target)?;
            let mut compiled = None;
            for split in 1..first.len() {
                let address = data.0 + HOST_PAGE - split as u64;
                assert!(data.write(data.0, &vec![0xa5; MAPPING_BYTES as usize]));
                let initial = initial_state(address, data.0 + 2 * HOST_PAGE + 64, name);
                machine.cpu.state = initial.clone();
                machine.cpu.pc = code.0;
                let retired = machine.cpu.retired;
                data.protect(HOST_PAGE as usize, HOST_PAGE as usize, false)?;
                let stopped = machine.run(machine.statistics.blocks + 64);
                // Restore permissions before any assertion can unwind and
                // before observing the page's exact untouched suffix.
                data.protect(HOST_PAGE as usize, HOST_PAGE as usize, true)?;
                assert_eq!(
                    stopped,
                    Stop::Breakpoint(machine.host.lower_synchronous()),
                    "{name} split {split}"
                );
                assert_eq!(
                    machine.cpu.read(Register::ELR_EL1),
                    code.0 + 4,
                    "{name} split {split}"
                );
                assert_eq!(
                    machine.cpu.read(Register::FAR_EL1),
                    data.0 + HOST_PAGE,
                    "{name} split {split}"
                );
                let mut prefix = initial.clone();
                prefix.x[5] += 1;
                assert_eq!(
                    machine.cpu.state, prefix,
                    "fault state {name} split {split}"
                );
                assert_eq!(
                    machine.cpu.retired - retired,
                    1,
                    "fault retirement {name} split {split}"
                );
                // A pair's elements are separate stores; a store crossing
                // the page writes nothing before its fault.
                let element = first.len() / 2;
                let pair = name.starts_with("stp") || name.starts_with("stnp");
                let written = if pair && split >= element { element } else { 0 };
                let mut partial = vec![0xa5; first.len()];
                partial[..written].copy_from_slice(&first[..written]);
                assert_eq!(
                    data.read(address, first.len()).unwrap(),
                    partial,
                    "fault prefix {name} split {split}"
                );
                assert_memory(&data, &[(address, &first[..written])], name);
                // Repair changes only this fixture's backing. Resume through
                // the shared CPU ELR/SPSR primitive without adding a guest
                // handler instruction to the sequence under test.
                machine.resume_exception().unwrap();
                assert_eq!(machine.cpu.pc, code.0 + 4);
                assert_eq!(
                    machine.run(machine.statistics.blocks + 64),
                    Stop::Breakpoint(code.0 + words.len() as u64 * 4),
                    "resume {name} split {split}"
                );
                let mut expected = initial;
                expected.x[0] += writeback;
                expected.x[5] += 1;
                expected.x[6] += 1;
                assert_eq!(
                    machine.cpu.state, expected,
                    "resumed state {name} split {split}"
                );
                assert_eq!(
                    machine.cpu.retired - retired,
                    words.len() as u64,
                    "resumed retirement {name} split {split}"
                );
                assert_eq!(
                    data.read(address, first.len()).unwrap(),
                    first,
                    "resumed {name} split {split}"
                );
                let later = if name.starts_with("stp") || name.starts_with("stnp") {
                    expected.x[3]
                } else {
                    expected.x[2]
                };
                let output = if name.starts_with("stp") || name.starts_with("stnp") {
                    VECTOR
                        .into_iter()
                        .flat_map(u64::to_le_bytes)
                        .collect::<Vec<_>>()
                } else {
                    first.clone()
                };
                assert_eq!(
                    data.read(later, output.len()).unwrap(),
                    output,
                    "resumed later {name} split {split}"
                );
                assert_memory(&data, &[(address, &first), (later, &output)], name);
                let first_compiled = *compiled.get_or_insert(machine.statistics.compiled);
                assert_eq!(
                    machine.statistics.compiled, first_compiled,
                    "cached {name} split {split}"
                );
            }
        }
    }
    Ok(())
}

/// An X pair through a base other than a checked SP tests its address:
/// 16-byte aligned it is one 16-byte access between memory and where each
/// register lives (a host register, a frame slot, XZR), otherwise two
/// element accesses. Either way it gives the state and memory a plain model
/// gives, and on an unmapped page it faults at its first byte with nothing
/// loaded, stored or written back, then completes once the page is there.
#[test]
fn x_pairs_through_a_tested_base_fault_whole_and_complete_after() -> Result<()> {
    let data = Mapping::new()?;
    let code = Mapping::new()?;
    // Pinned (X1, X19), frame slots (X3, X30) and XZR.
    const REGISTERS: [u32; 5] = [1, 19, 3, 30, 31];
    let contents: Vec<u8> = (0..MAPPING_BYTES).map(|at| (at * 7 + 3) as u8).collect();
    let mut faults = 0;
    // A pinned base (X0) and a frame one (X9).
    for base in [0_u32, 9] {
        // Offset #32, pre-index #-32 and post-index #32.
        for (form, offset, writeback) in [
            (0xa900_0000_u32 | 4 << 15, 32_i64, false),
            (0xa980_0000 | 0x7c << 15, -32, true),
            (0xa880_0000 | 4 << 15, 32, true),
        ] {
            let post = form & 0x0180_0000 == 0x0080_0000;
            for load in [false, true] {
                for first in REGISTERS {
                    for second in REGISTERS {
                        // LDP of one register twice is UNPREDICTABLE.
                        if load && first == second {
                            continue;
                        }
                        let word = form | u32::from(load) << 22 | second << 10 | base << 5 | first;
                        let words = [PREFIX, word, SUFFIX];
                        let mut machine = machine(&code, &data, &words, TargetCpu::detect())?;
                        for (misaligned, fault) in [(0, false), (8, false), (0, true), (8, true)] {
                            let context = format!("{word:08x} +{misaligned} fault {fault}");
                            let address = data.0 + HOST_PAGE + 64 + misaligned;
                            assert!(data.write(data.0, &contents));
                            let mut initial = initial_state(0, 0, "");
                            initial.x[base as usize] =
                                address.wrapping_add_signed(if post { 0 } else { -offset });
                            machine.cpu.state = initial.clone();
                            machine.cpu.pc = code.0;
                            let mut expected = initial.clone();
                            expected.x[5] += 1;
                            if fault {
                                data.protect(HOST_PAGE as usize, HOST_PAGE as usize, false)?;
                                let stopped = machine.run(machine.statistics.blocks + 64);
                                data.protect(HOST_PAGE as usize, HOST_PAGE as usize, true)?;
                                assert_eq!(
                                    stopped,
                                    Stop::Breakpoint(machine.host.lower_synchronous()),
                                    "{context}"
                                );
                                assert_eq!(
                                    machine.cpu.read(Register::ELR_EL1),
                                    code.0 + 4,
                                    "{context}"
                                );
                                assert_eq!(
                                    machine.cpu.read(Register::FAR_EL1),
                                    address,
                                    "{context}"
                                );
                                assert_eq!(machine.cpu.state, expected, "fault state {context}");
                                assert_eq!(
                                    data.read(data.0, MAPPING_BYTES as usize).unwrap(),
                                    contents,
                                    "fault memory {context}"
                                );
                                machine.resume_exception().unwrap();
                                faults += 1;
                            }
                            assert_eq!(
                                machine.run(machine.statistics.blocks + 64),
                                Stop::Breakpoint(code.0 + words.len() as u64 * 4),
                                "{context}"
                            );
                            let mut memory = contents.clone();
                            let at = (address - data.0) as usize;
                            for (element, register) in [first, second].into_iter().enumerate() {
                                let bytes = &mut memory[at + 8 * element..][..8];
                                if load && register != 31 {
                                    expected.x[register as usize] =
                                        u64::from_le_bytes((&*bytes).try_into().unwrap());
                                } else if !load {
                                    let value = match register {
                                        31 => 0,
                                        _ => initial.x[register as usize],
                                    };
                                    bytes.copy_from_slice(&value.to_le_bytes());
                                }
                            }
                            if writeback {
                                expected.x[base as usize] =
                                    initial.x[base as usize].wrapping_add_signed(offset);
                            }
                            expected.x[6] += 1;
                            assert_eq!(machine.cpu.state, expected, "{context}");
                            assert_eq!(
                                data.read(data.0, MAPPING_BYTES as usize).unwrap(),
                                memory,
                                "memory {context}"
                            );
                        }
                    }
                }
            }
        }
    }
    assert_eq!(faults, 2 * 3 * (25 + 20) * 2);
    Ok(())
}

#[test]
fn pair_faults_at_a_16k_guest_page_check_syndrome_and_eret_retry() -> Result<()> {
    const PAGE: usize = 16 * 1024;
    const DATA_ABORT_LOWER: u64 = 0x24;
    const ESR_WNR: u64 = 1 << 6;
    const TRANSLATION_L3: u64 = 0x07;
    const PERMISSION_L3: u64 = 0x0f;
    // TLBI VMALLE1, DSB ISH, ISB, ERET. A repaired leaf is visible only
    // after the guest completed its architectural translation maintenance.
    const REPAIR_RETURN: [u32; 4] = [0xd508_871f, 0xd503_3b9f, 0xd503_3fdf, 0xd69f_03e0];
    let code = Mapping::guest_16k()?;
    let data = Mapping::guest_16k()?;
    let original: Vec<_> = (0..2 * PAGE).map(|index| (index * 7 + 3) as u8).collect();
    // The address is relative to the second page. Pre/post writebacks
    // use #16; the aliased LDP cases deliberately have no writeback.
    for (offset_from_page, permission, load, form, first, second) in [
        (-8, false, false, 0xa900_0000_u32, 1, 3),
        (-8, false, true,  0xa900_0000, 1, 3),
        (-4, false, false, 0xa900_0000, 1, 3),
        (-4, false, true,  0xa900_0000, 1, 3),
        (-8, true,  false, 0xa900_0000, 1, 3),
        ( 0, true,  false, 0xa900_0000, 1, 3),
        (-8, true,  false, 0xa980_0000 | 2 << 15, 1, 3),
        (-8, true,  false, 0xa880_0000 | 2 << 15, 1, 3),
        (-8, false, true,  0xa980_0000 | 2 << 15, 1, 3),
        (-8, false, true,  0xa880_0000 | 2 << 15, 1, 3),
        (-8, false, true,  0xa900_0000, 0, 1),
        (-8, false, true,  0xa900_0000, 1, 0),
    ] {
        assert!(data.write(data.0, &original));
        let at = PAGE.wrapping_add_signed(offset_from_page);
        let address = data.0 + at as u64;
        let page_one = data.0 + PAGE as u64;
        let mode = form & 0x0180_0000;
        let before_base = if mode == 0x0180_0000 { address - 16 } else { address };
        let writeback = mode != 0x0100_0000;
        let word = form | u32::from(load) << 22 | second << 10 | first;
        let words = [PREFIX, word, SUFFIX];
        let mut machine = machine(&code, &data, &words, TargetCpu::detect())?;
        let vector = machine.host.lower_synchronous();
        let handler: Vec<_> = REPAIR_RETURN.into_iter().flat_map(u32::to_le_bytes).collect();
        assert!(machine.host.write_ram(vector, &handler));
        let mut expected = initial_state(0, 0, "");
        expected.x[0] = before_base;
        machine.cpu.state = expected.clone();
        machine.host.set_guest_page(page_one, permission, permission);
        data.protect(PAGE, PAGE, false)?;
        let stop = machine.run(machine.statistics.blocks + 64);
        data.protect(PAGE, PAGE, true)?;
        let case = format!("{word:#010x} at page+{offset_from_page}, permission={permission}");
        assert_eq!(stop, Stop::Breakpoint(vector), "{case}");
        assert_eq!(machine.cpu.read(Register::ELR_EL1), code.0 + 4, "{case}");
        assert_eq!(machine.cpu.read(Register::FAR_EL1), page_one, "{case}");
        let esr = machine.cpu.read(Register::ESR_EL1);
        assert_eq!(esr >> 26, DATA_ABORT_LOWER, "{case}, ESR={esr:#x}");
        assert_eq!(esr & ESR_WNR != 0, !load, "{case}, ESR={esr:#x}");
        let dfsc = if permission { PERMISSION_L3 } else { TRANSLATION_L3 };
        assert_eq!(esr & 0x3f, dfsc, "{case}, ESR={esr:#x}");
        expected.x[5] += 1;
        assert_eq!(
            machine.cpu.state.x[0], before_base,
            "base register changed on fault: {case}"
        );
        // On a synchronous Data Abort at the second page of an LDP, ARMv8-A allows
        // ordinary non-base destination registers to be UNKNOWN (e.g. X1 updated
        // from page 0). Base, writeback, unrelated registers, and all STP state
        // remain strictly defined.
        let mut fault_expected = expected.clone();
        if load {
            for reg in [first, second] {
                if reg != 0 && reg != 31 {
                    fault_expected.x[reg as usize] = machine.cpu.state.x[reg as usize];
                }
            }
        }
        assert_eq!(machine.cpu.state, fault_expected, "fault registers: {case}");
        let memory = data.read(data.0, original.len()).unwrap();
        assert_eq!(&memory[PAGE..], &original[PAGE..], "protected page: {case}");
        assert_eq!(&memory[..at], &original[..at], "preceding bytes: {case}");
        if load {
            assert_eq!(memory, original, "load changed memory: {case}");
        }

        machine.host.set_guest_page(page_one, true, false);
        let end = code.0 + words.len() as u64 * 4;
        machine.set_breakpoints(&[end]);
        assert_eq!(machine.run(machine.statistics.blocks + 64), Stop::Breakpoint(end), "{case}");
        let mut repaired = original.clone();
        for (element, register) in [first, second].into_iter().enumerate() {
            let bytes = &mut repaired[at + 8 * element..][..8];
            if load {
                expected.x[register as usize] = u64::from_le_bytes((&*bytes).try_into().unwrap());
            } else {
                bytes.copy_from_slice(&expected.x[register as usize].to_le_bytes());
            }
        }
        if writeback {
            expected.x[0] = before_base + 16;
        }
        expected.x[6] += 1;
        assert_eq!(machine.cpu.state, expected, "after ERET retry: {case}");
        assert_eq!(data.read(data.0, original.len()).unwrap(), repaired, "retry memory: {case}");
    }
    Ok(())
}


#[test]
fn pair_faults_follow_another_vcpus_broadcast_tlbi() -> Result<()> {
    const PAGE: usize = 16 * 1024;
    const DATA_ABORT_LOWER: u64 = 0x24;
    const ESR_WNR: u64 = 1 << 6;
    const TRANSLATION_L3: u64 = 0x07;
    const PERMISSION_L3: u64 = 0x0f;
    // TLBI VALE1IS, X0 ; DSB ISH ; BRK #0
    const PE1_TLBI: [u32; 3] = [0xd508_83a0, 0xd503_3b9f, 0xd420_0000];

    let code_pe0 = Mapping::guest_16k()?;
    let code_pe1 = Mapping::guest_16k()?;
    let data = Mapping::guest_16k()?;
    let original: Vec<_> = (0..2 * PAGE).map(|index| (index * 7 + 3) as u8).collect();
    let offset_from_page: isize = -8;
    let at = PAGE.wrapping_add_signed(offset_from_page);
    let address = data.0 + at as u64;
    let page_one = data.0 + PAGE as u64;
    let end = code_pe0.0 + 12;

    for (permission, load, form, first, second) in [
        (false, false, 0xa900_0000_u32, 1_u32, 3_u32),
        (false, true,  0xa900_0000_u32, 1_u32, 3_u32),
        (true,  false, 0xa980_0000_u32 | (2 << 15), 1_u32, 3_u32),
        (false, true,  0xa900_0000_u32, 0_u32, 1_u32),
    ] {
        let mode = form & 0x0180_0000;
        let before_base = if mode == 0x0180_0000 { address - 16 } else { address };
        let writeback = mode != 0x0100_0000;
        let word = form | u32::from(load) << 22 | second << 10 | first;
        let words = [PREFIX, word, SUFFIX];
        let case = format!("2-vCPU TLBI {word:#010x} permission={permission}");

        let (mut pe0, secondary, _hub) =
            machine_pair_16k(&code_pe0, &code_pe1, &data, &words, &PE1_TLBI, TargetCpu::detect())?;
        let vector = pe0.host.lower_synchronous();
        let spin_el0 = code_pe0.0 + 0x100;
        let spin_el1 = pe0.host.privileged_spin();

        let (cmd_tx, cmd_rx) = std::sync::mpsc::channel::<Option<u64>>();
        let pe1_busy = AtomicBool::new(false);
        let pe1_busy_ref = &pe1_busy;
        let code_pe1_addr = code_pe1.0;
        let result: Result<()> = std::thread::scope(|scope| {
            let worker_handle = scope.spawn(move || -> Result<()> {
                let mut pe1 = secondary.start()?;
                while let Ok(Some(x0)) = cmd_rx.recv() {
                    pe1.cpu.pc = code_pe1_addr;
                    pe1.cpu.state.x[0] = x0;
                    let limit = pe1.statistics.blocks + 64;
                    assert_eq!(pe1.run(limit), Stop::Breakpoint(code_pe1_addr + 8));
                    pe1_busy_ref.store(false, Ordering::Release);
                }
                Ok(())
            });

            let run_pe1_tlbi = |pe0: &mut stela_engine::machine::Machine<store_host::NativeHost, _>,
                                spin_pc: u64| {
                let saved_pc = pe0.cpu.pc;
                let before_tlbi = pe0.host.tlbi_invalidations();
                pe0.cpu.pc = spin_pc;
                pe1_busy.store(true, Ordering::Release);
                cmd_tx.send(Some((page_one >> 12) & ((1 << 44) - 1))).unwrap();
                while pe1_busy.load(Ordering::Acquire) {
                    let limit = pe0.statistics.blocks + 1;
                    assert_eq!(pe0.run(limit), Stop::Budget);
                }
                if pe0.host.tlbi_invalidations() == before_tlbi {
                    let limit = pe0.statistics.blocks + 1;
                    assert_eq!(pe0.run(limit), Stop::Budget);
                }
                assert!(
                    pe0.host.tlbi_invalidations() > before_tlbi,
                    "PE0 did not observe PE1's broadcast TLBI: {case}"
                );
                pe0.cpu.pc = saved_pc;
            };

            let mut initial = initial_state(0, 0, "");
            initial.x[0] = before_base;

            // Phase 1: warm up the compiled #64 block and PE0's valid RW TLB entry for page_one.
            assert!(data.write(data.0, &original));
            pe0.cpu.state = initial.clone();
            pe0.cpu.pc = code_pe0.0;
            pe0.set_breakpoints(&[vector, end]);
            assert_eq!(pe0.run(pe0.statistics.blocks + 64), Stop::Breakpoint(end), "warmup {case}");

            // Restore clean RAM & registers before PE1 downgrades page_one.
            assert!(data.write(data.0, &original));
            let mut expected = initial.clone();
            pe0.cpu.state = expected.clone();
            pe0.cpu.pc = code_pe0.0;

            // Phase 2: PE1 updates shared PTE and broadcasts TLBI VALE1IS (without direct host mprotect).
            pe0.host.set_guest_page(page_one, permission, permission);
            run_pe1_tlbi(&mut pe0, spin_el0);

            // Phase 3: PE0 runs the cached block and must fault according to the remote TLBI.
            let stop = pe0.run(pe0.statistics.blocks + 64);
            assert_eq!(stop, Stop::Breakpoint(vector), "{case}");
            assert_eq!(pe0.cpu.read(Register::ELR_EL1), code_pe0.0 + 4, "{case}");
            assert_eq!(pe0.cpu.read(Register::FAR_EL1), page_one, "{case}");
            let esr = pe0.cpu.read(Register::ESR_EL1);
            assert_eq!(esr >> 26, DATA_ABORT_LOWER, "{case}, ESR={esr:#x}");
            assert_eq!(esr & ESR_WNR != 0, !load, "{case}, ESR={esr:#x}");
            let dfsc = if permission { PERMISSION_L3 } else { TRANSLATION_L3 };
            assert_eq!(esr & 0x3f, dfsc, "{case}, ESR={esr:#x}");

            expected.x[5] += 1;
            assert_eq!(pe0.cpu.state.x[0], before_base, "base register changed on fault: {case}");
            let mut fault_expected = expected.clone();
            if load {
                for reg in [first, second] {
                    if reg != 0 && reg != 31 {
                        fault_expected.x[reg as usize] = pe0.cpu.state.x[reg as usize];
                    }
                }
            }
            assert_eq!(pe0.cpu.state, fault_expected, "fault registers: {case}");

            let page0 = data.read(data.0, PAGE).unwrap();
            assert_eq!(&page0[..at], &original[..at], "preceding bytes: {case}");
            if permission {
                let page1 = data.read(page_one, PAGE).unwrap();
                assert_eq!(&page1, &original[PAGE..], "protected page: {case}");
            } else {
                assert!(
                    data.read(page_one, PAGE).is_none(),
                    "unmapped page remained accessible after PE1 TLBI: {case}"
                );
            }

            // Phase 4: PE1 repairs the shared PTE and broadcasts TLBI VALE1IS; PE0's vector has ONLY ERET.
            pe0.host.set_guest_page(page_one, true, false);
            run_pe1_tlbi(&mut pe0, spin_el1);
            pe0.set_breakpoints(&[end]);
            assert_eq!(pe0.run(pe0.statistics.blocks + 64), Stop::Breakpoint(end), "retry {case}");

            let mut repaired = original.clone();
            for (element, register) in [first, second].into_iter().enumerate() {
                let bytes = &mut repaired[at + 8 * element..][..8];
                if load {
                    expected.x[register as usize] = u64::from_le_bytes((&*bytes).try_into().unwrap());
                } else {
                    bytes.copy_from_slice(&expected.x[register as usize].to_le_bytes());
                }
            }
            if writeback {
                expected.x[0] = before_base + 16;
            }
            expected.x[6] += 1;
            assert_eq!(pe0.cpu.state, expected, "after ERET retry: {case}");
            assert_eq!(data.read(data.0, original.len()).unwrap(), repaired, "retry memory: {case}");

            let _ = cmd_tx.send(None);
            worker_handle.join().unwrap()
        });
        result?;
    }
    Ok(())
}
