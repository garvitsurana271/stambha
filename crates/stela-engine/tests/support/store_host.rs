//! Bounded native test host: only explicitly owned code/data/table pages.
use anyhow::{Result, ensure};
use std::{collections::BTreeMap, sync::{Arc, Mutex, atomic::{AtomicBool, AtomicUsize, Ordering}}};
use stela_compiler::{GuestState, TargetCpu};
use stela_contracts::{Chip, identity::Identity};
use stela_engine::{
    execution::{platform::Mapping as NativeMapping, reference::NativeRunner},
    machine::{
        Cpu, CpuProfile, Devices, FaultCause, Host, InstallError, Machine, NativeCode, NativeExit,
        engine::{Hub, Kick, WorkerProfile},
        NoDevices, Regime, exception::Pstate, identification, mmu, registers::encodings,
        system::Register,
    },
};
#[path = "store_host_memory.rs"]
mod memory;
use memory::{Access, RegionMemory};

const PAGE: usize = 4096;
const PAGES: usize = 4;
const BYTES: usize = PAGE * PAGES;
/// Inaccessible bytes reserved on each side of a region. Native code
/// reaches guest addresses as host addresses, so an access the guest's
/// tables do not map must fault in the host too: past an unguarded region
/// it read or wrote whatever the process had mapped there (another
/// region, an engine allocation), which corrupted the run at random.
/// Every test loop walks from inside its region in steps far below this.
const GUARD: usize = 16 * PAGE;

struct Region {
    address: u64,
    guard: usize,
    memory: RegionMemory,
    bytes: usize,
    guest_page: usize,
    readable: Vec<AtomicBool>,
}
impl Region {
    fn offset(&self, address: u64, bytes: usize) -> Option<usize> {
        let offset = usize::try_from(address.checked_sub(self.address)?).ok()?;
        let end = offset.checked_add(bytes)?;
        if end > self.bytes {
            return None;
        }
        if bytes != 0 && (offset / PAGE..=(end - 1) / PAGE).any(|page| !self.readable[page].load(Ordering::Acquire)) {
            return None;
        }
        Some(offset)
    }
    fn read(&self, address: u64, out: &mut [u8]) -> bool {
        if self.offset(address, out.len()).is_none() {
            return false;
        }
        // SAFETY: the OS mapping and every touched page are readable;
        // this distinct Rust output does not alias the externally mapped RAM.
        unsafe {
            core::ptr::copy_nonoverlapping(address as *const u8, out.as_mut_ptr(), out.len())
        };
        true
    }
    fn write(&self, address: u64, bytes: &[u8]) -> bool {
        if self.offset(address, bytes.len()).is_none() {
            return false;
        }
        // SAFETY: this bounded private RW mapping is idle outside a native run;
        // no Rust data reference covers it and the source is separate storage.
        unsafe { core::ptr::copy_nonoverlapping(bytes.as_ptr(), address as *mut u8, bytes.len()) };
        true
    }
}
pub struct Mapping(pub u64, Arc<Region>);
impl Mapping {
    pub fn new() -> Result<Self> {
        Self::guarded(GUARD)
    }

    /// A mapping with `guard` inaccessible bytes on each side, a page
    /// multiple: real code reaches PC-relative data far past [`GUARD`].
    #[allow(dead_code, reason = "not every test that includes this host uses it")]
    pub fn guarded(guard: usize) -> Result<Self> {
        ensure!(guard.is_multiple_of(PAGE), "guard of whole pages");
        Self::with_pages(BYTES, PAGE, guard)
    }

    #[allow(dead_code, reason = "the cross-page regression uses the larger guest granule")]
    pub fn guest_16k() -> Result<Self> {
        const GUEST_PAGE: usize = 16 * 1024;
        Self::with_pages(2 * GUEST_PAGE, GUEST_PAGE, GUARD)
    }

