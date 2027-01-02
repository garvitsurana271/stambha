//! `MTLDevice`: Metal objects over a Vulkan [`Backend`].
//!
//! The device owns every Metal object as a slab entry named by a typed id,
//! with the Vulkan objects behind it. Destroying an object releases its
//! descriptors and Vulkan objects only after the last submitted command
//! buffer that could use it completes. Resources are in [`resources`],
//! pipelines in [`pipelines`], indirect command buffers in [`indirect`] and
//! command submission in [`queue`].
use super::{
    binding::{DescriptorHeap, HeapArray, HeapLayout, ResourceId},
    capabilities::{ApiFeatures, Capabilities, Platform},
    error::{Error, Result},
    shader::{Compiler, Refusal},
    timing::{CallPhases, Recorder},
    vulkan::{
        BufferCreate, BufferUsage, MemoryProperties,
        backend::{Backend, Descriptor, Emulations, Object, requirements},
        object::{
            Buffer, BufferInfo, BufferView, ImageView, Memory, MemoryRequest, Sampler, Semaphore,
        },
    },
};
use alloc::{collections::VecDeque, vec::Vec};
use core::{ptr::NonNull, sync::atomic::AtomicU32};

/// A word the GPU writes after each submission's work, which the host reads
/// from any processor ([`Device::completion_word`]).
struct CompletionMarker {
    buffer: Buffer,
    word: NonNull<AtomicU32>,
}

/// The marker's memory: host-coherent, preferably cached, as the host polls
/// it and the GPU writes one word a submission.
const MARKER_MEMORY: MemoryRequest = MemoryRequest {
    device_address: false,
    required: MemoryProperties::HOST_VISIBLE.union(MemoryProperties::HOST_COHERENT),
    preferred: MemoryProperties::HOST_CACHED,
    mapped: true,
};

pub mod display;
mod execution_sets;
mod fault_dump;
#[cfg(test)]
pub(crate) mod fixture;
pub mod gpu_times;
pub mod indirect;
pub mod lifecycle;
mod memory_book;
pub use memory_book::MemoryOwner;
pub mod pass_times;
pub mod pins;
pub mod pipelines;
pub mod queue;
mod reclaim;
/// The share's budget, which the platform's memory plan reads too.
pub use crate::share;
pub use reclaim::Reclaimed;
pub mod resources;
pub use resources::SurfaceNote;

/// A slab of objects addressed by index; freed slots are reused.
#[derive(Debug)]
struct Slab<T> {
    entries: Vec<Option<T>>,
    free: Vec<u32>,
}

impl<T> Default for Slab<T> {
    fn default() -> Self {
        Self {
            entries: Vec::new(),
            free: Vec::new(),
        }
    }
}

impl<T> Slab<T> {
    fn insert(&mut self, value: T) -> u32 {
        match self.free.pop() {
            Some(index) => {
                self.entries[index as usize] = Some(value);
                index
            }
            None => {
                self.entries.push(Some(value));
                self.entries.len() as u32 - 1
            }
        }
    }

    fn get(&self, index: u32) -> Result<&T> {
        self.entries
            .get(index as usize)
            .and_then(Option::as_ref)
            .ok_or(Error::Invalid("unknown or destroyed object"))
    }

    fn get_mut(&mut self, index: u32) -> Result<&mut T> {
        self.entries
            .get_mut(index as usize)
            .and_then(Option::as_mut)
            .ok_or(Error::Invalid("unknown or destroyed object"))
    }

    fn iter(&self) -> impl Iterator<Item = &T> {
        self.entries.iter().flatten()
    }

    fn iter_mut(&mut self) -> impl Iterator<Item = &mut T> {
        self.entries.iter_mut().flatten()
    }

    fn remove(&mut self, index: u32) -> Result<T> {
        let value = self.entries.get_mut(index as usize).and_then(Option::take);
        let value = value.ok_or(Error::Invalid("unknown or destroyed object"))?;
        self.free.push(index);
        Ok(value)
    }
}

