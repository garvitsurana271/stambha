//! Host benchmark of translated code with a large footprint: thousands of
//! functions called through a tree of BLs, the shape of macOS's frameworks
//! and kernel, where `tier2_bench`'s loops fit the host's op cache. A boot
//! on a Ryzen 5 5600G retired one guest instruction in about ten host
//! cycles where those loops retire one in one to three; this tells which
//! part of that the host's front end is, by its own counters.
//!
//! Code goes to a code window of 2 MiB pages, as a boot's does, and the hot
//! functions lie among code that ran once (`FOOTPRINT_COLD` cold functions
//! compiled between two hot ones), as a window of millions of blocks holds
//! them. Each size runs its functions round and round after a warm-up; the
//! counters are the host's (`perf_event_open`, user mode of this thread),
//! and each group of them measures passes of its own.
//!
//! `FOOTPRINT_SIZES` (functions, by default `16,256,1024,4096`),
//! `FOOTPRINT_COLD` (default 0), `FOOTPRINT_SMALL=1` (4 KiB pages),
//! `FOOTPRINT_TIER2=1`, `FOOTPRINT_WARM` and `FOOTPRINT_RUN` (guest
//! instructions to warm up with and to run for each group of counters).
//!
//! What it showed there: once the hot code outgrows the host's 512 KiB L2
//! (between 256 and 512 functions), most cycles pass with the front end empty, more
//! than one line of code per guest instruction comes from beyond the L2,
//! and an instruction costs 8 to 13 cycles. The instruction TLB, with 2 MiB
//! pages, and the prediction of returns have no part in it. Both the places
//! a branch is taken and the bytes between them cost: 32 unused bytes in
//! every link slot made 256 to 1024 functions 7 to 18% slower. Prefetching a
//! stamped tail's target gained nothing, and moving a return's checks and
//! the PAC cipher into shared routines missed the L1 instruction cache less
//! and ran 1024 functions slower, for the branches it added.
//!
//! `cargo test -p stela-engine --features test-support --release --test
//! footprint_bench -- --ignored --nocapture`.
#![cfg(all(
    feature = "test-support",
    feature = "std",
    target_arch = "x86_64",
    target_os = "linux"
))]
use anyhow::{Result, ensure};
use stela_compiler::{GuestState, TargetCpu};
use stela_contracts::Chip;
use stela_engine::{
    execution::{platform::Mapping as NativeMapping, reference::NativeRunner},
    machine::{
        Cpu, CpuProfile, FaultCause, Host, InstallError, Machine, NativeCode, NativeExit,
        NoDevices, Regime,
        engine::{CodeWindow, tier2::Tier2Options},
        exception::Pstate,
        identification, mmu,
        registers::encodings,
        system::Register,
    },
};
#[path = "support/a64.rs"]
#[allow(dead_code, reason = "the benchmark uses only part of the encoders")]
mod a64;

const PAGE: u64 = 4096;
const LARGE: usize = 2 << 20;

/// Anonymous memory of this process, 2 MiB aligned.
struct Memory {
    reservation: *mut libc::c_void,
    reserved: usize,
    address: usize,
    bytes: usize,
}

impl Memory {
    fn new(bytes: usize, execute: bool, large: bool) -> Result<Self> {
        let reserved = bytes + LARGE;
        let rights = libc::PROT_READ | libc::PROT_WRITE | if execute { libc::PROT_EXEC } else { 0 };
        // SAFETY: a fresh private mapping.
        let reservation = unsafe {
            libc::mmap(
                core::ptr::null_mut(),
                reserved,
                rights,
                libc::MAP_PRIVATE | libc::MAP_ANON | libc::MAP_NORESERVE,
                -1,
                0,
            )
        };
        ensure!(reservation != libc::MAP_FAILED, "map memory");
        let address = (reservation as usize).next_multiple_of(LARGE);
        let advice = if large {
            libc::MADV_HUGEPAGE
        } else {
            libc::MADV_NOHUGEPAGE
        };
        // SAFETY: the mapping just made; advice changes no contents.
        unsafe { libc::madvise(address as *mut _, bytes, advice) };
        Ok(Self {
            reservation,
            reserved,
            address,
            bytes,
        })
    }
    fn holds(&self, address: u64, bytes: usize) -> bool {
        (address as usize)
            .checked_sub(self.address)
            .is_some_and(|offset| offset + bytes <= self.bytes)
    }
}