    fn with_pages(bytes: usize, guest_page: usize, guard: usize) -> Result<Self> {
        let memory = RegionMemory::new(guard + bytes + guard + guest_page - PAGE)?;
        let address = (memory.address() + guard as u64).next_multiple_of(guest_page as u64);
        let guard = (address - memory.address()) as usize;
        memory.protect(guard, bytes, Access::Data)?;
        let mapping = Self(
            address,
            Arc::new(Region {
                address,
                guard,
                memory,
                bytes,
                guest_page,
                readable: (0..bytes / PAGE).map(|_| AtomicBool::new(true)).collect(),
            }),
        );
        ensure!(
            address != 0 && address < (1 << 47),
            "test mapping exceeds declared 47bit guest range"
        );
        Ok(mapping)
    }

    pub fn write(&self, address: u64, bytes: &[u8]) -> bool {
        self.1.write(address, bytes)
    }
    pub fn read(&self, address: u64, bytes: usize) -> Option<Vec<u8>> {
        let mut out = vec![0; bytes];
        self.1.read(address, &mut out).then_some(out)
    }
    pub fn protect(&self, offset: usize, bytes: usize, readable: bool) -> Result<()> {
        ensure!(
            offset.is_multiple_of(PAGE)
                && bytes.is_multiple_of(PAGE)
                && offset.checked_add(bytes).is_some_and(|end| end <= self.1.bytes),
            "protection range"
        );
        let flags = if readable {
            Access::Data
        } else {
            Access::None
        };
        self.1.memory.protect(self.1.guard + offset, bytes, flags)?;
        for page in offset / PAGE..(offset + bytes) / PAGE {
            self.1.readable[page].store(readable, Ordering::Release);
        }
        Ok(())
    }
}

#[repr(C, align(16384))]
struct Table([u64; 2048]);
struct Tables {
    root: u64,
    pages: BTreeMap<u64, Box<Table>>,
    page: usize,
}
impl Tables {
    fn new(regions: &[Arc<Region>], vector: u64, user: bool, page: usize) -> Self {
        let mut tables = Self {
            root: 0,
            pages: BTreeMap::new(),
            page,
        };
        tables.root = tables.allocate();
        for region in regions {
            for offset in (0..region.bytes).step_by(page) {
                let address = region.address + offset as u64;
                let mut current = tables.root;
                for &shift in tables.levels() {
                    let index = tables.index(address, shift);
                    let mut entry = tables.pages[&current].0[index];
                    if entry == 0 {
                        entry = tables.allocate() | 3;
                        tables.pages.get_mut(&current).unwrap().0[index] = entry;
                    }
                    current = entry & !((page as u64) - 1);
                }
                // AF, inner-shareable Normal-WB attribute0. Code/data are
                // EL0 RW. The ERET vector is privileged-only and EL0 XN;
                // architectural EL1 execution excludes EL0-writable pages.
                let leaf = tables.index(address, page.trailing_zeros());
                tables.pages.get_mut(&current).unwrap().0[leaf] =
                    address
                        | 3
                        | (if user && region.address != vector {
                            1 << 6
                        } else {
                            1 << 54
                        })
                        | (3 << 8)
                        | (1 << 10);
            }
        }
        tables
    }
    fn allocate(&mut self) -> u64 {
        let page = Box::new(Table([0; 2048]));
        let address = (&raw const *page) as u64;
        self.pages.insert(address, page);
        address
    }
    fn read(&self, address: u64, out: &mut [u8]) -> bool {
        let page_mask = (self.page as u64) - 1;
        let Some(page) = self.pages.get(&(address & !page_mask)) else {
            return false;
        };
        let offset = (address & page_mask) as usize;
        if offset.checked_add(out.len()).is_none_or(|end| end > self.page) {
            return false;
        }
        // SAFETY: initialized immutable table bytes, kept through the run,
        // copied to a disjoint caller buffer within this one page.
        unsafe {
            core::ptr::copy_nonoverlapping(
                (&raw const **page).cast::<u8>().add(offset),
                out.as_mut_ptr(),
                out.len(),
            )
        };
        true
    }

