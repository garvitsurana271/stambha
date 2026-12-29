//! BSP control-plane Host routing during a true all-worker stop. Only the
//! closed native effects cross cores; the Machine and Cpu never do.
mod completion;
pub use completion::HeldRamService;

use super::super::publication;
use super::*;
use crate::machine::engine::{GlobalSpan, HostClock, NativeView, OUTSIDE_KINDS};
use crate::machine::{InstallError, NativeCode, NativeExit, Regime, mmu};
use publication::{
    HostEffect, HostEffectCommand, HostEffectReceipt, WithPayload, WorkerId, WorkerServices,
};
use stela_compiler::{GuestState, context::ExecutionContext, x86_64::table_switch};

/// Synchronous transport to the already-held native owner. Failure must
/// stop before any later source/controller effect or ACK can occur.
pub trait ServiceTransport {
    fn apply(
        &mut self,
        local: &mut dyn Host,
        command: HostEffectCommand,
    ) -> Result<HostEffectReceipt, WithPayload<HostEffectCommand>>;
    fn fail_stopped(&mut self, reason: &'static str) -> !;
}

/// Empty allocation storage only; entries are rebuilt from inventory
/// and recovered frames within each round. No entry carries owner permission.
#[derive(Default)]
pub(super) struct RoundScratch {
    pub(super) bindings: Vec<publication::WorkerBinding>,
    pub(super) expected: Vec<usize>,
    pub(super) seen: Vec<usize>,
}
impl RoundScratch {
    pub(super) fn clear(&mut self) {
        self.bindings.clear();
        self.expected.clear();
        self.seen.clear();
    }
}

/// The one existing Machine Host interface, with scoped physical-owner routing.
/// Canonical RAM access stays on its all-writer owner. The local Host
/// remains the BSP's Host, including native entry and diagnostic reports.
pub struct ServiceHost<H, T> {
    pub(super) local: H,
    pub(super) transport: T,
    ram: Arc<RegisteredSystemRam>,
    services: Vec<WorkerServices>,
    selected: Option<usize>,
    pub(super) round_scratch: RoundScratch,
    pub(super) retained_hold: Option<publication::StoppedWorkers>,
}
/// Existing fixed-owner execution/stop transport, keeping the frame
/// loans and generation-bound owner tokens. No metadata-only completion exists.
///
/// # Safety
/// Every submitted frame must be joined and recovered before return,
/// including error paths. Stop/release operate on all assigned owners;
/// a missing native return or effect must fail stopped without freeing loans.
/// `hold_all` must consume each owner's `WorkerOwner::invalidate`
/// receipt, including its CPU memory barrier, before returning the held cohort.
/// Opening source-service sessions does not issue another owner fence.
pub unsafe trait NativeTransport: ServiceTransport {
    fn initialize(
        &mut self,
        local: &mut dyn Host,
        inventory: &mut publication::WorkerPublications,
        owners: Vec<publication::WorkerOwner>,
    );
    fn execute<'a>(
        &mut self,
        local: &mut dyn Host,
        inventory: &mut publication::WorkerPublications,
        frames: Vec<super::NativeRun<'a>>,
    ) -> Vec<super::NativeRunObservation>;
    /// Execute prepared frames while keeping the idle-owner holds.
    /// The fallback preserves the complete original stop/release protocol;
    /// physical transports may selectively release the exact frame roster and
    /// rejoin their real returns under the stopped request.
    fn execute_held<'a>(
        &mut self,
        local: &mut dyn Host,
        inventory: &mut publication::WorkerPublications,
        frames: Vec<super::NativeRun<'a>>,
        held: publication::StoppedWorkers,
    ) -> (
        Vec<super::NativeRunObservation>,
        publication::StoppedWorkers,
    ) {
        self.release(local, inventory, held);
        let reports = self.execute(local, inventory, frames);
        let held = self.hold_all(local, inventory);
        (reports, held)
    }
    fn hold_all(
        &mut self,
        local: &mut dyn Host,
        inventory: &mut publication::WorkerPublications,
    ) -> publication::StoppedWorkers;
    fn release(
        &mut self,
        local: &mut dyn Host,
        inventory: &mut publication::WorkerPublications,
        held: publication::StoppedWorkers,
    );
}
impl<H: Host, T: ServiceTransport> ServiceHost<H, T> {
    pub fn new(local: H, transport: T, ram: Arc<RegisteredSystemRam>) -> Self {
        Self {
            local,
            transport,
            ram,
            services: Vec::new(),
            selected: None,
            round_scratch: RoundScratch::default(),
            retained_hold: None,
        }
    }
    /// Each linear session was opened from the exact currently-held cohort.
    /// A failed or dropped session leaves publication release refused.
    pub fn begin_services(
        &mut self,
        services: Vec<WorkerServices>,
    ) -> Result<(), Vec<WorkerServices>> {
        if !self.services.is_empty() || self.selected.is_some() || services.is_empty() {
            return Err(services);
        }
        self.services = services;
        Ok(())
    }
    /// Return every session for publication close before cohort release.
    pub fn end_services(&mut self) -> Vec<WorkerServices> {
        self.selected = None;
        core::mem::take(&mut self.services)
    }
    /// Transfer only empty storage. Every next session still comes from the
    /// freshly validated held inventory, never from kept permission.
    pub(super) fn take_empty_service_buffer(&mut self) -> Vec<WorkerServices> {
        if !self.services.is_empty() || self.selected.is_some() {
            self.transport
                .fail_stopped("native service buffer still has active sessions");
        }
        core::mem::take(&mut self.services)
    }