impl Drop for Memory {
    fn drop(&mut self) {
        // SAFETY: the whole mapping, which this owns.
        unsafe { libc::munmap(self.reservation, self.reserved) };
    }
}

/// Guest RAM and the code window of one machine, the guest's addresses the
/// host's.
struct BenchHost {
    ram: Memory,
    window: Memory,
    runner: NativeRunner,
    entry: NativeMapping,
    /// Native runs.
    runs: u64,
}

impl Host for BenchHost {
    fn read_ram(&mut self, address: u64, out: &mut [u8]) -> bool {
        let inside = self.ram.holds(address, out.len());
        if inside {
            // SAFETY: inside the mapping, which no native code runs on now.
            unsafe {
                core::ptr::copy_nonoverlapping(address as *const u8, out.as_mut_ptr(), out.len())
            };
        }
        inside
    }
    fn write_ram(&mut self, address: u64, bytes: &[u8]) -> bool {
        let inside = self.ram.holds(address, bytes.len());
        if inside {
            // SAFETY: as in `read_ram`.
            unsafe {
                core::ptr::copy_nonoverlapping(bytes.as_ptr(), address as *mut u8, bytes.len())
            };
        }
        inside
    }
    fn code_window(&self) -> Option<CodeWindow> {
        Some(CodeWindow {
            exec: self.window.address,
            write: self.window.address,
            bytes: self.window.bytes,
        })
    }
    fn install(&mut self, _: &[u8]) -> Result<NativeCode, InstallError> {
        Err(InstallError::Full)
    }
    fn read_native(&mut self, native: NativeCode, bytes: &mut [u8]) -> bool {
        let inside = self.window.holds(native.0 as u64, bytes.len());
        if inside {
            // SAFETY: inside the readable window.
            unsafe {
                core::ptr::copy_nonoverlapping(
                    native.0 as *const u8,
                    bytes.as_mut_ptr(),
                    bytes.len(),
                )
            };
        }
        inside
    }
    fn patch(&mut self, _: NativeCode, _: &[u8]) {
        unreachable!("the engine writes its own window")
    }
    fn discard_code(&mut self) {}
    unsafe fn execute(&mut self, native: NativeCode, state: &mut GuestState) -> NativeExit {
        self.runs += 1;
        // SAFETY: the engine's block and every mapping it reaches live
        // through the call.
        match unsafe { self.runner.run_through(self.entry.entry(), native.0, state) } {
            Ok(exit) => NativeExit::Exit {
                next_pc: exit.next_pc,
                kind: exit.kind,
            },
            Err(fault) => {
                let cause = fault.check_cause().unwrap_or(FaultCause::Guest(mmu::Fault {
                    kind: mmu::FaultKind::Translation,
                    level: 3,
                    second_stage: None,
                }));
                NativeExit::Fault(
                    fault.native(fault.rip.wrapping_sub(native.0 as u64) as usize, cause),
                )
            }
        }
    }
    fn report(&mut self, event: &stela_engine::machine::Event) {
        if let stela_engine::machine::Event::Exception { .. } = event {
            panic!("unexpected exception: {event:?}");
        }
    }
    fn set_regime(&mut self, _: &Regime) {}
    fn invalidate_translations(&mut self) {}
    fn counter(&mut self) -> u64 {
        0
    }
    fn arm_timer(&mut self, _: Option<u64>) {}
    fn wait_for_interrupt(&mut self) {
        panic!("the benchmark never waits")
    }
}

/// A tiny xorshift: the same program on every run.
struct Rng(u64);

impl Rng {
    fn below(&mut self, bound: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % bound as u64) as usize
    }
}

/// Callees a function of levels 0 and 1 calls; level 2 are leaves.
const CALLS: usize = 2;
/// Functions one root's tree runs: itself, its callees and theirs.
const TREE: usize = 1 + CALLS + CALLS * CALLS;
/// Words from one function's start to the next's: a page holds eight, so
/// most calls leave their page, as macOS's do.
const FUNCTION_WORDS: usize = 128;

const PACIBSP: u32 = 0xd503_237f;
const RETAB: u32 = 0xd65f_0fff;

fn bl(words: i32) -> u32 {
    0x9400_0000 | (words as u32 & 0x03ff_ffff)
}