    fn levels(&self) -> &'static [u32] {
        match self.page {
            4096 => &[39, 30, 21],
            16384 => &[36, 25],
            _ => unreachable!("unsupported test granule"),
        }
    }

    fn index(&self, address: u64, shift: u32) -> usize {
        ((address >> shift) as usize) & (self.page / 8 - 1)
    }

    fn leaf(&self, address: u64) -> Option<(u64, usize)> {
        let mut table = self.root;
        for &shift in self.levels() {
            let entry = self.pages.get(&table)?.0[self.index(address, shift)];
            if entry & 3 != 3 {
                return None;
            }
            table = entry & !((self.page as u64) - 1);
        }
        Some((table, self.index(address, self.page.trailing_zeros())))
    }
}

/// One mapping of installed code, which installs fill in order at
/// [`INSTALL_ALIGNMENT`] as the boot host's arena does: a mapping per
/// install put every block at offset 0 of a page of its own, where the
/// blocks of a loop share the host's op cache sets and run from its
/// decoders instead.
struct Executable {
    address: u64,
    bytes: usize,
    memory: RegionMemory,
}

#[derive(Clone)]
struct TlbiTrackedPage {
    region: Arc<Region>,
    address: u64,
    offset: usize,
    guest_page: usize,
}

pub struct NativeHost {
    regions: Vec<Arc<Region>>,
    tables: Arc<Mutex<Tables>>,
    code: Vec<Executable>,
    runner: NativeRunner,
    entry: NativeMapping,
    vector: u64,
    entry_el: u8,
    now: u64,
    tlbi_invalidations: Arc<AtomicUsize>,
    tlbi_tracked: Option<TlbiTrackedPage>,
}
impl NativeHost {
    pub fn lower_synchronous(&self) -> u64 {
        self.vector + 0x400
    }

    #[allow(dead_code, reason = "used by the 2-vCPU TLBI regression")]
    pub fn privileged_spin(&self) -> u64 {
        self.vector + 0x480
    }

    #[allow(dead_code, reason = "used by the 2-vCPU TLBI regression")]
    pub fn tlbi_invalidations(&self) -> usize {
        self.tlbi_invalidations.load(Ordering::Acquire)
    }

    #[allow(dead_code, reason = "used by the interrupt regression")]
    pub fn advance_to(&mut self, now: u64) {
        assert!(now >= self.now);
        self.now = now;
    }

    /// Change the identity-mapped test leaf before execution, or before
    /// resuming from an abort (the test controls host protection separately
    /// or receives a broadcast TLBI on another vCPU).
    #[allow(dead_code, reason = "used by the cross-page fixture")]
    pub fn set_guest_page(&self, address: u64, present: bool, read_only: bool) {
        let mut tables = self.tables.lock().unwrap();
        let (table, index) = tables.leaf(address).expect("owned guest page");
        let entry = &mut tables.pages.get_mut(&table).unwrap().0[index];
        *entry = (*entry & !(1 | (1 << 7))) | u64::from(present) | (u64::from(read_only) << 7);
    }

    fn sync_tracked_page(&self) {
        let Some(tracked) = &self.tlbi_tracked else {
            return;
        };
        let entry = {
            let tables = self.tables.lock().unwrap();
            let (table, index) = tables.leaf(tracked.address).expect("tracked guest page");
            tables.pages[&table].0[index]
        };
        let present = entry & 1 != 0;
        let read_only = entry & (1 << 7) != 0;
        let access = if !present {
            Access::None
        } else if read_only {
            Access::ReadOnly
        } else {
            Access::Data
        };
        tracked
            .region
            .memory
            .protect(tracked.region.guard + tracked.offset, tracked.guest_page, access)
            .unwrap();
        let start = tracked.offset / PAGE;
        let count = tracked.guest_page / PAGE;
        for page in start..start + count {
            tracked.region.readable[page].store(present, Ordering::Release);
        }
    }

    /// Make the mapped pages of `[address, address + bytes)` guarded pages
    /// (FEAT_BTI's GP, bit 50 of their stage-1 descriptors), before the
    /// machine first fetches from them.
    #[allow(dead_code, reason = "not every test that includes this host uses it")]
    pub fn guard(&mut self, address: u64, bytes: usize) {
        let mut tables = self.tables.lock().unwrap();
        let page_bytes = tables.page;
        for page in (address..address + bytes as u64).step_by(page_bytes) {
            let (table, index) = tables.leaf(page).expect("guard a mapped page");
            let entry = &mut tables.pages.get_mut(&table).unwrap().0[index];
            assert!(*entry & 1 != 0, "guard a mapped page");
            *entry |= 1 << 50;
        }
    }