macro_rules! ids {
    ($($(#[$meta:meta])* $name:ident;)*) => {$(
        $(#[$meta])*
        #[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
        pub struct $name(pub u32);
    )*};
}

ids! {
    BufferId;
    TextureId;
    SamplerId;
    HeapId;
    MemoryId;
    LibraryId;
    /// `MTLBinaryArchive`.
    ArchiveId;
    FunctionId;
    RenderPipelineId;
    ComputePipelineId;
    EventId;
    CounterBufferId;
}

/// Stela diagnostics: how many surface-content notes the device holds until
/// the platform takes them ([`Device::take_surface_notes`]).
/// Stela diagnostics (temporary): raised from 32 so that the DIAG probe
/// notes survive a burst of seed notes until the platform takes them.
const SURFACE_NOTES: usize = 256;

pub struct Device<B: Backend, C: Compiler> {
    backend: B,
    compiler: C,
    capabilities: Capabilities,
    descriptors: DescriptorHeap,
    /// The universal queue's timeline: command buffer `n` signals `n`.
    timeline: Semaphore,
    /// The completion marker, when the backend maps one.
    marker: Option<CompletionMarker>,
    /// A descriptor of the timeline for the platform to wait on, until it
    /// takes it.
    completion: Option<i32>,
    submitted: u64,
    completed: u64,
    /// A submission failed; nothing pending will complete.
    lost: bool,
    quiesce: Option<lifecycle::QuiesceStatus>,
    /// Objects waiting for the command buffers that may read them, with the
    /// allocation bytes charged until their backend memory is destroyed.
    /// Entries follow release order.
    deferred: VecDeque<(pins::Release, Object, u64)>,
    /// Freed descriptor runs whose nulling waits for the retirement that
    /// frees them ([`Self::flush_pending_nulls`]), in release order.
    pending_nulls: VecDeque<(pins::Release, HeapArray, u32, u32)>,
    /// Samplers waiting for their descriptor nulls ([`Self::pending_nulls`]):
    /// destroyed only once every null of their release has landed.
    deferred_samplers: VecDeque<(pins::Release, Vec<Sampler>)>,
    /// Each IOSurface's last committed encode writer: the texture that
    /// last encoded it and the serial that published it, whose copy or
    /// working image the display selection takes
    /// ([`Self::apply_plane_changes`]). A texture id, not a device
    /// address: a device without buffer device addresses has none.
    encoded_writers: Vec<(u32, u32, u64)>,
    /// Ticks the next retirement may spend destroying what it frees, zero
    /// for no bound ([`Self::bound_destruction`]), and whether one left
    /// freeable objects for the next.
    destruction_budget: u64,
    destruction_left: bool,
    /// Who may read what is released now ([`Self::release_for`]).
    scope: pins::Scope,
    /// The serial what is released now was last in use at
    /// ([`Self::release_as_of`]); the newest submitted when none.
    release_serial: Option<u64>,
    /// The most deferred bytes that only held work kept ([`DeviceMemory`]).
    peak_pinned: u64,
    allocated: u64,
    /// The guest RAM among `allocated`.
    imported: resources::Imported,
    /// Display layers composed from a device copy of their planes.
    display_copies: u64,
    /// The allocations that ran out of memory ([`reclaim`]).
    shortage: reclaim::Shortage,
    /// The service's lock, which says when the platform withdrew a host
    /// call of the call served now ([`Self::watch_host_calls`]).
    host_calls: Option<alloc::sync::Arc<super::compiler::CompileLock>>,
    /// The bytes a test build holds the device to
    /// ([`VRAM_CAP`](crate::metal::vulkan::physical::VRAM_CAP)): at or over
    /// them an allocation runs out of memory without asking the driver.
    memory_cap: Option<u64>,
    /// An integrated GPU's share of RAM: the platform's probe of it, and
    /// what the device saw at its first allocation ([`share`]).
    share: Option<share::Budget>,
    /// A discrete GPU's probe of the RAM it may take past its VRAM
    /// ([`share::spills`]).
    spill: Option<share::SpillProbe>,
    resources: resources::Resources,
    pipelines: pipelines::Pipelines,
    execution_sets: execution_sets::ExecutionSets,
    indirect: Slab<indirect::IndirectObject>,
    /// A function's module may set or copy indirect commands' barriers, so
    /// any GPU-resident buffer's commands may have them.
    command_barriers: bool,
    /// A render pipeline runs the fragment tests in its fragment function
    /// ([`RenderPipelinePlan::tests_fragments`]), so passes keep storage
    /// copies of their depth and stencil attachments.
    ///
    /// [`RenderPipelinePlan::tests_fragments`]: super::pipeline::RenderPipelinePlan::tests_fragments
    tests_fragments: bool,
    queue: queue::Queue,
    /// What the device left undone with no call to refuse, such as work it
    /// submits later, each reported once.
    unsupported: Vec<&'static str>,
    /// What it left undone that no call has reported yet, oldest first.
    unreported: Vec<&'static str>,
    /// The phases of the call it serves now, for the platform's log.
    timing: Recorder,
    /// Who owned the GPU addresses of whole allocations, for a lost
    /// device's report.
    book: memory_book::MemoryBook,
    /// Render pipelines whose creation goes on in the background
    /// ([`crate::metal::deferred::COMPILING`]).
    background: pipelines::Background,
    /// Stela diagnostics: notes of the CPU-visible contents of the textures
    /// over surfaces whose seeds changed, queued for the boot's periodic
    /// report ([`Self::take_surface_notes`]).
    surface_notes: Vec<alloc::string::String>,
    /// Temporary diagnostic read-backs of the intermediate display chain.
    diagnostic_probes: display::Diagnostics,
}

/// What a device holds at one moment.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct DeviceMemory {
    /// `currentAllocatedSize`, with what waits for submitted work.
    pub allocated: u64,
    /// Objects destroyed once submitted work completes, and their bytes.
    pub deferred: usize,
    pub deferred_bytes: u64,
    /// The deferred objects and bytes that only held work keeps: released
    /// after everything running then completed. The peak is since the
    /// device opened.
    pub pinned: usize,
    pub pinned_bytes: u64,
    pub peak_pinned_bytes: u64,
    /// Submissions the queue has not finished.
    pub in_flight: usize,
    pub submitted: u64,
    pub completed: u64,
    /// Destroyed private textures kept for reuse, and how often creations
    /// reused one.
    pub recycled: resources::RecycleReport,
    /// Resources automatic heaps answered nil for, by cause.
    pub heap_refusals: resources::HeapRefusals,
    /// Textures of automatic heaps cleared as new ones.
    pub heap_clears: u64,
    /// The backend's memory blocks and the resources placed in them.
    pub blocks: crate::metal::vulkan::backend::MemoryBlocks,
    /// The upload chunks, which `allocated` does not count.
    pub chunks: crate::metal::upload::ChunkReport,
    /// Allocations that ran out of memory since the device opened.
    pub out_of_memory: u64,
    /// Each descriptor array's use, in [`HeapArray`] order.
    pub descriptors: [DescriptorUse; 5],
}

/// One descriptor array's indices: in use, released but waiting for the
/// GPU, and in all.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct DescriptorUse {
    pub in_use: u32,
    pub retiring: u32,
    pub count: u32,
}