    /// Call only after each drained session passed publication close. Keeping
    /// allocation capacity carries no session, receipt, frame or stop token.
    pub(super) fn retain_empty_service_buffer(&mut self, services: Vec<WorkerServices>) {
        if !services.is_empty() || !self.services.is_empty() || self.selected.is_some() {
            self.transport
                .fail_stopped("native service buffer is not empty after close");
        }
        self.services = services;
    }
    fn effect(&mut self, effect: HostEffect) {
        let Some(index) = self.selected else {
            self.transport
                .fail_stopped("native Host effect has no selected stopped worker");
        };
        let command = match self.services[index].command(effect) {
            Ok(command) => command,
            Err(_) => self
                .transport
                .fail_stopped("native Host effect session refused command"),
        };
        let receipt = match self.transport.apply(&mut self.local, command) {
            Ok(receipt) => receipt,
            Err(_) => self
                .transport
                .fail_stopped("actual held native Host refused its effect"),
        };
        if self.services[index].accept(receipt).is_err() {
            self.transport
                .fail_stopped("actual native Host effect receipt mismatched session");
        }
    }
    fn source_service(&self) -> bool {
        !self.services.is_empty()
    }
    fn native_entry(&mut self) {
        if self.source_service() {
            self.transport
                .fail_stopped("native code entry/patch during stopped source service");
        }
    }
}
impl<H: Host, T: ServiceTransport> Host for ServiceHost<H, T> {
    fn memory_barrier(&mut self) {
        // Source helpers may have performed canonical copyout on the BSP;
        // complete those stores as well as the source PE's native ones.
        self.local.memory_barrier();
        if self.source_service() {
            self.effect(HostEffect::MemoryBarrier);
        }
    }
    fn select_native_service(&mut self, worker: WorkerId) -> bool {
        let selected = self
            .services
            .iter()
            .position(|session| session.binding().worker == worker);
        self.selected = selected;
        selected.is_some()
    }
    fn native_worker(&self) -> Option<WorkerId> {
        self.local.native_worker()
    }
    fn native_cpu_lease(&self) -> Option<crate::NativeCpuLease> {
        self.local.native_cpu_lease()
    }
    #[cfg(feature = "native-profile")]
    fn native_timing(&mut self, phase: super::super::NativeTimingPhase) {
        self.local.native_timing(phase);
    }
    #[cfg(feature = "native-profile")]
    fn native_instruction_sample(&mut self, sample: super::super::NativeInstructionSample<'_>) {
        self.local.native_instruction_sample(sample);
    }
    #[cfg(feature = "native-profile")]
    fn native_timing_work_start(&mut self, work: super::super::NativeTimingWork) -> Option<u64> {
        self.local.native_timing_work_start(work)
    }
    #[cfg(feature = "native-profile")]
    fn native_timing_work_end(&mut self, work: super::super::NativeTimingWork, started: u64) {
        self.local.native_timing_work_end(work, started);
    }
    fn read_ram(&mut self, physical: u64, buffer: &mut [u8]) -> bool {
        // The engine reads guest RAM only once its translation allowed it, and
        // leaves that order to the host (`Host::speculation_barrier`).
        self.local.speculation_barrier();
        // SAFETY: the canonical owner supplies mapping and all-reader
        // exclusion. No identity/raw-RAM fallback is admitted by this adapter.
        unsafe { self.ram.read_physical(physical, buffer).is_ok() }
    }
    fn read_ram_descriptor(&mut self, physical: u64) -> Option<u64> {
        // The canonical owner's one aligned load, as every other PE's host
        // reads descriptors, in place of a byte copy of any length. The walk
        // reads a table only where the entry above it allowed that.
        self.local.speculation_barrier();
        self.ram.read_descriptor(physical).ok()
    }
    fn write_ram(&mut self, physical: u64, data: &[u8]) -> bool {
        // SAFETY: every source/host/alias writer uses this same physical domain.
        unsafe { self.ram.publish_physical(physical, data).is_ok() }
    }
    fn compare_exchange_ram(
        &mut self,
        physical: u64,
        expected: &mut [u8],
        new: &[u8],
    ) -> Option<bool> {
        self.local.compare_exchange_ram(physical, expected, new)
    }
    fn check_ram_range(
        &mut self,
        physical: u64,
        bytes: usize,
        write: bool,
    ) -> Result<(), stela_contracts::dma::DmaError> {
        self.ram
            .check_dma_range(physical, bytes, write)
            .map_err(|_| stela_contracts::dma::DmaError::Memory)
    }
    fn read_ram_progress(
        &mut self,
        physical: u64,
        buffer: &mut [u8],
    ) -> Result<(), stela_contracts::dma::TransferFault> {
        // SAFETY: private DMA staging, same canonical reader/owner contract.
        unsafe { self.ram.read_physical_progress(physical, buffer) }.map_err(|fault| {
            stela_contracts::dma::TransferFault {
                error: stela_contracts::dma::DmaError::Memory,
                completed: fault.completed,
            }
        })
    }
    fn write_ram_progress(
        &mut self,
        physical: u64,
        data: &[u8],
    ) -> Result<(), stela_contracts::dma::TransferFault> {
        // SAFETY: private staging, every writer participates in this same domain.
        unsafe { self.ram.publish_physical(physical, data) }.map_err(|fault| {
            stela_contracts::dma::TransferFault {
                error: stela_contracts::dma::DmaError::Memory,
                completed: fault.completed,
            }
        })
    }
    fn install(&mut self, code: &[u8]) -> Result<NativeCode, InstallError> {
        self.native_entry();
        self.local.install(code)
    }
    fn install_immutable(&mut self, code: &Arc<Vec<u8>>) -> Result<NativeCode, InstallError> {
        self.native_entry();
        self.local.install_immutable(code)
    }
    fn read_native(&mut self, code: NativeCode, bytes: &mut [u8]) -> bool {
        if self.source_service() {
            false
        } else {
            self.local.read_native(code, bytes)
        }
    }
    fn patch(&mut self, code: NativeCode, bytes: &[u8]) {
        self.native_entry();
        self.local.patch(code, bytes);
    }
    fn patch_instruction(
        &mut self,
        code: NativeCode,
        instruction: [u8; stela_compiler::x86_64::chain::PATCH_BYTES],
    ) {
        self.native_entry();
        self.local.patch_instruction(code, instruction);
    }
    fn discard_code(&mut self) {
        if self.source_service() {
            self.effect(HostEffect::DiscardCode);
        } else {
            self.local.discard_code();
        }
    }
    fn code_partitions(&self) -> Option<super::super::CodePartitions> {
        self.local.code_partitions()
    }
    fn reclaim_code(&mut self) -> Option<core::ops::Range<usize>> {
        self.native_entry();
        self.local.reclaim_code()
    }
    fn code_window(&self) -> Option<super::super::CodeWindow> {
        self.local.code_window()
    }
    fn serialize_code(&mut self) {
        // Every install or patch in the board's window ends here.
        self.native_entry();
        self.local.serialize_code();
    }
    fn release_oldest_code(&mut self) -> Option<core::ops::Range<usize>> {
        self.native_entry();
        self.local.release_oldest_code()
    }
    fn memory_low(&self) -> bool {
        self.local.memory_low()
    }
    unsafe fn execute(&mut self, code: NativeCode, state: &mut GuestState) -> NativeExit {
        self.native_entry();
        // SAFETY: caller keeps the existing installed system block contract;
        // stopped source services are excluded above.
        unsafe { self.local.execute(code, state) }
    }
    unsafe fn execute_context(
        &mut self,
        code: NativeCode,
        state: &mut GuestState,
        context: &mut ExecutionContext,
    ) -> Option<NativeExit> {
        self.native_entry();
        // SAFETY: caller keeps context/code/frame owners on this BSP.
        unsafe { self.local.execute_context(code, state, context) }
    }
    fn context_entry(&mut self, code: NativeCode) -> Option<usize> {
        if self.source_service() {
            None
        } else {
            self.local.context_entry(code)
        }
    }
    fn fetch_permitted(&mut self, virtual_address: u64) -> bool {
        self.local.fetch_permitted(virtual_address)
    }
    fn placement(&self) -> mmu::placement::Placement {
        self.local.placement()
    }
    fn translation_helper(&self) -> Option<u64> {
        None
    }
    fn set_regime(&mut self, regime: &Regime) {
        if self.source_service() {
            self.effect(HostEffect::Regime(alloc::boxed::Box::new(*regime)));
        } else {
            self.local.set_regime(regime);
        }
    }
    fn share_lower_globals(&mut self, span: Arc<GlobalSpan>) {
        // The span is of the PE this machine runs, whose data faults only the
        // local host fills: without it they never widen the span, and another
        // PE's TLBI by ASID passes this one by while its shadow still holds a
        // global translation the TLBI removes.
        self.local.share_lower_globals(span);
    }
    fn isolate_predictions(&mut self) {
        if self.source_service() {
            self.effect(HostEffect::IsolatePredictions);
        } else {
            self.local.isolate_predictions();
        }
    }
    fn speculation_barrier(&self) {
        self.local.speculation_barrier();
    }
    fn pan_in_flags(&self) -> bool {
        self.local.pan_in_flags()
    }
    fn native_view(&mut self, from: &Regime, to: &Regime) -> Option<NativeView> {
        // Native code runs on this BSP's local host alone (`execute`), whose
        // regime `set_regime` keeps outside a source service.
        if self.source_service() {
            None
        } else {
            self.local.native_view(from, to)
        }
    }
    fn native_sets(&mut self) -> Option<(u64, table_switch::Cr3)> {
        // Where the local host's sets lie and how its code reaches CR3, which
        // no service changes. A thunk built from `None` switches TTBR0
        // without CR3: the local core would run on in the old address space.
        self.local.native_sets()
    }
    fn native_set(&mut self, controls: &mmu::Controls) -> Option<(u64, u64)> {
        // Inside a source service the regime is the stopped worker's, not the
        // one `set_regime` last gave the local host.
        if self.source_service() {
            None
        } else {
            self.local.native_set(controls)
        }
    }
    fn isolates_predictions(&self) -> bool {
        self.local.isolates_predictions()
    }
    fn code_invalidated(&mut self, page: Option<u64>) {
        if self.source_service() {
            self.effect(HostEffect::CodeInvalidated(page));
        } else {
            self.local.code_invalidated(page);
        }
    }
    fn invalidate_translations(&mut self) {
        if self.source_service() {
            self.effect(HostEffect::InvalidateTranslations);
        } else {
            self.local.invalidate_translations();
        }
    }
    fn invalidate_reach(&mut self, reach: mmu::tlbi::Reach, everywhere: mmu::tlbi::Everywhere) {
        if self.source_service() {
            self.effect(HostEffect::InvalidateReach(alloc::boxed::Box::new((
                reach, everywhere,
            ))));
        } else {
            self.local.invalidate_reach(reach, everywhere);
        }
    }
    fn counter(&mut self) -> u64 {
        self.local.counter()
    }
    fn relax(&mut self) {
        self.local.relax();
    }
    fn tsc_counter(&self) -> Option<(u64, u64)> {
        self.local.tsc_counter()
    }
    fn native_ticks(&self) -> u64 {
        self.local.native_ticks()
    }
    fn outside(&self) -> [[u64; 2]; OUTSIDE_KINDS] {
        self.local.outside()
    }
    fn clock(&self) -> HostClock {
        self.local.clock()
    }
    fn profile_ticks(&mut self) -> u64 {
        self.local.profile_ticks()
    }
    fn profile_boundary(&mut self, phase: crate::machine::engine::step_timing::Phase, now: u64) {
        self.local.profile_boundary(phase, now);
    }
    fn profile_exit(&mut self, slot: usize, now: u64) {
        self.local.profile_exit(slot, now);
    }
    fn profile_idle(&mut self, idle: bool) {
        self.local.profile_idle(idle);
    }
    fn native_stamps(&self) -> [u64; 2] {
        self.local.native_stamps()
    }
    fn profile_code(
        &mut self,
        code: NativeCode,
        bytes: usize,
        regions: &[(u32, crate::machine::engine::step_timing::CodeRegion)],
    ) {
        self.local.profile_code(code, bytes, regions);
    }
    fn profile_blocks(
        &mut self,
        into: &mut [crate::machine::engine::step_timing::BlockSample],
    ) -> usize {
        self.local.profile_blocks(into)
    }
    fn translations(&mut self) -> Option<&mut dyn crate::machine::Translations> {
        self.local.translations()
    }
    fn arm_timer(&mut self, deadline: Option<u64>) {
        if self.source_service() {
            self.effect(HostEffect::ArmTimer(deadline));
        } else {
            self.local.arm_timer(deadline);
        }
    }
    fn wait_for_interrupt(&mut self) {
        if self.source_service() {
            self.transport
                .fail_stopped("waiting inside stopped native source service");
        }
        self.local.wait_for_interrupt();
    }
    fn halts_on_doorbell(&self) -> bool {
        self.local.halts_on_doorbell()
    }
    fn poll_interrupt(&mut self) -> bool {
        if self.source_service() {
            self.transport
                .fail_stopped("waiting inside stopped native source service");
        }
        self.local.poll_interrupt()
    }
    fn host_work_due(&mut self) -> bool {
        !self.source_service() && self.local.host_work_due()
    }
    fn report(&mut self, event: &crate::machine::Event) {
        self.local.report(event);
    }
}