    /// Make the mapped pages of `[address, address + bytes)` EL1's alone
    /// (AP[1] clear), which EL1 may execute, before the machine first
    /// fetches from them.
    #[allow(dead_code, reason = "not every test that includes this host uses it")]
    pub fn privileged(&mut self, address: u64, bytes: usize) {
        for page in (address..address + bytes as u64).step_by(PAGE) {
            let mut table = self.tables.root;
            for shift in [39, 30, 21] {
                table = self.tables.pages[&table].0[((page >> shift) & 511) as usize] & !0xfff;
            }
            let entry =
                &mut self.tables.pages.get_mut(&table).unwrap().0[((page >> 12) & 511) as usize];
            assert!(*entry & 1 != 0, "privilege a mapped page");
            *entry &= !(1 << 6);
        }
    }
}
impl Host for NativeHost {
    fn read_ram(&mut self, address: u64, out: &mut [u8]) -> bool {
        self.tables.lock().unwrap().read(address, out)
            || self.regions.iter().any(|region| region.read(address, out))
    }
    fn write_ram(&mut self, address: u64, bytes: &[u8]) -> bool {
        self.regions
            .iter()
            .any(|region| region.write(address, bytes))
    }
    fn install(&mut self, bytes: &[u8]) -> Result<NativeCode, InstallError> {
        let length = bytes.len().div_ceil(PAGE) * PAGE;
        let memory = RegionMemory::new(length).map_err(|_| InstallError::Full)?;
        let address = memory.address();
        memory.protect(0, length, Access::Data).map_err(|_| InstallError::Full)?;
        // SAFETY: fresh RW mapping is disjoint from compiler output; no entry
        // escapes before its initialized bytes become RX.
        unsafe { core::ptr::copy_nonoverlapping(bytes.as_ptr(), address as *mut u8, bytes.len()) };
        memory.protect(0, length, Access::Code).map_err(|_| InstallError::Full)?;
        self.code.push(Executable { address, bytes: length, memory });
        self.runner.set_ranges(
            self.code
                .iter()
                .map(|code| (code.address, code.address + code.bytes as u64))
                .collect(),
        );
        Ok(NativeCode(address as usize))
    }
    fn read_native(&mut self, native: NativeCode, bytes: &mut [u8]) -> bool {
        let Some(end) = native.0.checked_add(bytes.len()) else {
            return false;
        };
        if !self.code.iter().any(|code| {
            native.0 as u64 >= code.address && end as u64 <= code.address + code.bytes as u64
        }) {
            return false;
        }
        // SAFETY: this owner keeps the idle readable executable mmap through
        // fault settlement; no address/reference escapes and discard owns munmap.
        unsafe {
            core::ptr::copy_nonoverlapping(native.0 as *const u8, bytes.as_mut_ptr(), bytes.len());
        }
        true
    }