impl core::fmt::Display for DescriptorUse {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "{}+{}/{}", self.in_use, self.retiring, self.count)
    }
}

impl<B: Backend, C: Compiler> Device<B, C> {
    /// The serials of the last command buffer submitted and the last seen
    /// complete.
    pub fn progress(&self) -> (u64, u64) {
        (self.submitted, self.completed)
    }

    /// Gives the device and its backend the platform's tick counter, which
    /// times the phases of the calls a [`Recorder`] names.
    pub fn set_clock(&mut self, ticks: fn() -> u64) {
        self.timing.set_clock(ticks);
        self.backend.set_clock(ticks);
    }

    /// Bounds the destruction of released objects in the retirements until
    /// [`Self::unbound_destruction`] to `ticks` each (by the platform's
    /// clock, [`Self::set_clock`]): a retirement past it leaves what it has
    /// not destroyed for the next ([`Self::destruction_left`]), which any
    /// look or call makes. Each object is still destroyed only once every
    /// command buffer that may read it is done, as before, only later.
    pub fn bound_destruction(&mut self, ticks: u64) {
        self.destruction_budget = ticks;
    }

    /// Ends [`Self::bound_destruction`].
    pub fn unbound_destruction(&mut self) {
        self.destruction_budget = 0;
    }

    /// Whether a bounded retirement left freeable objects undestroyed.
    pub fn destruction_left(&self) -> bool {
        self.destruction_left
    }