/// A few instructions of straight work, in the mix compiled C has: loads
/// and stores near a base register between ALU operations.
fn work(rng: &mut Rng, words: &mut Vec<u32>, count: usize) {
    for _ in 0..count {
        // The registers compilers take first; X19 and X20 hold the data.
        const REGISTERS: [u32; 8] = [8, 8, 9, 10, 0, 0, 1, 11];
        let mut register = || REGISTERS[rng.below(REGISTERS.len())];
        let (rd, rn, rm) = (register(), register(), register());
        let base = 19 + rng.below(2) as u32;
        let slot = rng.below(32) as u32;
        words.push(match rng.below(10) {
            // ldr xD,[base,#slot*8]; str xD,[base,#slot*8+256]
            0..3 => 0xf940_0000 | slot << 10 | base << 5 | rd,
            3 => 0xf900_0000 | (slot + 32) << 10 | base << 5 | rd,
            4 | 5 => a64::add(rd, rn, rm),
            6 => a64::mov(rd, rn),
            7 => 0x9100_0000 | slot << 10 | rn << 5 | rd, // add imm
            8 => 0xca00_0000 | rm << 16 | rn << 5 | rd,   // eor
            _ => a64::sub(rd, rn, rm),
        });
    }
}

/// One function at word `at` that calls `callees` (their word offsets):
/// a frame, work between branches that skip a few instructions (each goes
/// one way every time, as most branches of a program do), its calls and
/// the authenticated return.
fn function(rng: &mut Rng, at: usize, callees: &[usize]) -> Vec<u32> {
    let mut words = Vec::new();
    let leaf = callees.is_empty();
    if !leaf {
        words.push(PACIBSP);
        words.push(0xa9be_7bfd); // stp x29,x30,[sp,#-32]!
        words.push(0xa901_4ff4); // stp x20,x19,[sp,#16]
        words.push(0x9100_03fd); // mov x29,sp
    }
    let part = |rng: &mut Rng, words: &mut Vec<u32>| {
        let before = 3 + rng.below(4);
        work(rng, words, before);
        let skipped = 2 + rng.below(4);
        // X21 is zero and X22 one throughout.
        let register = 21 + rng.below(2) as u32;
        words.push(a64::cbz(register, skipped as i32 + 1));
        work(rng, words, skipped);
    };
    part(rng, &mut words);
    for &callee in callees {
        part(rng, &mut words);
        words.push(bl(callee as i32 - (at + words.len()) as i32));
    }
    part(rng, &mut words);
    if leaf {
        words.push(a64::RET);
    } else {
        words.push(0xa941_4ff4); // ldp x20,x19,[sp,#16]
        words.push(0xa8c2_7bfd); // ldp x29,x30,[sp],#32
        words.push(RETAB);
    }
    assert!(words.len() <= FUNCTION_WORDS);
    words
}

/// The guest's program.
struct Program {
    /// The loop over a list of roots first, then the functions.
    words: Vec<u32>,
    /// The word the loop ends at.
    end: usize,
    /// The hot trees' roots, by word offset.
    hot: Vec<usize>,
    /// Every tree's root, the cold ones between the hot ones: the order
    /// their code is compiled in.
    interleaved: Vec<usize>,
}

/// `functions` hot functions in trees, and `cold` more per hot one.
fn program(functions: usize, cold: usize) -> Program {
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    let trees = functions.div_ceil(TREE);
    let all = trees * (1 + cold);
    // Every function's place in guest memory, at random.
    let mut places: Vec<usize> = (0..all * TREE).collect();
    for at in (1..places.len()).rev() {
        places.swap(at, rng.below(at + 1));
    }
    // The loop: ldr x16,[x23],#8; cbz x16,end; blr x16; b loop.
    let mut words = vec![
        0xf840_86f0,
        a64::cbz(16, 3),
        a64::BLR_X16,
        a64::b(-3),
        a64::NOP,
    ];
    let end = words.len() - 1;
    let base = FUNCTION_WORDS;
    words.resize(base + all * TREE * FUNCTION_WORDS, a64::NOP);
    let mut roots = Vec::new();
    for tree in places.chunks(TREE) {
        let at: Vec<usize> = tree.iter().map(|p| base + p * FUNCTION_WORDS).collect();
        for (index, &place) in at.iter().enumerate() {
            let first = index * CALLS + 1;
            let callees = at.get(first..first + CALLS).unwrap_or(&[]);
            let code = function(&mut rng, place, callees);
            words[place..place + code.len()].copy_from_slice(&code);
        }
        roots.push(at[0]);
    }
    let hot = roots.iter().step_by(1 + cold).copied().collect();
    Program {
        words,
        end,
        hot,
        interleaved: roots,
    }
}