    fn patch(&mut self, native: NativeCode, bytes: &[u8]) {
        let mapping = self
            .code
            .iter()
            .find(|code| {
                native.0 as u64 >= code.address
                    && (native.0 as u64)
                        .checked_add(bytes.len() as u64)
                        .is_some_and(|end| end <= code.address + code.bytes as u64)
            })
            .unwrap();
        // SAFETY: the mapping is idle; Machine patches only outside
        // invocation. No executable or byte reference escapes this owner.
        mapping.memory.protect(0, mapping.bytes, Access::Data).unwrap();
        unsafe { core::ptr::copy_nonoverlapping(bytes.as_ptr(), native.0 as *mut u8, bytes.len()) };
        mapping.memory.protect(0, mapping.bytes, Access::Code).unwrap();
    }
    fn discard_code(&mut self) {
        self.runner.set_ranges(vec![]);
        self.code.clear();
    }
    unsafe fn execute(&mut self, native: NativeCode, state: &mut GuestState) -> NativeExit {
        // SAFETY: Machine keeps this installed block and its block ABI, all
        // reachable mappings and the distinct GuestState for the whole call.
        match unsafe { self.runner.run_through(self.entry.entry(), native.0, state) } {
            Ok(exit) => NativeExit::Exit {
                next_pc: exit.next_pc,
                kind: exit.kind,
            },
            Err(fault) => {
                let cause = fault.check_cause().unwrap_or_else(|| {
                    let permission = {
                        let tables = self.tables.lock().unwrap();
                        tables.leaf(fault.address).is_some_and(|(table, index)| {
                            tables.pages[&table].0[index] & 1 != 0
                        })
                    };
                    FaultCause::Guest(mmu::Fault {
                        kind: if permission {
                            mmu::FaultKind::Permission
                        } else {
                            mmu::FaultKind::Translation
                        },
                        level: 3,
                        second_stage: None,
                    })
                });
                NativeExit::Fault(
                    fault.native(fault.rip.wrapping_sub(native.0 as u64) as usize, cause),
                )
            }
        }
    }
    fn report(&mut self, event: &stela_engine::machine::Event) {
        if let stela_engine::machine::Event::Exception { from_el, .. } = event {
            assert_eq!(*from_el, self.entry_el, "unexpected test-kernel exception: {event:?}");
        }
    }
    fn set_regime(&mut self, _: &Regime) {}
    fn invalidate_translations(&mut self) {
        self.sync_tracked_page();
    }
    fn invalidate_reach(&mut self, reach: mmu::tlbi::Reach, _everywhere: mmu::tlbi::Everywhere) {
        if reach != mmu::tlbi::Reach::Nothing {
            self.tlbi_invalidations.fetch_add(1, Ordering::AcqRel);
            self.sync_tracked_page();
        }
    }
    fn counter(&mut self) -> u64 {
        self.now
    }
    fn arm_timer(&mut self, _: Option<u64>) {}
    fn wait_for_interrupt(&mut self) {
        panic!("store validation never waits")
    }
}

pub fn machine(
    code: &Mapping,
    data: &Mapping,
    words: &[u32],
    target: TargetCpu,
) -> Result<Machine<NativeHost, NoDevices>> {
    machine_with_devices(
        code, data, words, target, NoDevices,
        Pstate { el: 0, sp: false, daif: 0, ..Pstate::reset(0) },
    )
}

pub fn machine_with_devices<D: Devices>(
    code: &Mapping,
    data: &Mapping,
    words: &[u32],
    target: TargetCpu,
    devices: D,
    pstate: Pstate,
) -> Result<Machine<NativeHost, D>> {
    ensure!(
        code.write(
            code.0,
            &words
                .iter()
                .flat_map(|word| word.to_le_bytes())
                .collect::<Vec<_>>()
        ),
        "write code"
    );
    let page = code.1.guest_page;
    ensure!(data.1.guest_page == page, "test RAM must use one guest granule");
    let vector = Mapping::with_pages(page, page, GUARD)?;
    ensure!(
        vector.write(vector.0 + 0x400, &0xd69f_03e0u32.to_le_bytes()),
        "write ERET vector"
    );
    let regions = vec![Arc::clone(&code.1), Arc::clone(&data.1), Arc::clone(&vector.1)];
    let tables = Tables::new(&regions, vector.0, pstate.el == 0, page);
    let root = tables.root;
    let tables = Arc::new(Mutex::new(tables));
    let chip = Chip::AppleM2;
    let mut cpu = Cpu::of(chip, code.0, pstate);
    for (register, value) in [
        (Register::SCTLR_EL1, 1 | (1 << 2) | (1 << 12)),
        (
            Register::TCR_EL1,
            17 | (1 << 8) | (1 << 10) | (3 << 12) | (u64::from(page == 16384) << 15)
                | (1 << 23) | (5 << 32),
        ),
        (Register::MAIR_EL1, 0xff),
        (Register::TTBR0_EL1, root),
        (Register::CPACR_EL1, 3 << 20),
        (Register::VBAR_EL1, vector.0),
        (Register::HCR_EL2, 1 << 31 | 1 << 40 | 1 << 41),
    ] {
        cpu.registers.set_raw(register, 0, value);
    }
    let mut fixed = identification::derive(chip, target, true, identification::Speculation::NONE);
    fixed.push((encodings::MIDR_EL1, 0x611f_0320));
    // 64-byte DC ZVA blocks, as an M2's.
    fixed.push((encodings::DCZID_EL0, 4));
    let profile = CpuProfile {
        name: "bounded native store validation",
        chip,
        counter_frequency: 24_000_000,
        fixed,
        processors: vec![],
    };
    let host = NativeHost {
        regions,
        tables,
        code: vec![],
        runner: NativeRunner::new(vec![])?,
        entry: NativeMapping::new(&stela_compiler::x86_64::pinned::entry())?,
        vector: vector.0,
        entry_el: pstate.el,
        now: 0,
        tlbi_invalidations: Arc::new(AtomicUsize::new(0)),
        tlbi_tracked: None,
    };
    let mut machine = Machine::new(cpu, host, devices, profile, target);
    machine.set_breakpoints(&[
        machine.host.lower_synchronous(),
        code.0 + words.len() as u64 * 4,
    ]);
    Ok(machine)
}