#[cfg(test)]
pub(in crate::machine::engine::shared_memory) mod tests {
    use super::*;
    use crate::machine::{
        Stop,
        engine::publication::{WorkerBinding, WorkerOwner, WorkerPublications},
        engine::{CodePartitions, NoDevices},
    };
    use anyhow::Result;
    use stela_contracts::refuse;
    /// The lower-half global leaf [`Local`] takes into a span it is given.
    const LOCAL_GLOBAL: (u64, u64) = (0x4000, 0x7fff);
    /// [`Local`]'s own code arena.
    const LOCAL_PARTS: CodePartitions = CodePartitions {
        base: 0x8000,
        bytes_per_part: 0x1000,
        parts: 2,
    };
    /// Where [`Local`] says its root sets lie; nothing reads there.
    const LOCAL_SETS: u64 = 0x5e75_0000;
    pub(in crate::machine::engine::shared_memory) struct Local;
    impl Host for Local {
        fn read_native(&mut self, code: NativeCode, output: &mut [u8]) -> bool {
            // Initialized permanent fixture bytes owned by this local Host;
            // this model reader does not assert a physical native arena lease.
            const CODE: [u8; 5] = [0x90, 0x48, 0x89, 0xc0, 0xc3];
            let Some(offset) = code.0.checked_sub(0x8000) else {
                return false;
            };
            let Some(bytes) = offset
                .checked_add(output.len())
                .and_then(|end| CODE.get(offset..end))
            else {
                return false;
            };
            output.copy_from_slice(bytes);
            true
        }
        fn native_worker(&self) -> Option<WorkerId> {
            Some(WorkerId(17))
        }
        fn read_ram(&mut self, _: u64, _: &mut [u8]) -> bool {
            panic!("raw RAM fallback");
        }
        fn write_ram(&mut self, _: u64, _: &[u8]) -> bool {
            panic!("raw RAM fallback");
        }
        fn install(&mut self, _: &[u8]) -> Result<NativeCode, InstallError> {
            panic!("CPL0 refusal must precede native install");
        }
        fn patch(&mut self, _: NativeCode, _: &[u8]) {
            unreachable!()
        }
        fn discard_code(&mut self) {}
        unsafe fn execute(&mut self, _: NativeCode, _: &mut GuestState) -> NativeExit {
            unreachable!()
        }
        fn set_regime(&mut self, _: &Regime) {}
        fn invalidate_translations(&mut self) {}
        fn counter(&mut self) -> u64 {
            1
        }
        fn profile_ticks(&mut self) -> u64 {
            7
        }
        fn native_ticks(&self) -> u64 {
            11
        }
        fn outside(&self) -> [[u64; 2]; OUTSIDE_KINDS] {
            [[3, 5]; OUTSIDE_KINDS]
        }
        fn clock(&self) -> HostClock {
            HostClock {
                samples: 13,
                ..HostClock::default()
            }
        }
        fn share_lower_globals(&mut self, span: Arc<GlobalSpan>) {
            // As a data fault through the global leaf `LOCAL_GLOBAL` does.
            span.widen(LOCAL_GLOBAL.0, LOCAL_GLOBAL.1);
        }
        fn code_partitions(&self) -> Option<CodePartitions> {
            Some(LOCAL_PARTS)
        }
        fn native_view(&mut self, _: &Regime, _: &Regime) -> Option<NativeView> {
            Some(NativeView {
                sets: LOCAL_SETS,
                root: 0,
                class: 1,
                view_at: 0,
                view: 0,
                ac: 0,
            })
        }
        fn native_sets(&mut self) -> Option<(u64, table_switch::Cr3)> {
            Some((LOCAL_SETS, table_switch::Cr3::Register))
        }
        fn native_set(&mut self, _: &mmu::Controls) -> Option<(u64, u64)> {
            Some((19, 23))
        }
        fn isolates_predictions(&self) -> bool {
            true
        }
        fn arm_timer(&mut self, _: Option<u64>) {}
        fn wait_for_interrupt(&mut self) {
            unreachable!()
        }
    }

    /// A local host whose native code loads CR3 for its root sets, and that
    /// takes its lower-half global translations into a span.
    #[derive(Default)]
    struct Switching(Option<Arc<GlobalSpan>>);
    impl Host for Switching {
        fn share_lower_globals(&mut self, span: Arc<GlobalSpan>) {
            self.0 = Some(span);
        }
        fn native_sets(&mut self) -> Option<(u64, table_switch::Cr3)> {
            Some((0x5000, table_switch::Cr3::Register))
        }
        fn isolates_predictions(&self) -> bool {
            true
        }
        fn read_ram(&mut self, _: u64, _: &mut [u8]) -> bool {
            unreachable!()
        }
        fn write_ram(&mut self, _: u64, _: &[u8]) -> bool {
            unreachable!()
        }
        fn install(&mut self, _: &[u8]) -> Result<NativeCode, InstallError> {
            unreachable!()
        }
        fn patch(&mut self, _: NativeCode, _: &[u8]) {
            unreachable!()
        }
        fn discard_code(&mut self) {
            unreachable!()
        }
        unsafe fn execute(&mut self, _: NativeCode, _: &mut GuestState) -> NativeExit {
            unreachable!()
        }
        fn set_regime(&mut self, _: &Regime) {
            unreachable!()
        }
        fn invalidate_translations(&mut self) {
            unreachable!()
        }
        fn counter(&mut self) -> u64 {
            unreachable!()
        }
        fn arm_timer(&mut self, _: Option<u64>) {
            unreachable!()
        }
        fn wait_for_interrupt(&mut self) {
            unreachable!()
        }
    }

    /// The thunk of a TTBR0 write is built from these: a wrapper that kept
    /// them to itself had the BSP's native code change the register alone.
    #[test]
    fn native_table_switches_load_the_local_hosts_roots() {
        let (.., ram) = super::super::policy::tests::fixture();
        let mut host = ServiceHost::new(Switching::default(), OneWorker(None), ram);
        assert_eq!(
            host.native_sets(),
            Some((0x5000, table_switch::Cr3::Register))
        );
        assert!(host.isolates_predictions());
    }

    /// Other PEs leave this one out of a TLBI its span says it holds no
    /// global translation for: its shadow's fills must widen that span.
    #[test]
    fn the_local_host_takes_the_span_of_lower_globals() {
        let (.., ram) = super::super::policy::tests::fixture();
        let mut host = ServiceHost::new(Switching::default(), OneWorker(None), ram);
        let span = Arc::new(GlobalSpan::new());
        host.share_lower_globals(Arc::clone(&span));
        assert!(Arc::ptr_eq(host.local.0.as_ref().unwrap(), &span));
    }

    #[test]
    fn the_wrapper_keeps_the_local_profile_clock() {
        let (.., ram) = super::super::policy::tests::fixture();
        let mut host = ServiceHost::new(Local, OneWorker(None), ram);
        assert_eq!(host.profile_ticks(), 7);
    }