/// Stage-1 tables at `table` that map `[from, to)` to itself: 4 KiB pages,
/// `EL0` read, write and execute.
fn tables(ram: &Memory, table: u64, from: u64, to: u64) -> u64 {
    let mut next = table + PAGE;
    let read = |at: u64| -> u64 {
        // SAFETY: inside `ram`, which starts zeroed.
        unsafe { (at as *const u64).read() }
    };
    let write = |at: u64, value: u64| {
        assert!(ram.holds(at, 8));
        // SAFETY: inside `ram`.
        unsafe { (at as *mut u64).write(value) }
    };
    for page in (from..to).step_by(PAGE as usize) {
        let mut at = table;
        for shift in [39, 30, 21] {
            let entry = at + (page >> shift & 511) * 8;
            if read(entry) == 0 {
                write(entry, next | 3);
                next += PAGE;
            }
            at = read(entry) & !0xfff;
        }
        write(
            at + (page >> 12 & 511) * 8,
            page | 3 | 1 << 6 | 3 << 8 | 1 << 10,
        );
    }
    next
}

/// One hardware event: its name and AMD's event select (`event | umask <<
/// 8`, the event's high bits from bit 32), as the PPR for family 19h
/// models 50h numbers them.
type Event = (&'static str, u64);
const fn amd(event: u64, umask: u64) -> u64 {
    event & 0xff | umask << 8 | (event >> 8) << 32
}
const CYCLES: Event = ("cycles", amd(0x76, 0));
const GROUPS: [[Event; 4]; 5] = [
    [
        ("host_insn", amd(0xc0, 0)),
        ("taken_br", amd(0xc4, 0)),
        ("mispredict", amd(0xc3, 0)),
        ("ret_mispred", amd(0xc9, 0)),
    ],
    [
        ("ic_miss", amd(0x18e, 0x18)),
        ("ic_fill_l2", amd(0x82, 0)),
        ("ic_fill_sys", amd(0x83, 0)),
        ("l2_btb", amd(0x8b, 0)),
    ],
    [
        ("itlb_l2hit", amd(0x84, 0)),
        ("itlb_walk", amd(0x85, 0x0f)),
        ("de_redirect", amd(0x91, 0)),
        ("feq_empty", amd(0xa9, 0)),
    ],
    [
        ("dc_miss_l2", amd(0x60, 0xe8)),
        ("dtlb_l2hit", amd(0x45, 0x0f)),
        ("dtlb_walk", amd(0x45, 0xf0)),
        ("ind_mispred", amd(0xca, 0)),
    ],
    [
        ("ops_decoder", amd(0xaa, 0x01)),
        ("ops_opcache", amd(0xaa, 0x02)),
        ("retired_ops", amd(0xc1, 0)),
        ("rob_full", amd(0xaf, 0x20)),
    ],
];

/// Counters of one group, cycles first, on this thread's user mode.
struct Counters(Vec<i32>);

impl Counters {
    fn open(events: &[Event]) -> Result<Self> {
        let mut descriptors = Vec::new();
        for (index, &(name, config)) in [CYCLES].iter().chain(events).enumerate() {
            // struct perf_event_attr, version 0: type, size, config, ...,
            // flags at byte 40.
            let mut attributes = [0u64; 8];
            attributes[0] = 4 | 64 << 32; // PERF_TYPE_RAW, 64 bytes
            attributes[1] = config;
            attributes[4] = 1 << 3; // PERF_FORMAT_GROUP
            // disabled (the leader), exclude_kernel, exclude_hv.
            attributes[5] = u64::from(index == 0) | 1 << 5 | 1 << 6;
            let leader = descriptors.first().copied().unwrap_or(-1);
            // SAFETY: a valid attribute block of the size it names.
            let descriptor = unsafe {
                libc::syscall(
                    libc::SYS_perf_event_open,
                    attributes.as_ptr(),
                    0,
                    -1,
                    leader,
                    0,
                )
            } as i32;
            ensure!(
                descriptor >= 0,
                "event {name}: {}",
                std::io::Error::last_os_error()
            );
            descriptors.push(descriptor);
        }
        Ok(Self(descriptors))
    }
    fn control(&self, request: u64) {
        // PERF_IOC_FLAG_GROUP
        // SAFETY: an ioctl on this group's leader.
        unsafe { libc::ioctl(self.0[0], request, 1) };
    }
    /// Count `run`: each event's count, cycles first.
    fn count(&self, run: impl FnOnce() -> Result<()>) -> Result<Vec<u64>> {
        self.control(0x2403); // reset
        self.control(0x2400); // enable
        run()?;
        self.control(0x2401); // disable
        let mut values = vec![0u64; 1 + self.0.len()];
        // SAFETY: the buffer holds the group's read format.
        let read = unsafe {
            libc::read(
                self.0[0],
                values.as_mut_ptr().cast(),
                core::mem::size_of_val(&values[..]),
            )
        };
        ensure!(read > 0, "read the counters");
        Ok(values[1..].to_vec())
    }
}

impl Drop for Counters {
    fn drop(&mut self) {
        for &descriptor in &self.0 {
            // SAFETY: a descriptor this owns.
            unsafe { libc::close(descriptor) };
        }
    }
}

fn number(name: &str, default: usize) -> usize {
    std::env::var(name).map_or(default, |value| value.parse().expect(name))
}

struct Bench {
    machine: Machine<BenchHost, NoDevices>,
    code: u64,
    end: u64,
    state: GuestState,
    lists: [u64; 2],
}

impl Bench {
    fn new(program: &Program, window: usize) -> Result<Self> {
        let large = number("FOOTPRINT_SMALL", 0) == 0;
        let code_bytes = (program.words.len() * 4).next_multiple_of(PAGE as usize);
        let list_bytes = ((program.hot.len() + program.interleaved.len() + 2) * 8)
            .next_multiple_of(PAGE as usize) as u64;
        let data_bytes = DATA_PAGES * PAGE + list_bytes;
        let mapped = code_bytes as u64 + PAGE + data_bytes;
        let table_bytes = (mapped / 512 + 16 * PAGE) as usize;
        let ram = Memory::new(mapped as usize + table_bytes, false, true)?;
        let code = ram.address as u64;
        let vector = code + code_bytes as u64;
        let data = vector + PAGE;
        let table = (code + mapped).next_multiple_of(PAGE);
        // SAFETY: the code's bytes of the mapping just made.
        unsafe {
            core::ptr::copy_nonoverlapping(
                program.words.as_ptr(),
                code as *mut u32,
                program.words.len(),
            )
        };
        let end = tables(&ram, table, code, code + mapped);
        assert!(ram.holds(end - 1, 1));
        let hot = data + DATA_PAGES * PAGE;
        let interleaved = hot + (program.hot.len() as u64 + 1) * 8;
        for (list, roots) in [(hot, &program.hot), (interleaved, &program.interleaved)] {
            for (index, &root) in roots.iter().enumerate() {
                // SAFETY: inside the list's bytes.
                unsafe {
                    ((list + index as u64 * 8) as *mut u64).write(code + root as u64 * 4);
                }
            }
        }
        let chip = Chip::AppleM2;
        let target = TargetCpu::detect();
        let mut cpu = Cpu::of(
            chip,
            code,
            Pstate {
                el: 0,
                sp: false,
                daif: 0,
                ..Pstate::reset(0)
            },
        );
        for (register, value) in [
            // SA0: accesses through SP check it, as macOS has them do.
            // EnIB: PACIBSP and RETAB sign and authenticate.
            (Register::SCTLR_EL1, 1 | 1 << 2 | 1 << 4 | 1 << 12 | 1 << 30),
            (
                Register::TCR_EL1,
                17 | 1 << 8 | 1 << 10 | 3 << 12 | 1 << 23 | 5 << 32,
            ),
            (Register::MAIR_EL1, 0xff),
            (Register::TTBR0_EL1, table),
            (Register::CPACR_EL1, 3 << 20),
            (Register::VBAR_EL1, vector),
            (Register::HCR_EL2, 1 << 31 | 1 << 40 | 1 << 41),
        ] {
            cpu.registers.set_raw(register, 0, value);
        }
        let mut fixed =
            identification::derive(chip, target, true, identification::Speculation::NONE);
        fixed.push((encodings::MIDR_EL1, 0x611f_0320));
        fixed.push((encodings::DCZID_EL0, 4));
        let profile = CpuProfile {
            name: "footprint benchmark",
            chip,
            counter_frequency: 24_000_000,
            fixed,
            processors: vec![],
        };
        let window = Memory::new(window, true, large)?;
        let range = (
            window.address as u64,
            (window.address + window.bytes) as u64,
        );
        let host = BenchHost {
            ram,
            window,
            runner: NativeRunner::new(vec![range])?,
            entry: NativeMapping::new(&stela_compiler::x86_64::pinned::entry())?,
            runs: 0,
        };
        let mut machine = Machine::new(cpu, host, NoDevices, profile, target);
        let end = code + program.end as u64 * 4;
        machine.set_breakpoints(&[end]);
        if number("FOOTPRINT_TIER2", 0) != 0 {
            machine.set_tier2(Some(Tier2Options {
                check: false,
                threshold: 1,
                check_every: 1,
            }));
        }
        let mut state = GuestState::default();
        state.x[19] = data + PAGE;
        state.x[20] = data + PAGE;
        state.x[22] = 1;
        state.sp = data + 12 * PAGE;
        Ok(Self {
            machine,
            code,
            end,
            state,
            lists: [hot, interleaved],
        })
    }

    /// Call every root of list `list` once, in native runs of at most
    /// `chunk` blocks.
    fn pass(&mut self, list: usize, chunk: u64) -> Result<()> {
        let mut state = self.state.clone();
        state.x[23] = self.lists[list];
        self.machine.cpu.state = state;
        self.machine.cpu.pc = self.code;
        while self.machine.cpu.pc != self.end {
            let before = self.machine.cpu.retired;
            self.machine.run(self.machine.statistics.blocks + chunk);
            ensure!(self.machine.cpu.retired != before, "no progress");
        }
        ensure!(
            self.machine.cpu.pc == self.end,
            "ended at {:#x}",
            self.machine.cpu.pc
        );
        Ok(())
    }
}

/// The guest's data: X19's and X20's slots, the stack and the lists.
const DATA_PAGES: u64 = 16;

/// Run `program` in long native runs, whose returns take their calls'
/// frames, and as one block to a run, which none does: the registers, memory
/// and instruction count they end with must be the same.
fn ends_the_same(program: &Program) -> Result<()> {
    let mut bench = Bench::new(program, 16 << 20)?;
    let data = bench.lists[0] - DATA_PAGES * PAGE;
    let clean = vec![0u8; (DATA_PAGES * PAGE) as usize];
    let (mut ends, mut ran) = (Vec::new(), Vec::new());
    // The first passes compile and link; the last two are compared too.
    for chunk in [u64::MAX >> 1, 700, u64::MAX >> 1, 1] {
        assert!(bench.machine.host.write_ram(data, &clean));
        let (retired, runs) = (bench.machine.cpu.retired, bench.machine.host.runs);
        bench.pass(0, chunk)?;
        let mut memory = clean.clone();
        assert!(bench.machine.host.read_ram(data, &mut memory));
        let state = &bench.machine.cpu.state;
        ends.push((
            state.x,
            state.sp,
            state.nzcv,
            bench.machine.cpu.retired - retired,
            memory,
        ));
        ran.push(bench.machine.host.runs - runs);
    }
    assert!(ran[3] > 8 * ran[2], "native runs of the passes: {ran:?}");
    let mut ends = ends.into_iter();
    let first = ends.next().expect("four passes");
    assert!(first.3 > 1000, "{} instructions", first.3);
    for end in ends {
        assert!(end == first, "registers {:x?} {:x?}", end.0, first.0);
    }
    Ok(())
}

/// Calls, returns, signed ones among them, and the branches between them.
#[test]
fn call_trees_end_the_same_in_long_native_runs_and_one_block_at_a_time() -> Result<()> {
    ends_the_same(&program(70, 0))
}

/// Returns that are not to their own call: one word past it, or to the
/// caller's caller as an unwinder's is, each of which leaves a frame that
/// the returns after it must not take; and a recursion deeper than the
/// frames one run may keep.
#[test]
fn returns_elsewhere_and_deep_recursion_end_the_same_in_every_length_of_run() -> Result<()> {
    const PUSH: u32 = 0xa9be_7bfd; // stp x29,x30,[sp,#-32]!
    const POP: u32 = 0xa8c2_7bfd; // ldp x29,x30,[sp],#32
    // add xN,xN,#immediate; tbz x9,#bit,words
    let add =
        |register: u32, immediate: u32| 0x9100_0000 | immediate << 10 | register << 5 | register;
    let tbz = |bit: u32, words: u32| 0x3600_0000 | bit << 19 | words << 5 | 9;
    let mut program = program(TREE, 0);
    let first = FUNCTION_WORDS;
    let code = [
        PUSH, // the caller's caller
        bl(5),
        add(0, 1),
        add(1, 1),
        POP,
        a64::RET,
        PUSH, // the caller
        bl(5),
        add(2, 1),
        add(3, 1),
        POP,
        a64::RET,
        add(9, 1), // returns to its call, past it, and to its caller's
        tbz(0, 6),
        tbz(1, 3),
        add(30, 4),
        a64::RET,
        POP,
        a64::RET,
        a64::RET,
        PUSH,                        // 400 calls deep
        0xd280_0000 | 400 << 5 | 10, // mov x10,#400
        bl(3),
        POP,
        a64::RET,
        PUSH,
        0xd100_054a, // sub x10,x10,#1
        a64::cbz(10, 2),
        bl(-3),
        POP,
        a64::RET,
    ];
    program.words[first..first + code.len()].copy_from_slice(&code);
    program.hot = [first, first, first, first, first + 20].repeat(8);
    program.interleaved = program.hot.clone();
    ends_the_same(&program)
}

#[test]
#[ignore = "manual: opt-in"]
fn a_large_footprint_in_host_cycles_per_instruction() -> Result<()> {
    let sizes = std::env::var("FOOTPRINT_SIZES").unwrap_or("16,256,1024,4096".into());
    let cold = number("FOOTPRINT_COLD", 0);
    for size in sizes.split(',') {
        let functions: usize = size.parse()?;
        let mut program = program(functions, cold);
        let trees = program.hot.len();
        // A small program goes round many times in one pass, or its counts
        // would be the engine's at the pass's end.
        while program.hot.len() < 2048 {
            program.hot.extend_from_within(..trees);
        }
        let hot = program.hot.len();
        let window = (functions * (1 + cold) * 8192)
            .next_multiple_of(LARGE)
            .max(64 << 20);
        let mut bench = Bench::new(&program, window)?;
        bench.pass(1, u64::MAX >> 1)?;
        // The engine samples hot exits once a native run and promotes them
        // every thousand: short runs, as interrupts and exits make a
        // guest's, of a length that varies, or they would end at the same
        // few exits each time.
        let mut lengths = Rng(0x2545_f491_4f6c_dd1d);
        let warm = (number("FOOTPRINT_WARM", 600_000_000) / (hot * TREE * 40)).max(20);
        for _ in 0..warm {
            bench.pass(0, 500 + lengths.below(1000) as u64)?;
        }
        let passes = (number("FOOTPRINT_RUN", 40_000_000) / (hot * TREE * 40)).max(5);
        let mut line = String::new();
        let mut cycles = Vec::new();
        let runs = bench.machine.host.runs;
        let mut all = 0;
        for group in &GROUPS {
            let counters = Counters::open(group)?;
            let retired = bench.machine.cpu.retired;
            let counts = counters.count(|| {
                for _ in 0..passes {
                    bench.pass(0, u64::MAX >> 1)?;
                }
                Ok(())
            })?;
            let ran = (bench.machine.cpu.retired - retired) as f64;
            all += ran as u64;
            cycles.push(counts[0] as f64 / ran);
            for (count, (name, _)) in counts[1..].iter().zip(group) {
                line += &format!(" {name}={:.2}", *count as f64 * 1000.0 / ran);
            }
        }
        cycles.sort_by(f64::total_cmp);
        eprintln!(
            "footprint functions={} cold={cold} instructions={all} runs_per_million={:.1} cycles/insn median={:.3} min={:.3} max={:.3} | per 1000 guest instructions:{line}",
            trees * TREE,
            (bench.machine.host.runs - runs) as f64 * 1e6 / all as f64,
            cycles[cycles.len() / 2],
            cycles[0],
            cycles[cycles.len() - 1],
        );
        let statistics = &bench.machine.statistics;
        eprintln!(
            "  compiled={} links={} stamped={} chained={} cell_probes={}",
            statistics.compiled,
            statistics.links,
            statistics.stamped_tails,
            statistics.chained,
            statistics.cell_probes
        );
    }
    Ok(())
}