#[allow(dead_code, reason = "used by the 2-vCPU TLBI regression")]
struct NoKick;
impl Kick for NoKick {
    fn kick(&self, _pe: usize) {}
}

#[allow(dead_code, reason = "used by the 2-vCPU TLBI regression")]
pub struct SecondarySpec {
    worker: WorkerProfile,
    hub: Arc<Hub>,
    core_locks: Arc<stela_engine::machine::ctrr::CoreLocks>,
    regions: Vec<Arc<Region>>,
    tables: Arc<Mutex<Tables>>,
    code_pe1_addr: u64,
    code_pe1_len: usize,
    vector_addr: u64,
}

impl SecondarySpec {
    #[allow(dead_code, reason = "used by the 2-vCPU TLBI regression")]
    pub fn start(self) -> Result<Machine<NativeHost, NoDevices>> {
        let host1 = NativeHost {
            regions: self.regions,
            tables: self.tables,
            code: vec![],
            runner: NativeRunner::new(vec![])?,
            entry: NativeMapping::new(&stela_compiler::x86_64::pinned::entry())?,
            vector: self.vector_addr,
            entry_el: 2,
            now: 0,
            tlbi_invalidations: Arc::new(AtomicUsize::new(0)),
            tlbi_tracked: None,
        };
        let cpu1 = Cpu::of(self.worker.chip(), self.code_pe1_addr, Pstate::reset(2));
        let mut pe1 = self
            .worker
            .start(cpu1, host1, NoDevices, 1)
            .map_err(|e| anyhow::anyhow!("pe1 worker start: {e}"))?;
        pe1.set_regions(false);
        if let Err(stop) = pe1.start_parallel(self.hub, self.core_locks, self.code_pe1_addr) {
            anyhow::bail!("pe1 start_parallel stopped: {stop:?}");
        }
        pe1.set_breakpoints(&[self.code_pe1_addr + (self.code_pe1_len as u64 - 1) * 4]);
        Ok(pe1)
    }
}