    /// The tick counter the platform gave.
    pub fn clock(&self) -> fn() -> u64 {
        self.timing.clock()
    }

    /// The phases of the call served now.
    pub fn timing(&mut self) -> &mut Recorder {
        &mut self.timing
    }

    /// The phases of the call that just ended, when one was timed.
    pub fn take_phases(&mut self) -> Option<CallPhases> {
        self.timing.take()
    }

    /// What the device holds now.
    pub fn memory(&self) -> DeviceMemory {
        let (pinned, pinned_bytes) = self.pinned();
        DeviceMemory {
            allocated: self.allocated,
            deferred: self.deferred.len(),
            deferred_bytes: self.deferred.iter().map(|&(_, _, bytes)| bytes).sum(),
            pinned,
            pinned_bytes,
            peak_pinned_bytes: self.peak_pinned.max(pinned_bytes),
            in_flight: self.queue.in_flight_count(),
            submitted: self.submitted,
            completed: self.completed,
            recycled: self.recycled(),
            heap_refusals: self.heap_refusals(),
            heap_clears: self.heap_clears(),
            blocks: self.backend.memory_blocks(),
            chunks: self.upload_chunks(),
            out_of_memory: self.out_of_memory(),
            descriptors: core::array::from_fn(|index| {
                let array = HeapArray::ALL[index];
                DescriptorUse {
                    in_use: self.descriptors.in_use(array),
                    retiring: self.descriptors.retiring(array),
                    count: self.descriptors.layout().count(array),
                }
            }),
        }
    }

    /// Reports `what` the device leaves undone, once.
    fn unsupported(&mut self, what: &'static str) {
        if !self.unsupported.contains(&what) {
            self.unsupported.push(what);
            self.unreported.push(what);
        }
    }