    /// The heartbeat's guest share, exit split and clock of the PE the
    /// wrapper runs are the local core's, not the trait's zeros.
    #[test]
    fn the_wrapper_keeps_the_local_time_counts() {
        let (.., ram) = super::super::policy::tests::fixture();
        let host = ServiceHost::new(Local, OneWorker(None), ram);
        assert_eq!(host.native_ticks(), 11);
        assert_eq!(host.outside(), [[3, 5]; OUTSIDE_KINDS]);
        assert_eq!(host.clock().samples, 13);
    }

    /// Other PEs' TLBIs read the span to decide whether this PE may hold a
    /// global translation they remove, and only the local host's data faults
    /// can tell it of theirs.
    #[test]
    fn the_wrapper_shares_the_lower_global_span_with_the_local_host() {
        let (.., ram) = super::super::policy::tests::fixture();
        let mut host = ServiceHost::new(Local, OneWorker(None), ram);
        let span = Arc::new(GlobalSpan::new());
        assert!(!span.overlaps(LOCAL_GLOBAL.0, LOCAL_GLOBAL.1));
        host.share_lower_globals(Arc::clone(&span));
        assert!(span.overlaps(LOCAL_GLOBAL.0, LOCAL_GLOBAL.1));
    }

    /// The engine issues no barrier of its own before a RAM read: a host that
    /// identifies FEAT_CSV3 must not read ahead of the translation's checks.
    #[test]
    fn a_ram_read_through_the_wrapper_follows_a_speculation_barrier() {
        let (.., ram) = super::super::policy::tests::fixture();
        let (start, ..) = ram.placements().next().unwrap();
        let local = crate::machine::engine::tests::machine(&[]).host;
        let mut host = ServiceHost::new(local, OneWorker(None), ram);
        assert_eq!(host.local.speculation_barriers.get(), 0);
        assert!(host.read_ram(start, &mut [0; 16]));
        assert_eq!(host.local.speculation_barriers.get(), 1);
        assert!(host.read_ram_descriptor(start).is_some());
        assert_eq!(host.local.speculation_barriers.get(), 2);
    }

    #[test]
    fn the_wrapper_keeps_the_local_code_parts() {
        let (.., ram) = super::super::policy::tests::fixture();
        let host = ServiceHost::new(Local, OneWorker(None), ram);
        assert_eq!(host.code_partitions(), Some(LOCAL_PARTS));
    }

    /// Every aligned doubleword of RAM reads as the byte copy reads it, and
    /// none is read outside RAM or across a doubleword.
    #[test]
    fn a_descriptor_reads_as_the_canonical_copy_does() {
        let (.., ram) = super::super::policy::tests::fixture();
        let extents: Vec<_> = ram.placements().collect();
        let mut host = ServiceHost::new(Local, OneWorker(None), ram);
        let mut set = 0;
        for (start, _, bytes) in extents {
            let end = start + bytes as u64;
            for physical in (start..end).step_by(8) {
                let mut copied = [0; 8];
                assert!(host.read_ram(physical, &mut copied));
                let copied = u64::from_le_bytes(copied);
                assert_eq!(host.read_ram_descriptor(physical), Some(copied));
                set += usize::from(copied != 0);
            }
            assert!(!host.read_ram(end, &mut [0; 8]));
            assert_eq!(host.read_ram_descriptor(end), None);
            assert_eq!(host.read_ram_descriptor(start + 4), None);
        }
        assert!(set >= 4, "the fixture's tables are among them");
    }

    /// What a descriptor read costs through the byte copy, as the wrapper
    /// read them before, and through the one load, in turns. Run with
    /// `--release --lib descriptor_read_benchmark -- --ignored --nocapture`.
    #[test]
    #[ignore = "manual: opt-in"]
    #[cfg(feature = "std")]
    fn descriptor_read_benchmark() {
        use core::hint::black_box;
        const READS: u64 = 20_000_000;
        let (.., ram) = super::super::policy::tests::fixture();
        let (start, ..) = ram.placements().next().unwrap();
        let mut host = ServiceHost::new(Local, OneWorker(None), ram);
        let mut time = |read: &mut dyn FnMut(&mut ServiceHost<Local, OneWorker>, u64) -> u64| {
            let started = std::time::Instant::now();
            for turn in 0..READS {
                black_box(read(&mut host, black_box(start + turn % 512 * 8)));
            }
            started.elapsed().as_nanos() as f64 / READS as f64
        };
        for _ in 0..7 {
            let copy = time(&mut |host, physical| {
                let mut bytes = [0; 8];
                assert!(host.read_ram(physical, &mut bytes));
                u64::from_le_bytes(bytes)
            });
            let load = time(&mut |host, physical| host.read_ram_descriptor(physical).unwrap());
            println!("a descriptor read: copy {copy:.2} ns, one load {load:.2} ns");
        }
    }

    /// Native code runs on the local host alone, so what it needs of that
    /// host's root sets is the local answer. The current view and set are
    /// the local regime's, which a source service's is not; where the sets
    /// lie and what a switch must isolate stay true inside one.
    #[test]
    fn the_wrapper_gives_native_code_the_local_root_sets() {
        let (mut machine, _) = memory_service_machine(false);
        let regime = Regime {
            controls: machine.cpu.translating_controls(machine.cpu.regime()),
            requester: machine.cpu.requester(),
            watch: machine.watch,
            tag_checks: machine.tag_checks,
        };
        let sets = Some((LOCAL_SETS, table_switch::Cr3::Register));
        let view = machine.host.native_view(&regime, &regime).unwrap();
        assert_eq!((view.sets, view.class), (LOCAL_SETS, 1));
        assert_eq!(machine.host.native_sets(), sets);
        assert_eq!(machine.host.native_set(&regime.controls), Some((19, 23)));
        assert!(machine.host.isolates_predictions());
        let held = machine.hold_native_services().unwrap();
        assert!(machine.host.native_view(&regime, &regime).is_none());
        assert_eq!(machine.host.native_sets(), sets);
        assert_eq!(machine.host.native_set(&regime.controls), None);
        assert!(machine.host.isolates_predictions());
        machine.release_native_services(held);
        assert!(machine.host.native_view(&regime, &regime).is_some());
        assert_eq!(machine.host.native_set(&regime.controls), Some((19, 23)));
    }