#[allow(dead_code, reason = "used by the 2-vCPU TLBI regression")]
pub fn machine_pair_16k(
    code_pe0: &Mapping,
    code_pe1: &Mapping,
    data: &Mapping,
    words_pe0: &[u32],
    words_pe1: &[u32],
    target: TargetCpu,
) -> Result<(Machine<NativeHost, NoDevices>, SecondarySpec, Arc<Hub>)> {
    let page = code_pe0.1.guest_page;
    ensure!(page == 16 * 1024 && code_pe1.1.guest_page == page && data.1.guest_page == page);
    let encode = |words: &[u32]| -> Vec<u8> {
        words.iter().flat_map(|word| word.to_le_bytes()).collect()
    };
    ensure!(code_pe0.write(code_pe0.0, &encode(words_pe0)), "write pe0 code");
    ensure!(
        code_pe0.write(code_pe0.0 + 0x100, &encode(&[0xd503_201f, 0x17ff_ffff])),
        "write pe0 spin"
    );
    ensure!(code_pe1.write(code_pe1.0, &encode(words_pe1)), "write pe1 code");
    let vector = Mapping::with_pages(page, page, GUARD)?;
    ensure!(vector.write(vector.0 + 0x400, &0xd69f_03e0u32.to_le_bytes()), "write ERET vector");
    ensure!(
        vector.write(vector.0 + 0x480, &encode(&[0xd503_201f, 0x17ff_ffff])),
        "write EL1 spin"
    );

    let regions = vec![
        Arc::clone(&code_pe0.1),
        Arc::clone(&code_pe1.1),
        Arc::clone(&data.1),
        Arc::clone(&vector.1),
    ];
    let tables = Tables::new(&regions, vector.0, true, page);
    let root = tables.root;
    let tables = Arc::new(Mutex::new(tables));

    let chip = Chip::AppleM2;
    let pstate0 = Pstate { el: 0, sp: false, daif: 0, ..Pstate::reset(0) };
    let mut cpu0 = Cpu::of(chip, code_pe0.0, pstate0);
    for (register, value) in [
        (Register::SCTLR_EL1, 1 | (1 << 2) | (1 << 12)),
        (
            Register::TCR_EL1,
            17 | (1 << 8) | (1 << 10) | (3 << 12) | (1 << 15) | (1 << 23) | (5 << 32),
        ),
        (Register::MAIR_EL1, 0xff),
        (Register::TTBR0_EL1, root),
        (Register::CPACR_EL1, 3 << 20),
        (Register::VBAR_EL1, vector.0),
        (Register::HCR_EL2, 1 << 31 | 1 << 40 | 1 << 41),
    ] {
        cpu0.registers.set_raw(register, 0, value);
    }
    let mut fixed = identification::derive(chip, target, true, identification::Speculation::NONE);
    fixed.push((encodings::MIDR_EL1, 0x611f_0320));
    fixed.push((encodings::DCZID_EL0, 4));
    let processors = (0..2)
        .map(|pe| Identity {
            midr: 0x611f_0320,
            mpidr: 0x8000_0000 | ((pe as u64) << 8),
            clock: None,
            caches: None,
        })
        .collect();
    let profile = CpuProfile {
        name: "2-vCPU bounded native store validation",
        chip,
        counter_frequency: 24_000_000,
        fixed,
        processors,
    };

    let host0 = NativeHost {
        regions: regions.clone(),
        tables: Arc::clone(&tables),
        code: vec![],
        runner: NativeRunner::new(vec![])?,
        entry: NativeMapping::new(&stela_compiler::x86_64::pinned::entry())?,
        vector: vector.0,
        entry_el: 0,
        now: 0,
        tlbi_invalidations: Arc::new(AtomicUsize::new(0)),
        tlbi_tracked: Some(TlbiTrackedPage {
            region: Arc::clone(&data.1),
            address: data.0 + page as u64,
            offset: page,
            guest_page: page,
        }),
    };
    let mut pe0 = Machine::new(cpu0, host0, NoDevices, profile, target);
    pe0.set_regions(false);
    pe0.set_breakpoints(&[
        pe0.host.lower_synchronous(),
        code_pe0.0 + words_pe0.len() as u64 * 4,
    ]);

    let hub = Hub::new(2, NoKick);
    pe0.enter_parallel(Arc::clone(&hub))
        .map_err(|e| anyhow::anyhow!("pe0 enter_parallel: {e:?}"))?;

    let secondary = SecondarySpec {
        worker: pe0.worker_profile(),
        hub: Arc::clone(&hub),
        core_locks: Arc::clone(&pe0.cpu.core_locks),
        regions,
        tables,
        code_pe1_addr: code_pe1.0,
        code_pe1_len: words_pe1.len(),
        vector_addr: vector.0,
    };
    Ok((pe0, secondary, hub))
}