    /// The oldest thing the device left undone that no call's status
    /// reported; each is answered once.
    pub fn take_unsupported(&mut self) -> Option<&'static str> {
        (!self.unreported.is_empty()).then(|| self.unreported.remove(0))
    }

    /// The compiler's detail of the last function it refused, once.
    pub fn take_refusal(&mut self) -> Option<Refusal> {
        self.compiler.take_refusal()
    }

    /// Stela diagnostics: queues a note of the CPU-visible contents of a
    /// surface's texture, holding at most [`SURFACE_NOTES`] of them until the
    /// platform takes them ([`Self::take_surface_notes`]).
    pub fn push_surface_note(&mut self, note: alloc::string::String) {
        if self.surface_notes.len() < SURFACE_NOTES {
            self.surface_notes.push(note);
        }
    }

    /// Stela diagnostics: the surface notes queued since the last take.
    pub fn take_surface_notes(&mut self) -> Vec<alloc::string::String> {
        self.poll_diagnostic_probes();
        core::mem::take(&mut self.surface_notes)
    }

    /// Opens the device, refusing Vulkan devices that lack a feature the
    /// binding ABI or command model relies on.
    pub fn new(
        mut backend: B,
        compiler: C,
        platform: &Platform,
        emulations: Emulations,
    ) -> Result<Self> {
        let physical = backend.physical_device();
        if let Some(missing) = requirements(&physical.features, emulations)
            .iter()
            .find(|requirement| !requirement.present)
        {
            return Err(Error::Unsupported(missing.name));
        }
        let capabilities = Capabilities::derive(
            physical,
            platform,
            compiler.features(),
            ApiFeatures::IMPLEMENTED,
        );
        // Only a GPU that takes its memory from the share is budgeted by it.
        let unified = capabilities.has_unified_memory;
        let layout = HeapLayout::of(physical);
        let timeline = backend.create_semaphore(0)?;
        let completion = backend.export_semaphore(timeline);
        let marker = completion_marker(&mut backend);
        Ok(Self {
            backend,
            compiler,
            capabilities,
            descriptors: DescriptorHeap::new(layout),
            timeline,
            marker,
            completion,
            submitted: 0,
            completed: 0,
            lost: false,
            quiesce: None,
            deferred: VecDeque::new(),
            pending_nulls: VecDeque::new(),
            deferred_samplers: VecDeque::new(),
            encoded_writers: Vec::new(),
            destruction_budget: 0,
            destruction_left: false,
            scope: pins::Scope::DEVICE,
            release_serial: None,
            peak_pinned: 0,
            allocated: 0,
            imported: resources::Imported::default(),
            display_copies: 0,
            shortage: reclaim::Shortage::default(),
            host_calls: None,
            memory_cap: crate::metal::vulkan::physical::VRAM_CAP,
            share: share::budget(share::probe(), unified),
            spill: share::spill_probe(unified),
            resources: resources::Resources::default(),
            pipelines: pipelines::Pipelines::default(),
            execution_sets: execution_sets::ExecutionSets::default(),
            indirect: Slab::default(),
            command_barriers: false,
            tests_fragments: false,
            queue: queue::Queue::default(),
            unsupported: Vec::new(),
            unreported: Vec::new(),
            timing: Recorder::default(),
            book: memory_book::MemoryBook::default(),
            background: pipelines::Background::default(),
            surface_notes: Vec::new(),
            diagnostic_probes: display::Diagnostics::default(),
        })
    }

    pub fn capabilities(&self) -> &Capabilities {
        &self.capabilities
    }

    pub fn backend(&mut self) -> &mut B {
        &mut self.backend
    }

    /// A lost device cannot resume under its old object identities. Keep
    /// in-flight imports pinned until the native owner proves DMA has stopped.
    pub fn mark_lost(&mut self) {
        self.lost = true;
    }

    pub fn is_lost(&self) -> bool {
        self.lost
    }

    /// The newest serial a poll saw completed, without asking the GPU.
    pub fn completed_serial(&self) -> u64 {
        self.completed
    }

    /// The newest serial submitted.
    pub fn submitted_serial(&self) -> u64 {
        self.submitted
    }

    /// The low 32 bits of the newest serial whose submission's work the GPU
    /// finished, as the GPU wrote them after that work with every earlier
    /// write made visible to the host: readable from any processor without
    /// the driver, valid while this device lives. `None` without a marker or
    /// once lost.
    pub fn completion_word(&self) -> Option<NonNull<AtomicU32>> {
        self.marker
            .as_ref()
            .filter(|_| !self.lost)
            .map(|marker| marker.word)
    }

    /// The marker buffer the commands writing serial `serial` write, for the
    /// submission that signals the timeline's `serial`.
    fn marker_buffer(&self) -> Option<Buffer> {
        self.marker.as_ref().map(|marker| marker.buffer)
    }

    /// A descriptor of the queue's timeline, which signals each serial as it
    /// completes, for the platform to wait on and own: once per device.
    pub fn take_completion(&mut self) -> Option<i32> {
        self.completion.take()
    }

    /// Exports the queue's timeline again for [`Self::take_completion`],
    /// as the platform's waiter that took it left: whether one is offered.
    /// None once lost.
    pub fn rearm_completion(&mut self) -> bool {
        if self.lost {
            return false;
        }
        if self.completion.is_none() {
            self.completion = self.backend.export_semaphore(self.timeline);
        }
        self.completion.is_some()
    }

    /// `currentAllocatedSize`, including allocations pending GPU completion.
    pub fn current_allocated_size(&self) -> u64 {
        self.allocated
    }

    /// Writes `descriptor` into a fresh heap index.
    fn descriptor(&mut self, descriptor: Descriptor) -> Result<u32> {
        let index = self.descriptors.allocate(descriptor.array())?;
        if let Err(error) = self.backend.write_descriptor(index, descriptor) {
            // Never written: the slot goes back to retiring, as a freed one.
            self.descriptors
                .release_run(descriptor.array(), index, 1, self.submitted);
            return Err(error);
        }
        Ok(index)
    }

    /// Runs `release` with `scope` naming who may read what it releases,
    /// instead of every command buffer: a connection's own objects are
    /// read only by its command buffers committed since it made them
    /// ([`pins`]).
    pub fn release_for<T>(
        &mut self,
        scope: pins::Scope,
        release: impl FnOnce(&mut Self) -> T,
    ) -> T {
        let outer = core::mem::replace(&mut self.scope, scope);
        let result = release(self);
        self.scope = outer;
        result
    }

    /// Runs `release` as of the earlier release `at`: what it releases was
    /// out of use since then, so it waits only for the command buffers that
    /// may have read it at `at`, not for every one submitted since.
    fn release_as_of<T>(&mut self, at: pins::Release, release: impl FnOnce(&mut Self) -> T) -> T {
        let outer = self.release_serial.replace(at.serial);
        let result = self.release_for(at.scope, release);
        self.release_serial = outer;
        result
    }

    /// A release now, by the current scope.
    fn release_now(&self) -> pins::Release {
        pins::Release {
            serial: self.release_serial.unwrap_or(self.submitted),
            scope: self.scope.clone(),
        }
    }

    /// Whether no command buffer in flight may read what `release` frees.
    /// One seen complete but not yet retired still counts: retiring reads
    /// its mapped ranges.
    fn frees(&self, release: &pins::Release) -> bool {
        !self.queue.reads(release)
    }

    /// Whether `object`, which `release` released, may be destroyed now:
    /// whole memory once no command buffer in flight may reach it
    /// ([`queue::Queue::reaches_memory`]), anything else once none may read
    /// it.
    fn frees_object(&self, release: &pins::Release, object: Object) -> bool {
        match object {
            Object::Memory(_) => !self.queue.reaches_memory(release),
            _ => self.frees(release),
        }
    }

    /// The deferred objects and bytes that only held work keeps.
    fn pinned(&self) -> (usize, u64) {
        self.deferred
            .iter()
            .filter(|(release, ..)| release.serial <= self.completed)
            .fold((0, 0), |(count, bytes), &(_, _, more)| {
                (count + 1, bytes + more)
            })
    }

    /// Destroys `object` once no command buffer that may read it is in
    /// flight: by default, every one submitted so far.
    fn defer(&mut self, object: Object) {
        self.defer_allocation(object, 0);
    }

    fn defer_allocation(&mut self, object: Object, allocated: u64) {
        if let Object::Memory(memory) = object {
            self.book.release(memory, self.submitted);
        }
        let release = self.release_now();
        // A descriptor released in this turn still names this resource
        // until its null write lands: the resource stays alive with it.
        let null_pending = self.pending_nulls.iter().any(|(held, ..)| held == &release);
        if !self.lost && !null_pending && self.frees_object(&release, object) {
            self.destroy_now(object);
            self.allocated -= allocated;
        } else {
            self.deferred.push_back((release, object, allocated));
        }
    }

    /// Frees the descriptors of `id` once no command buffer that may read
    /// them is in flight: the run of `low_length` from its low half and its
    /// high half's run. Their nulling waits for the same retirement
    /// ([`Self::flush_pending_nulls`]), so work recorded against them —
    /// held behind an event, not yet submitted — still reads their
    /// contents when it runs.
    fn release_id(&mut self, id: ResourceId, arrays: [HeapArray; 2], low_length: u32) {
        let runs = [(id.low(), low_length), (id.high_index(), id.high_count())];
        for ((first, length), array) in runs.into_iter().zip(arrays) {
            if first != super::binding::NULL_DESCRIPTOR {
                let release = self.release_now();
                self.defer_nulls(release.clone(), array, first, length);
                self.descriptors
                    .release_run_for(array, first, length, release);
            }
        }
    }

    /// Frees one descriptor once no command buffer that may read it is in
    /// flight, its nulling deferred with it (see [`Self::release_id`]).
    fn release_descriptor(&mut self, array: HeapArray, index: u32) {
        let release = self.release_now();
        self.defer_nulls(release.clone(), array, index, 1);
        self.descriptors.release_run_for(array, index, 1, release);
    }

    /// Queues the nulling of a freed run for its retirement point: the
    /// contents stay valid for recorded work until nothing that may read
    /// them is pending, and no later recording can reach the slot before
    /// the null lands (runs return to the free list only at that point).
    /// Samplers queue too: without `PARTIALLY_BOUND` every remaining slot
    /// of the statically used sampler binding must stay valid, so a freed
    /// sampler restores the backend's null sampler at retirement.
    fn defer_nulls(&mut self, release: pins::Release, array: HeapArray, first: u32, length: u32) {
        self.pending_nulls
            .push_back((release, array, first, length));
    }

    /// Nulls every freed run whose readers have finished, in release
    /// order, keeping the rest queued. A failed write keeps its run
    /// queued and fails the retirement.
    fn flush_pending_nulls(&mut self) -> Result<()> {
        // A lost device writes no descriptor: the queued nulls and the
        // views and samplers they hold stay deferred, not destroyed early.
        if self.lost {
            return Ok(());
        }
        // A backend that would have to wait for unrelated pending work
        // keeps every null queued for a later poll instead of blocking
        // completion reporting behind that wait (or failing it). With no
        // null queued there is nothing to write, so skip the readiness
        // check (and its driver call); the sampler drain below still runs.
        if !self.pending_nulls.is_empty() && self.backend.descriptor_write_blocked()? {
            return Ok(());
        }
        let mut kept = VecDeque::new();
        let mut outcome = Ok(());
        let mut queued = core::mem::take(&mut self.pending_nulls);
        while let Some((release, array, first, length)) = queued.pop_front() {
            // Only this run's own readers keep it queued; one failed run
            // must not hold back another array's ready runs. The first
            // error is still reported at the end.
            if self.queue.reads(&release) {
                kept.push_back((release, array, first, length));
                continue;
            }
            let mut failed = false;
            for index in first..first.saturating_add(length) {
                match self.null_descriptor(array, index) {
                    Ok(()) => {}
                    // A lost device writes nothing more: keep this run and
                    // every run after it queued for lost-device cleanup, and
                    // report the loss before destroying any sampler those
                    // runs still hold. An earlier ordinary error no longer
                    // wins: loss supersedes it.
                    Err(Error::DeviceLost) => {
                        kept.push_back((release, array, first, length));
                        kept.append(&mut queued);
                        self.pending_nulls = kept;
                        return Err(Error::DeviceLost);
                    }
                    Err(error) => {
                        if outcome.is_ok() {
                            outcome = Err(error);
                        }
                        failed = true;
                        break;
                    }
                }
            }
            if failed {
                kept.push_back((release, array, first, length));
            }
        }
        self.pending_nulls = kept;
        // Samplers whose every descriptor null has landed are destroyed now;
        // one whose release still has a queued null stays alive.
        let deferred = core::mem::take(&mut self.deferred_samplers);
        let mut kept_samplers = VecDeque::new();
        for (release, samplers) in deferred {
            if self
                .pending_nulls
                .iter()
                .any(|(pending, ..)| pending == &release)
            {
                kept_samplers.push_back((release, samplers));
            } else {
                for sampler in samplers {
                    self.destroy_now(Object::Sampler(sampler));
                }
            }
        }
        self.deferred_samplers = kept_samplers;
        outcome
    }

    /// Writes the null descriptor for a freed heap slot, so a pipeline
    /// recorded later reads a null surface for it instead of the destroyed
    /// view the slot held (boots 237-239: hasvk recording dereferenced a
    /// freed view's image for a reused slot and faulted in the system
    /// engine). Samplers restore the backend's own null sampler, a real
    /// handle valid without `nullDescriptor`. Called only at retirement
    /// ([`Self::flush_pending_nulls`]), when no recorded work can still
    /// read the slot.
    fn null_descriptor(&mut self, array: HeapArray, index: u32) -> Result<()> {
        let descriptor = match array {
            HeapArray::SampledImages => Descriptor::SampledImage(ImageView(0)),
            HeapArray::StorageImages => Descriptor::StorageImage(ImageView(0)),
            HeapArray::UniformTexelBuffers => Descriptor::UniformTexelBuffer(BufferView(0)),
            HeapArray::StorageTexelBuffers => Descriptor::StorageTexelBuffer(BufferView(0)),
            HeapArray::Samplers => Descriptor::Sampler(self.backend.null_sampler()),
        };
        self.backend.write_descriptor(index, descriptor)
    }

    /// Cleans up a descriptor run whose writes failed part-way: nulls the
    /// slots already written (before their views are destroyed by the
    /// caller) and releases the whole run so no capacity leaks.
    fn fail_run(&mut self, array: HeapArray, first: u32, written: u32, total: u32) {
        // A lost device writes no descriptor: its slots and backing stay
        // under lost-device cleanup, as `flush_pending_nulls` leaves them.
        if !self.lost {
            for index in first..first.saturating_add(written) {
                if let Err(error) = self.null_descriptor(array, index) {
                    // Restoring a null met a real loss: latch it so the
                    // caller answers DeviceLost and no later rollback write
                    // touches the lost device.
                    if error == Error::DeviceLost {
                        self.lost = true;
                        break;
                    }
                }
            }
        }
        for index in first..first.saturating_add(total) {
            self.release_descriptor(array, index);
        }
    }

    /// The error a rollback answers: a device loss it observed supersedes
    /// the original failure, so the service does not admit work on a lost
    /// device.
    fn rollback_error(&self, error: Error) -> Error {
        if self.lost { Error::DeviceLost } else { error }
    }

    fn release_memory(&mut self, memory: Memory, bytes: u64) {
        self.defer_allocation(Object::Memory(memory), bytes);
    }

    /// Destroys `object` now that no submitted work uses it; freed memory
    /// leaves the book as of the completed serial.
    fn destroy_now(&mut self, object: Object) {
        let Object::Memory(memory) = object else {
            self.backend.destroy(object);
            return;
        };
        // Its address, while it has one, for a fault in it later.
        if self.book.lacks_address(memory)
            && let Some(va) = self.backend.memory_address(memory)
        {
            self.book.learn_address(memory, va);
        }
        self.imported.remove(memory);
        let kept = self.backend.kept_bound(memory);
        self.book.free(memory, self.completed, kept);
        self.backend.destroy(object);
        let unbound = self.backend.take_unbound();
        self.book.unbound(&unbound, self.completed);
    }

    /// Notes `memory`, a whole allocation of `bytes` that `what` owns, in
    /// the book; memory placed in a block is not, as freeing it unmaps
    /// nothing.
    fn book_memory(
        &mut self,
        memory: Memory,
        bytes: u64,
        what: impl FnOnce() -> alloc::string::String,
    ) {
        if self.backend.whole_memory(memory) {
            self.book.note(memory, bytes, what(), self.submitted);
        }
    }

    /// The newest frees of whole allocations and the live ranges either
    /// side, which name what the address of a GPU MMU fault held.
    pub fn memory_book_report(&mut self) -> Vec<alloc::string::String> {
        for memory in self.book.addressless() {
            if let Some(va) = self.backend.memory_address(memory) {
                self.book.learn_address(memory, va);
            }
        }
        self.book.report(self.submitted)
    }
}

#[cfg(test)]
pub(crate) mod tests;

/// The completion marker: a small buffer of host-coherent memory the host
/// maps, zero until the first submission writes it. `None` when the backend
/// gives no such view; completion is then only the driver's.
fn completion_marker<B: Backend>(backend: &mut B) -> Option<CompletionMarker> {
    if !backend.maps_words() {
        return None;
    }
    let info = BufferInfo {
        size: 256,
        usage: BufferUsage::TRANSFER_DST,
        flags: BufferCreate::EMPTY,
    };
    let allocation = backend.create_buffer(&info, MARKER_MEMORY).ok()?;
    match backend.host_word(allocation.memory, 0) {
        Some(word) => Some(CompletionMarker {
            buffer: allocation.buffer,
            word,
        }),
        None => {
            backend.destroy(Object::Buffer(allocation.buffer));
            backend.destroy(Object::Memory(allocation.memory));
            None
        }
    }
}