    /// The boot PE's machine is wrapped, every other PE's is not, and they
    /// run each other's thunks out of one arena. A native TTBR0 switch on
    /// the wrapped one loads the CR3 the engine path's switch does, and a
    /// GENTER after it in the same native run moves to the guarded view of
    /// the set it switched to, then ends the run, as its record's lookup
    /// contexts are the old address space's.
    #[cfg(all(target_arch = "x86_64", any(target_os = "macos", target_os = "linux")))]
    #[test]
    fn a_native_switch_and_transition_under_the_wrapper_match_the_engine_path() {
        use crate::machine::cpu::Cpu;
        use crate::machine::engine::tests::{FakeHost, FakeSets};
        use crate::machine::engine::transitions::tests::{
            ENTER, GENTER_WORD, call_native, enter_native, gxf2,
        };
        use crate::machine::engine::{
            SystemRegister, TABLE_BASE_KEPT, TRANSITIONS, cell_place, table_switch_places,
        };
        use stela_compiler::{
            GuestAddress,
            block::ExitKind,
            x86_64::transition::{self, GUARDED_ENTER},
        };
        const MSR_TTBR0: u32 = 0xd518_2003; // msr ttbr0_el1, x3
        const GEXIT: u32 = 0x0020_1400;
        // The upper half's code, which a switch thunk serves.
        const PC: u64 = 0xffff_fe00_0001_0000;
        const FIRST: u64 = 1 << 48 | 0x8000;
        const OTHER: u64 = 2 << 48 | 0xc000;
        const GUARDED: usize = 3;

        /// FIRST and OTHER kept by engine-path switches, the last to OTHER,
        /// whose set the GENTER's record is made in.
        fn kept<H: Host>(machine: &mut Machine<H, NoDevices>) {
            machine.derived_changed();
            machine.sync_regime();
            let switch = |machine: &mut Machine<H, NoDevices>, value| {
                machine.cpu.pc = PC;
                machine.cpu.state.x[3] = value;
                machine.system_instruction(MSR_TTBR0).unwrap();
            };
            for value in [FIRST, OTHER, FIRST, OTHER] {
                switch(machine, value);
            }
            for _ in 0..2 {
                machine.cpu.pc = PC + 4;
                machine.system_instruction(GENTER_WORD).unwrap();
                machine.finish_transition(1);
                machine.system_instruction(GEXIT).unwrap();
                machine.finish_transition(1);
            }
            machine.mirrors.lines_until = u64::MAX;
            machine.cpu.state.x[3] = FIRST;
            machine.cpu.pc = PC;
            let contexts = machine.switch_contexts();
            machine.chain.set_contexts(contexts);
        }

        /// The switch to FIRST and the GENTER in one native run, through
        /// thunks built as the engine builds them; CR3 after each.
        fn natively<H: Host>(
            machine: &mut Machine<H, NoDevices>,
            cr3: impl Fn(&Machine<H, NoDevices>) -> u64,
        ) -> [u64; 2] {
            let sets = machine.host.native_sets();
            machine.mirrors.table_switch.sets = sets.map_or(0, |(at, _)| at);
            let recipe = sets.map(|(_, cr3)| cr3);
            let places = table_switch_places(recipe, machine.host.isolates_predictions());
            let written = machine.register_fixed_bits(SystemRegister::TTBR0_EL1);
            let cell = cell_place(TABLE_BASE_KEPT);
            let switch = table_switch::switch_thunk(GuestAddress(PC), 3, cell, written, &places);
            enter_native(machine);
            let exit = call_native(machine, &switch.code);
            assert_eq!(exit, (PC + 4, ExitKind::Fallthrough as u64));
            let root = |cr3: u64| cr3 & !table_switch::KEEP_ENTRIES;
            let switched = root(cr3(machine));
            assert_eq!(switched, FakeSets::cr3_of(1, 1), "FIRST's root is loaded");
            let table = &machine.mirrors.transitions;
            let record = &table.records[2][GUARDED_ENTER];
            assert_eq!(record.generation, table.generation, "the record holds");
            assert_ne!(record.sets, 0, "and moves the host's view");
            assert_ne!(
                record.contexts_generation, table.contexts_generation,
                "but its code runs once the engine found its contexts"
            );
            let syndrome = Cpu::guarded_enter_syndrome(3) as u32;
            let places = transition::Places {
                cr3: recipe.expect("the host keeps sets"),
                ..TRANSITIONS
            };
            let enter = transition::guarded_enter_thunk(GuestAddress(PC + 4), syndrome, &places, 0);
            let exit = call_native(machine, &enter.code);
            assert_eq!(exit, (ENTER, ExitKind::Return as u64));
            [switched, root(cr3(machine))]
        }

        let sets = || {
            let mut machine = gxf2();
            machine.host.sets = Some(FakeSets::new());
            machine
        };
        // Set 0 is TTBR0's reset value's, set 1 FIRST's.
        let expected = [FakeSets::cr3_of(1, 1), FakeSets::cr3_of(1, GUARDED)];
        // The engine's own path.
        let mut engine = sets();
        kept(&mut engine);
        let loaded =
            |machine: &Machine<FakeHost, NoDevices>| machine.host.sets.as_ref().unwrap().cr3;
        engine.system_instruction(MSR_TTBR0).unwrap();
        let switched = loaded(&engine);
        engine.cpu.pc = PC + 4;
        engine.system_instruction(GENTER_WORD).unwrap();
        assert_eq!([switched, loaded(&engine)], expected);
        // The other PEs' host, then the boot PE's.
        let mut bare = sets();
        kept(&mut bare);
        assert_eq!(natively(&mut bare, loaded), expected);
        let Machine {
            cpu, host, profile, ..
        } = sets();
        let (.., ram) = super::super::policy::tests::fixture();
        let target = ram.target();
        let host = ServiceHost::new(host, OneWorker(None), ram);
        let mut wrapped = Machine::new(cpu, host, NoDevices, profile, target);
        kept(&mut wrapped);
        let loaded = |machine: &Machine<ServiceHost<FakeHost, OneWorker>, NoDevices>| {
            machine.host.local.sets.as_ref().unwrap().cr3
        };
        assert_eq!(natively(&mut wrapped, loaded), expected);
    }
    pub(in crate::machine::engine::shared_memory) struct OneWorker(
        pub(in crate::machine::engine::shared_memory) Option<WorkerOwner>,
    );
    impl OneWorker {
        fn owner(&mut self) -> &mut WorkerOwner {
            self.0.as_mut().unwrap()
        }
    }
    impl ServiceTransport for OneWorker {
        fn apply(
            &mut self,
            local: &mut dyn Host,
            command: HostEffectCommand,
        ) -> Result<HostEffectReceipt, WithPayload<HostEffectCommand>> {
            self.owner().apply_host_effect(command, local)
        }
        fn fail_stopped(&mut self, reason: &'static str) -> ! {
            panic!("{reason}");
        }
    }
    // SAFETY: this one-worker test transport consumes/recover every
    // sealed frame and uses the real publication stop/effect/release protocol.
    // It does not forge CPL0 admission or claim native code execution.
    unsafe impl NativeTransport for OneWorker {
        fn initialize(
            &mut self,
            local: &mut dyn Host,
            inventory: &mut WorkerPublications,
            mut owners: Vec<WorkerOwner>,
        ) {
            assert_eq!(owners.len(), 1);
            let mut owner = owners.pop().unwrap();
            inventory
                .accept_initial(owner.publish_initial(local).unwrap())
                .unwrap();
            self.0 = Some(owner);
        }
        fn execute<'a>(
            &mut self,
            local: &mut dyn Host,
            inventory: &mut WorkerPublications,
            frames: Vec<NativeRun<'a>>,
        ) -> Vec<NativeRunObservation> {
            frames
                .into_iter()
                .map(|frame| {
                    let loan = super::super::dispatch_native_run(inventory, frame)
                        .unwrap_or_else(|_| panic!("frame dispatch"));
                    let returned = self
                        .owner()
                        .execute(loan, local)
                        .unwrap_or_else(|_| panic!("frame return"));
                    super::super::recover_native_run(inventory, returned)
                        .unwrap_or_else(|_| panic!("actual recovery"))
                })
                .collect()
        }
        fn hold_all(
            &mut self,
            local: &mut dyn Host,
            inventory: &mut WorkerPublications,
        ) -> publication::StoppedWorkers {
            let request = inventory.request_stop(&[0]).unwrap();
            let command = inventory
                .native_stop_commands(&request)
                .unwrap()
                .pop()
                .unwrap();
            inventory
                .accept_invalidation(self.owner().invalidate(command, local).unwrap())
                .unwrap();
            inventory.hold_stop(request).unwrap()
        }
        fn release(
            &mut self,
            _: &mut dyn Host,
            inventory: &mut WorkerPublications,
            held: publication::StoppedWorkers,
        ) {
            let release = inventory.release(held).unwrap().pop().unwrap();
            inventory
                .accept_release(self.owner().release(release).unwrap())
                .unwrap();
        }
    }
    struct Copyout {
        calls: usize,
        fail: bool,
    }
    impl Devices for Copyout {
        fn read(
            &mut self,
            _: usize,
            _: u64,
            _: u8,
            _: u64,
        ) -> Result<u64, crate::machine::DeviceError> {
            Err(crate::machine::DeviceError::NoDevice)
        }
        fn write(
            &mut self,
            _: usize,
            _: u64,
            _: u8,
            _: u64,
            _: u64,
        ) -> Result<(), crate::machine::DeviceError> {
            Err(crate::machine::DeviceError::NoDevice)
        }
        fn lines(&mut self, _: usize, _: u64) -> crate::machine::engine::Lines {
            crate::machine::engine::Lines::default()
        }
        fn transfer(
            &mut self,
            _: usize,
            memory: &mut dyn crate::machine::engine::Memory,
            _: u64,
        ) -> Result<(), crate::machine::DeviceError> {
            self.calls += 1;
            assert!(memory.write(0x14080, &0x12345678u64.to_le_bytes()));
            if self.fail {
                Err(crate::machine::DeviceError::TransferRefused(refuse!(
                    "retained modeled prefix"
                )))
            } else {
                Ok(())
            }
        }
    }
    fn memory_service_machine(
        fail: bool,
    ) -> (
        Machine<ServiceHost<Local, OneWorker>, Copyout>,
        Arc<RegisteredSystemRam>,
    ) {
        memory_service_machine_slots(fail, 1)
    }

    fn memory_service_machine_slots(
        fail: bool,
        count: usize,
    ) -> (
        Machine<ServiceHost<Local, OneWorker>, Copyout>,
        Arc<RegisteredSystemRam>,
    ) {
        let (cpu, mut profile, missing, ram) = super::super::policy::tests::fixture();
        if count > 1 {
            // Synthetic modeled slots, not a claim about a physical Apple SKU.
            profile.processors = (0..count)
                .map(|pe| stela_contracts::identity::Identity {
                    midr: 0x611f0220,
                    mpidr: 0x80000000 | pe as u64,
                    clock: None,
                    caches: None,
                })
                .collect();
        }
        let host = ServiceHost::new(Local, OneWorker(None), Arc::clone(&ram));
        assert!(Local.native_cpu_lease().is_none());
        assert!(host.native_cpu_lease().is_none());
        let mut machine =
            Machine::new(cpu, host, Copyout { calls: 0, fail }, profile, ram.target());
        machine.profile_missing = missing;
        machine
            .install_shared_memory_for_active_processors(
                Arc::clone(&ram),
                &crate::system::events::EventDomain::new(),
            )
            .unwrap();
        let owners = machine
            .bind_active_native_workers(&[WorkerBinding {
                pe: 0,
                worker: WorkerId(17),
            }])
            .unwrap();
        machine.initialize_native_transport(owners);
        (machine, ram)
    }

    #[test]
    fn local_code_readback_forwards_only_outside_held_source_services() {
        let (mut machine, _) = memory_service_machine(false);
        let mut bytes = [0; 3];
        assert!(machine.host.read_native(NativeCode(0x8001), &mut bytes));
        assert_eq!(bytes, [0x48, 0x89, 0xc0]);
        assert!(!machine.host.read_native(NativeCode(0x8004), &mut bytes));
        assert_eq!(
            bytes,
            [0x48, 0x89, 0xc0],
            "owner rejects incomplete extents"
        );
        let held = machine.hold_native_services().unwrap();
        assert!(machine.host.source_service());
        // An open stopped-worker session supplies no local or remote
        // executable read permission, even before selecting its source worker.
        bytes.fill(0xa5);
        assert!(!machine.host.read_native(NativeCode(0x8001), &mut bytes));
        assert_eq!(bytes, [0xa5; 3]);
        assert!(machine.host.select_native_service(WorkerId(17)));
        assert!(!machine.host.read_native(NativeCode(0x8001), &mut bytes));
        assert_eq!(bytes, [0xa5; 3]);
        machine.release_native_services(held);
        assert!(!machine.host.source_service());
        assert!(machine.host.read_native(NativeCode(0x8001), &mut bytes));
        assert_eq!(bytes, [0x48, 0x89, 0xc0]);
    }

    #[test]
    fn native_services_reuse_empty_storage_after_close_and_release() {
        let (mut machine, _) = memory_service_machine(false);
        let mut allocation = None;
        let mut previous_generation = 0;
        for _ in 0..8 {
            let held = machine.hold_native_services().unwrap();
            let current = (
                machine.host.services.as_ptr(),
                machine.host.services.capacity(),
            );
            assert_eq!(machine.host.services.len(), 1);
            if let Some(previous) = allocation {
                assert_eq!(current, previous);
            }
            allocation = Some(current);
            let command = machine.host.services[0]
                .command(HostEffect::MemoryBarrier)
                .unwrap();
            assert!(command.generation() > previous_generation);
            previous_generation = command.generation();
            let receipt = machine
                .host
                .transport
                .apply(&mut machine.host.local, command)
                .unwrap();
            machine.host.services[0].accept(receipt).unwrap();
            assert!(machine.host.select_native_service(WorkerId(17)));
            machine.host.memory_barrier(); // owner command and receipt
            machine.release_native_services(held);
            assert!(machine.host.services.is_empty());
            assert!(machine.host.selected.is_none());
            assert_eq!(
                (
                    machine.host.services.as_ptr(),
                    machine.host.services.capacity()
                ),
                current
            );
            assert!(
                machine
                    .native_publication
                    .as_ref()
                    .unwrap()
                    .require_stopped(1, &[0])
                    .is_err()
            );
        }
    }

    #[test]
    fn canonical_ram_close_capacity_is_reused_by_the_next_scheduler_open() {
        let (mut machine, _) = memory_service_machine(false);
        // SAFETY: closed model with the canonical owner, no external
        // writer/native entry. Explicit finish consumes every receipt.
        unsafe { machine.prepare_native_ram_service() }
            .unwrap()
            .finish();
        assert!(machine.host.services.is_empty());
        let allocation = (
            machine.host.services.as_ptr(),
            machine.host.services.capacity(),
        );
        assert!(allocation.1 > 0);
        let held = machine.hold_native_services().unwrap();
        assert_eq!(
            (
                machine.host.services.as_ptr(),
                machine.host.services.capacity()
            ),
            allocation
        );
        machine.release_native_services(held);
    }

    #[test]
    fn public_begin_end_keep_sessions_and_clear_selection() {
        let (mut machine, _) = memory_service_machine(false);
        let held = machine.hold_native_services().unwrap();
        assert!(machine.host.select_native_service(WorkerId(17)));
        assert!(machine.host.begin_services(Vec::new()).is_err());
        let sessions = machine.host.end_services();
        assert_eq!(sessions.len(), 1);
        assert!(machine.host.selected.is_none());
        assert!(machine.host.services.is_empty());
        let allocation = (sessions.as_ptr(), sessions.capacity());
        machine.host.begin_services(sessions).unwrap();
        assert_eq!(
            (
                machine.host.services.as_ptr(),
                machine.host.services.capacity()
            ),
            allocation
        );
        machine.release_native_services(held);
    }

    #[test]
    #[should_panic(expected = "native service buffer still has active sessions")]
    fn service_buffer_cannot_be_taken_with_live_sessions() {
        let (mut machine, _) = memory_service_machine(false);
        let _held = machine.hold_native_services().unwrap();
        let _ = machine.host.take_empty_service_buffer();
    }

    #[test]
    #[should_panic(expected = "native service buffer is not empty after close")]
    fn service_buffer_cannot_keep_unclosed_sessions() {
        let (mut machine, _) = memory_service_machine(false);
        let _held = machine.hold_native_services().unwrap();
        let sessions = machine.host.end_services();
        machine.host.retain_empty_service_buffer(sessions);
    }

    #[test]
    #[should_panic(expected = "native service buffer still has active sessions")]
    fn empty_service_buffer_with_stale_selection_is_refused() {
        let (mut machine, _) = memory_service_machine(false);
        machine.host.selected = Some(0);
        let _ = machine.host.take_empty_service_buffer();
    }

    #[cfg(feature = "std")]
    #[test]
    fn pending_effect_close_fails_stopped_without_recycling_capacity() {
        let (mut machine, _) = memory_service_machine(false);
        let held = machine.hold_native_services().unwrap();
        let _pending = machine.host.services[0]
            .command(HostEffect::MemoryBarrier)
            .unwrap();
        let stopped = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            machine.release_native_services(held);
        }));
        assert!(stopped.is_err());
        // Publication keeps the open session; no release occurred and
        // no emptied allocation was installed after the refused close.
        assert_eq!(machine.host.services.capacity(), 0);
        let inventory = machine.native_publication.as_mut().unwrap();
        assert!(inventory.require_stopped(1, &[0]).is_ok());
        assert!(inventory.request_stop(&[0]).is_err());
    }

    struct RosterLocal(WorkerId);
    impl Host for RosterLocal {
        fn native_worker(&self) -> Option<WorkerId> {
            Some(self.0)
        }
        fn read_ram(&mut self, _: u64, _: &mut [u8]) -> bool {
            panic!("roster model has no RAM lane")
        }
        fn write_ram(&mut self, _: u64, _: &[u8]) -> bool {
            panic!("roster model has no RAM lane")
        }
        fn install(&mut self, _: &[u8]) -> Result<NativeCode, InstallError> {
            unreachable!()
        }
        fn patch(&mut self, _: NativeCode, _: &[u8]) {
            unreachable!()
        }
        fn discard_code(&mut self) {
            unreachable!()
        }
        unsafe fn execute(&mut self, _: NativeCode, _: &mut GuestState) -> NativeExit {
            unreachable!()
        }
        fn set_regime(&mut self, _: &Regime) {
            unreachable!()
        }
        fn invalidate_translations(&mut self) {}
        fn counter(&mut self) -> u64 {
            0
        }
        fn arm_timer(&mut self, _: Option<u64>) {
            unreachable!()
        }
        fn wait_for_interrupt(&mut self) {
            unreachable!()
        }
    }
    struct RosterTransport(Vec<(WorkerOwner, RosterLocal)>);
    impl ServiceTransport for RosterTransport {
        fn apply(
            &mut self,
            _: &mut dyn Host,
            command: HostEffectCommand,
        ) -> Result<HostEffectReceipt, WithPayload<HostEffectCommand>> {
            let (owner, host) = self
                .0
                .iter_mut()
                .find(|(owner, _)| owner.binding() == command.binding())
                .expect("actual assigned owner");
            owner.apply_host_effect(command, host)
        }
        fn fail_stopped(&mut self, reason: &'static str) -> ! {
            panic!("{reason}")
        }
    }

    #[test]
    fn empty_storage_reopens_fresh_sparse_permuted_rosters_with_nonzero_bsp() {
        let (_, _, _, ram) = super::super::policy::tests::fixture();
        let mut host = ServiceHost::new(Local, RosterTransport(Vec::new()), ram);
        let mut allocation = None;
        let mut metadata_allocation = None;
        // Change both source membership and owner order between fully
        // closed inventories. The BSP's worker 17 belongs to nonzero PE 7.
        for members in [[7, 2, 11], [11, 7, 2], [9, 3, 7]] {
            let bindings: Vec<_> = members
                .into_iter()
                .map(|pe| WorkerBinding {
                    pe,
                    worker: WorkerId(if pe == 7 { 17 } else { pe + 100 }),
                })
                .collect();
            let (mut inventory, owners) = WorkerPublications::new(&bindings).unwrap();
            host.transport.0 = owners
                .into_iter()
                .map(|owner| {
                    let local = RosterLocal(owner.binding().worker);
                    (owner, local)
                })
                .collect();
            for (owner, local) in &mut host.transport.0 {
                inventory
                    .accept_initial(owner.publish_initial(local).unwrap())
                    .unwrap();
            }
            let request = inventory.request_stop(&members).unwrap();
            for command in inventory.native_stop_commands(&request).unwrap() {
                let (owner, local) = host
                    .transport
                    .0
                    .iter_mut()
                    .find(|(owner, _)| owner.binding() == command.binding())
                    .unwrap();
                inventory
                    .accept_invalidation(owner.invalidate(command, local).unwrap())
                    .unwrap();
            }
            let held = inventory.hold_stop(request).unwrap();
            inventory.require_all_held(&held).unwrap();
            let mut scratch = core::mem::take(&mut host.round_scratch);
            assert_empty_scratch(&scratch);
            scratch.bindings.extend(inventory.bindings());
            assert_eq!(scratch.bindings, bindings);
            // These plain lists model only exact roster metadata. The
            // owner commands and receipts below remain linear and unchanged.
            scratch
                .expected
                .extend(scratch.bindings.iter().map(|binding| binding.pe));
            let mut services = host.take_empty_service_buffer();
            services.reserve(bindings.len());
            for binding in inventory.bindings().collect::<Vec<_>>() {
                services.push(inventory.open_services(&held, binding.pe).unwrap());
            }
            host.begin_services(services).unwrap();
            assert_eq!(
                host.services
                    .iter()
                    .map(WorkerServices::binding)
                    .collect::<Vec<_>>(),
                bindings
            );
            let current = (host.services.as_ptr(), host.services.capacity());
            if let Some(previous) = allocation {
                assert_eq!(current, previous);
            }
            allocation = Some(current);
            for binding in &bindings {
                assert!(host.select_native_service(binding.worker));
                host.memory_barrier();
                scratch.seen.push(binding.pe);
            }
            assert_eq!(scratch.seen, scratch.expected);
            let current_metadata = scratch_storage(&scratch);
            if let Some(previous) = metadata_allocation {
                assert_eq!(current_metadata, previous);
            }
            metadata_allocation = Some(current_metadata);
            scratch.clear();
            host.round_scratch = scratch;
            assert_empty_scratch(&host.round_scratch);
            let mut services = host.end_services();
            for session in services.drain(..) {
                inventory.close_services(session).unwrap();
            }
            host.retain_empty_service_buffer(services);
            assert!(host.services.is_empty());
            for release in inventory.release(held).unwrap() {
                let (owner, _) = host
                    .transport
                    .0
                    .iter_mut()
                    .find(|(owner, _)| owner.binding() == release.binding())
                    .unwrap();
                inventory
                    .accept_release(owner.release(release).unwrap())
                    .unwrap();
            }
        }
    }
    #[test]
    fn active_bootstrap_keeps_off_slots_unbound_and_refuses_start_or_reset() {
        let (mut machine, ram) = memory_service_machine_slots(false, 10);
        assert_eq!(machine.peers.len(), 10);
        assert!(
            machine.peers[1..]
                .iter()
                .all(|peer| matches!(peer, crate::machine::engine::processors::Peer::Off))
        );
        assert_eq!(
            machine
                .native_publication
                .as_ref()
                .unwrap()
                .bindings()
                .count(),
            1
        );
        let before = (
            machine.cpu.state.clone(),
            machine.cpu.pc,
            machine.cpu.retired,
        );
        // SAFETY: this single-threaded test machine owns its registered RAM, with no DMA, device
        // worker or other writer admitted.
        let (devices, mut service) = unsafe { machine.prepare_native_ram_service_parts() }.unwrap();
        assert_eq!(devices.calls, 1); // disjoint receiver, not a clone
        assert!(service.memory().belongs_to(&ram));
        service.validate_current().unwrap();
        service.fence_cpu_memory();
        service.validate_current().unwrap();
        service.finish();
        assert!(
            machine
                .start(crate::machine::engine::Start {
                    cpu: 1,
                    address: 0x1000
                })
                .is_err()
        );
        assert!(machine.warm_reset().is_err());
        let waiting = crate::machine::engine::Wait {
            kind: stela_compiler::aarch64::system::synchronization::WaitKind::Interrupt,
            timeout: None,
            down: true,
        };
        machine.waiting = Some(waiting);
        assert!(machine.wake().is_err());
        assert_eq!(machine.waiting, Some(waiting));
        machine.waiting = None;
        assert!(matches!(
            machine.peers[1],
            crate::machine::engine::processors::Peer::Off
        ));
        assert_eq!(
            (
                machine.cpu.state.clone(),
                machine.cpu.pc,
                machine.cpu.retired
            ),
            before
        );
        assert!(matches!(
            machine.run(1),
            crate::machine::Stop::Unsupported(_)
        ));
    }

    #[test]
    fn held_ram_service_uses_copyout_owner_and_explicit_settlement() {
        let (mut machine, ram) = memory_service_machine(false);
        let before = (
            machine.cpu.state.clone(),
            machine.cpu.pc,
            machine.cpu.retired,
        );
        // SAFETY: one real model owner, no native entry or external writer. The
        // same guard/protocol is exercised; this is not CPL0/native SMP proof.
        let service = unsafe { machine.prepare_native_ram_service() }.unwrap();
        service.validate_current().unwrap();
        assert!(service.memory().belongs_to(&ram));
        assert!(matches!(
            ram.domain().try_execution_loan().unwrap(),
            crate::memory::domain::ExecutionLoanAttempt::ServiceBusy
        ));
        let mut bytes = [0; 8];
        // SAFETY: the buffers are private locals, disjoint from the registered RAM, which stays
        // registered.
        unsafe { ram.read_physical(0x14080, &mut bytes) }.unwrap();
        assert_eq!(bytes, 0x12345678u64.to_le_bytes());
        service.finish(); // model has no pending controller effect or ACK
        assert_eq!(machine.devices.calls, 1);
        assert_eq!(
            (
                machine.cpu.state.clone(),
                machine.cpu.pc,
                machine.cpu.retired
            ),
            before
        );
        assert!(machine.host.services.is_empty());
        assert!(
            machine
                .native_publication
                .as_ref()
                .unwrap()
                .require_stopped(1, &[0])
                .is_err()
        );
        drop(ram.domain().execution_loan().unwrap());
    }
    #[test]
    fn abandoned_ram_service_fails_owner_and_never_releases_workers() {
        let (mut machine, ram) = memory_service_machine(false);
        // SAFETY: this single-threaded test machine owns its registered RAM, with no DMA, device
        // worker or other writer admitted.
        let service = unsafe { machine.prepare_native_ram_service() }.unwrap();
        drop(service);
        assert_eq!(
            ram.domain().check_execution(),
            Err(stela_compiler::context::memory::MemoryStatus::Domain)
        );
        assert!(
            machine
                .native_publication
                .as_ref()
                .unwrap()
                .require_stopped(1, &[0])
                .is_ok()
        );
        assert_eq!(machine.host.services.len(), 1);
        let mut bytes = [0xa5; 8];
        // SAFETY: the buffers are private locals, disjoint from the registered RAM, which stays
        // registered.
        assert!(unsafe { ram.read_physical(0x14080, &mut bytes) }.is_err());
        assert_eq!(bytes, [0xa5; 8]);
    }
    #[test]
    fn refused_copyout_keeps_committed_prefix_and_stopped_owners() {
        let (mut machine, ram) = memory_service_machine(true);
        let before = (
            machine.cpu.state.clone(),
            machine.cpu.pc,
            machine.cpu.retired,
        );
        // SAFETY: this single-threaded test machine owns its registered RAM, with no DMA, device
        // worker or other writer admitted.
        assert!(unsafe { machine.prepare_native_ram_service() }.is_err());
        assert_eq!(machine.devices.calls, 1);
        assert_eq!(
            (
                machine.cpu.state.clone(),
                machine.cpu.pc,
                machine.cpu.retired
            ),
            before
        );
        assert!(
            machine
                .native_publication
                .as_ref()
                .unwrap()
                .require_stopped(1, &[0])
                .is_ok()
        );
        assert_eq!(machine.host.services.len(), 1);
        let mut bytes = [0; 8];
        // SAFETY: the buffers are private locals, disjoint from the registered RAM, which stays
        // registered.
        unsafe { ram.read_physical(0x14080, &mut bytes) }.unwrap();
        assert_eq!(bytes, 0x12345678u64.to_le_bytes());
    }

    fn branch_source_machine() -> Machine<ServiceHost<Local, OneWorker>, NoDevices> {
        let (mut cpu, profile, missing, ram) = super::super::policy::tests::fixture();
        cpu.pc = 0x4000;
        const SOURCE_PA: u64 = 0x14000;
        const B_SELF: u32 = 0x14000000;
        // SAFETY: the buffers are private locals, disjoint from the registered RAM, which stays
        // registered.
        unsafe { ram.publish_physical(SOURCE_PA, &B_SELF.to_le_bytes()) }.unwrap();
        let host = ServiceHost::new(Local, OneWorker(None), Arc::clone(&ram));
        let mut machine = Machine::new(cpu, host, NoDevices, profile, ram.target());
        machine.profile_missing = missing;
        let events = crate::system::events::EventDomain::new();
        machine
            .install_shared_memory_for_processors(ram, &events)
            .unwrap();
        let binding = WorkerBinding {
            pe: 0,
            worker: WorkerId(17),
        };
        let owners = machine.bind_native_workers(&[binding]).unwrap();
        machine.initialize_native_transport(owners);
        machine
    }

    fn scratch_storage(scratch: &RoundScratch) -> [(usize, usize); 3] {
        [
            (
                scratch.bindings.as_ptr() as usize,
                scratch.bindings.capacity(),
            ),
            (
                scratch.expected.as_ptr() as usize,
                scratch.expected.capacity(),
            ),
            (scratch.seen.as_ptr() as usize, scratch.seen.capacity()),
        ]
    }

    fn assert_empty_scratch(scratch: &RoundScratch) {
        assert!(scratch.bindings.is_empty());
        assert!(scratch.expected.is_empty());
        assert!(scratch.seen.is_empty());
    }

    #[test]
    fn native_round_scratch_survives_breakpoint_and_ordinary_early_refusals() {
        let mut machine = branch_source_machine();
        let pc = machine.cpu.pc;
        machine.set_breakpoints(&[pc]);
        // SAFETY: the closed one-worker model excludes external writers.
        assert_eq!(unsafe { machine.native_round() }, Err(Stop::Breakpoint(pc)));
        let roster_len = machine
            .native_publication
            .as_ref()
            .unwrap()
            .bindings()
            .count();
        machine.host.round_scratch.expected.reserve(roster_len);
        machine.host.round_scratch.seen.reserve(roster_len);
        let allocation = scratch_storage(&machine.host.round_scratch);
        assert!(
            allocation
                .iter()
                .all(|(_, capacity)| *capacity >= roster_len)
        );
        for _ in 0..8 {
            // Every call opens/closes generation-bound sessions, then
            // releases the owner before the next breakpoint entry.
            // SAFETY: this single-threaded test machine owns its registered RAM, with no DMA,
            // device worker or other writer admitted.
            assert_eq!(unsafe { machine.native_round() }, Err(Stop::Breakpoint(pc)));
            assert_empty_scratch(&machine.host.round_scratch);
            assert_eq!(scratch_storage(&machine.host.round_scratch), allocation);
            assert!(machine.host.services.is_empty());
        }
        // A prior roster is never a substitute for the current binding.
        let inventory = machine.native_publication.take().unwrap();
        assert!(matches!(
            // SAFETY: this single-threaded test machine owns its registered RAM, with no DMA,
            // device worker or other writer admitted.
            unsafe { machine.native_round() },
            Err(Stop::Unsupported(_))
        ));
        assert_empty_scratch(&machine.host.round_scratch);
        assert_eq!(scratch_storage(&machine.host.round_scratch), allocation);
        machine.native_publication = Some(inventory);
        // Refuse before obtaining a stop when canonical ownership is
        // absent; keep capacity even though this round did collect bindings.
        let memory = machine.cpu.canonical_memory.take().unwrap();
        assert!(matches!(
            // SAFETY: this single-threaded test machine owns its registered RAM, with no DMA,
            // device worker or other writer admitted.
            unsafe { machine.native_round() },
            Err(Stop::Unsupported(_))
        ));
        assert_empty_scratch(&machine.host.round_scratch);
        assert_eq!(scratch_storage(&machine.host.round_scratch), allocation);
        machine.cpu.canonical_memory = Some(memory);
        machine.set_breakpoints(&[]);
        let before = (
            machine.cpu.state.clone(),
            machine.cpu.pc,
            machine.cpu.retired,
        );
        // The native admission refusal keeps the held owner/session.
        // It still restores empty metadata instead of caching that permission.
        assert!(matches!(
            // SAFETY: this single-threaded test machine owns its registered RAM, with no DMA,
            // device worker or other writer admitted.
            unsafe { machine.native_round() },
            Err(Stop::Unsupported(_))
        ));
        assert_empty_scratch(&machine.host.round_scratch);
        assert_eq!(scratch_storage(&machine.host.round_scratch), allocation);
        assert_eq!(
            (
                machine.cpu.state.clone(),
                machine.cpu.pc,
                machine.cpu.retired
            ),
            before
        );
        assert_eq!(machine.host.services.len(), 1);
        assert!(
            machine
                .native_publication
                .as_ref()
                .unwrap()
                .require_stopped(1, &[0])
                .is_ok()
        );
    }

    #[test]
    fn native_breakpoint_releases_stopped_services_and_trace_captures_frame() {
        let mut machine = branch_source_machine();
        let pc = machine.cpu.pc;
        machine.cpu.state.x[..4].copy_from_slice(&[0x10, 0x20, 0x30, 0x40]);
        let before = (machine.cpu.state.clone(), pc, machine.cpu.retired);
        machine.set_breakpoints(&[pc]);
        machine.set_traces(&[pc]);
        // SAFETY: closed one-worker model with no external writers/native entry.
        assert_eq!(unsafe { machine.native_round() }, Err(Stop::Breakpoint(pc)));
        assert!(machine.take_trace_hits().is_empty());
        assert!(machine.host.services.is_empty());
        machine.set_breakpoints(&[]);
        // Reenter the released owner. The host's CPL0 refusal follows
        // the trace, and cannot stand in for successful native execution.
        assert!(matches!(
            // SAFETY: this single-threaded test machine owns its registered RAM, with no DMA,
            // device worker or other writer admitted.
            unsafe { machine.native_round() },
            Err(Stop::Unsupported(_))
        ));
        let hits = machine.take_trace_hits();
        assert_eq!(hits.len(), 1);
        assert_eq!((hits[0].pc, hits[0].pe), (pc, 0));
        assert_eq!(hits[0].arguments, [0x10, 0x20, 0x30, 0x40]);
        assert_eq!(
            (
                machine.cpu.state.clone(),
                machine.cpu.pc,
                machine.cpu.retired
            ),
            before
        );
    }

    #[test]
    fn unprivileged_round_recovers_refusal_without_source_execution_or_raw_ram_fallback() {
        let mut machine = branch_source_machine();
        let before = (
            machine.cpu.state.clone(),
            machine.cpu.pc,
            machine.cpu.retired,
        );
        // SAFETY: closed one-worker model fixture, canonical byte owner,
        // no concurrent writer. The real CPL0 permission must refuse on this host.
        let stop = unsafe { machine.native_round() }.unwrap_err();
        assert!(matches!(stop, crate::machine::Stop::Unsupported(_)));
        assert_eq!(
            (
                machine.cpu.state.clone(),
                machine.cpu.pc,
                machine.cpu.retired
            ),
            before
        );
        assert_eq!(machine.statistics.blocks, 0);
        assert!(
            machine
                .native_publication
                .as_ref()
                .unwrap()
                .require_stopped(1, &[0])
                .is_ok()
        );
        assert_eq!(machine.host.services.len(), 1); // refusal does not release
    }
}
