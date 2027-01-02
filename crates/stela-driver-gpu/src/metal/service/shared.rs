//! [`Service`] for every PE at once, as the call gate's [`GateService`].
//!
//! The device is one Vulkan device with one state, so calls take turns under
//! a lock. A PE waiting its turn runs the platform's `relax`, since the call
//! it waits for may need that PE: on the CPU that runs the kernel, waiting
//! without running it would never end. Each call runs through the platform's
//! `run`, as a compile needs more stack than a PE keeps; the lock makes one
//! such stack enough for a device.
//!
//! The gate asks about completed work under the board's lock, where a Vulkan
//! call would hold up every PE, so [`GateService::signaled`] only reads a
//! flag. The platform reports each GPU interrupt ([`SharedService::interrupted`]);
//! whoever next holds the service looks at the device for what completed.
//!
//! A `Poll` that finds another call holding the service is answered with the
//! newest serial a holder saw completed, rather than waiting out a commit or
//! a compile: the completion interrupt that wakes a frontend's poll is raised
//! only once a holder has seen that serial, so the answer covers it. Only a
//! connection whose poll the service itself answered is answered this way,
//! and never once the device is lost.
//!
//! The platform's waiter on the device's completion timeline may publish a
//! completed serial itself ([`SharedService::completed_through`]), without a
//! turn, when every host-visible memory type is coherent: completion then
//! needs no invalidation before the CPU reads what the GPU wrote. The next
//! holder looks at the device before its call, so what it answers agrees.
//!
//! No compilation runs in a turn. A pipeline creation or commit that needs
//! one no cache holds (AIR to NIR, or a pipeline's creation, which runs NIR
//! to machine code) fails without writing to its caller and leaves a job
//! ([`crate::metal::deferred`]); the service answers the call
//! [`Status::Pending`] and the frontend calls again after a moment, its
//! processor back in the guest meanwhile. A commit's replay that meets a
//! missing variant discards its command buffer, as nothing it did before
//! stays, and once replay changes an indirect command buffer it compiles in
//! its turn ([`Compiler::stop_deferring`]). Until its job has run, a call
//! made again is answered `Pending` without a turn. A new texture's kernel
//! memory, which Linux can take many frames to make, defers the same way:
//! the job allocates it, and the call's next run takes it.
//!
//! Driver work that needs no service state runs after the call's turn, so
//! that its host kernel calls, which wait for the boot processor's Linux,
//! hold no other connection's call: an import's export and the driver's
//! import of it, and frees of evicted kept imports
//! ([`crate::metal::vulkan::backend::Outside`]). It runs one call at a time
//! on a stack of its own ([`SharedService::set_outside_stack`]) under the
//! outside lock. Lock order: the turn and the outside lock are never held
//! together (a call drops its turn before it takes the outside lock, and
//! takes the turn again only after releasing it); the compile lock is taken
//! inside a turn or by a job, never with the outside lock; the recent-import
//! hashes' and jobs' spin locks are leaves. What stays under the turn: the
//! connections' object tables, the device's resource and queue state, the
//! Vulkan queue and command pools, and the backend's import bookkeeping,
//! which an outside import joins in a second, short turn. The Linux layer is
//! unchanged: posted calls go on its lock-free list from any processor, and
//! only the boot processor runs Linux.
//!
//! The platform runs the jobs ([`SharedService::run_job`]) where it allows
//! long host work, one at a time on a stack of their own
//! ([`SharedService::set_compile_stack`]) under the compile lock, which AIR
//! compilations in a turn also take. A long pipeline creation is set aside
//! on its stack, without the lock, while the queue runs on a second one
//! ([`SharedService::set_aside_stack`]), their slices taking turns. What a
//! job made is adopted at the next call's turn, which its call's next run
//! then finds. A render pipeline creation or commit that waited long enough
//! for its job runs again in the background ([`deferred::COMPILING`]): it
//! goes on, and draws nothing with what the job still makes. Only owned inputs
//! cross: the libraries' bytes, the driver's NIR options, copies of NIR and
//! pipeline caches, which are internally synchronized; the device's queue
//! and command pools stay the turn's.
use super::{
    Service, StagedLibrary,
    wire::{self, GateCall, NewLibraryRequest, Operation, Span, Status},
};
use crate::metal::{
    compiler::{self, AirCompiler, CompileLock, SharedHold},
    deferred::{self, Done, Job, JobLock, Lanes, Made, Owner, Pick, Sliced, Slicer},
    error::Error,
    shader::Compiler,
    timing::CallPhases,
    vulkan::{
        MemoryProperties,
        backend::{Backend, Outside},
    },
};
use alloc::{boxed::Box, collections::VecDeque, format, string::String, sync::Arc, vec::Vec};
use core::{
    any::Any,
    cell::UnsafeCell,
    mem::size_of,
    num::NonZeroU64,
    ops::{Deref, DerefMut},
    sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, AtomicU64, AtomicUsize, Ordering},
};
use stela_contracts::gate::{BundleReport, CallerFault, CallerMemory, GateService, MemoryRange};
use stela_crypto::{Sha256, digest::Digest};

mod display;
pub use display::DisplayTarget;
mod read_back;
use read_back::{ReadBacks, Step};

pub struct SharedService<B: Backend, C: Compiler> {
    service: UnsafeCell<Service<B, C>>,
    locked: AtomicBool,
    /// The GPU interrupted since the device was last asked.
    stale: AtomicBool,
    /// Completed work the gate has not taken.
    completed: AtomicBool,
    /// The newest serial a holder saw completed, or POLL_UNAVAILABLE.
    reached: AtomicU64,
    /// Connections whose `Poll` the service answered, zero for a free slot:
    /// those a busy service answers from `reached`.
    polling: [AtomicU64; POLLING],
    /// Submissions not yet seen complete, with when each was submitted;
    /// only a turn's holder touches it.
    pending: UnsafeCell<Pending>,
    /// Since [`SharedService::take_latency`]: submissions seen complete,
    /// the ticks from submission until a holder saw each complete, and the
    /// longest of those.
    latency: [AtomicU64; 3],
    /// The completion timelines handed to the platform, one per device: a
    /// waiter publishes for the newest only.
    timeline: AtomicU64,
    /// The newest serial a holder saw submitted, past which nothing is
    /// published.
    submitted: AtomicU64,
    /// The platform's waiter's newest reading of the completion timeline,
    /// published or not, with the low 16 bits of its generation above bit
    /// 48: a look takes it instead of asking the driver.
    waited: AtomicU64,
    /// Whether a waiter may publish completions without a turn: no
    /// host-visible memory needs an invalidation.
    publishable: AtomicBool,
    /// When a serial was published without a turn, by serial modulo
    /// [`PENDING`]: the serial and the tick.
    early: [(AtomicU64, AtomicU64); PENDING],
    /// The stack jobs run on, zero while the platform runs none, and the
    /// lock they run under.
    compile_stack: AtomicU64,
    /// More stacks, zero for none: while jobs set aside keep some, the
    /// queue's jobs run on one they leave
    /// ([`SharedService::set_aside_stack`]).
    aside_stacks: [AtomicU64; 2],
    /// The ticks of slices after which a pipeline creation is set aside
    /// while another job waits, zero for never ([`deferred::sets_aside`]).
    aside_after: AtomicU64,
    /// The ticks a process waits for jobs before its parked render pipeline
    /// creation or commit runs again in the background, zero for never
    /// ([`deferred::Waited`]).
    background_after: AtomicU64,
    /// How many processors run a job's slice now: slices of the job set
    /// aside and of the queue's may run together, up to [`SLICES`].
    slicing: AtomicU32,
    /// The platform's [`Slicer`], as an address, zero while jobs run whole.
    slicer: AtomicUsize,
    /// Calls made again after a withdrawn host call, which name their jobs.
    waited_calls: AtomicU64,
    /// The longest a frontend call waits for the turn before it is answered
    /// `Pending`, in ticks; 0 waits for as long as the holder holds it.
    wait_bound: AtomicU64,
    job_lock: JobLock,
    jobs: Spin<Jobs>,
    /// Calls that wait for memory, how long one waits for a command buffer
    /// to finish before it is tried anyway, and how long without one
    /// finishing before it fails, in ticks ([`Self::set_memory_wait`]).
    shorts: Spin<Shorts>,
    memory_retry: AtomicU64,
    memory_stuck: AtomicU64,
    /// `NewLibrary` calls' bytes read so far, before their turns.
    staging: Spin<Vec<Staging>>,
    /// How long a `NewLibrary` call reads its library at one run, before
    /// its turn, in ticks; 0 reads one piece.
    library_budget: AtomicU64,
    /// The bytes it reads and digests at once ([`LIBRARY_PIECE_BYTES`]).
    library_piece: AtomicUsize,
    /// The guest RAM the latest imports named, by a hash of their ranges.
    imported: Spin<RecentImports>,
    /// The stack driver work outside the turn runs on, zero for none (it
    /// then stays in the turn), and the lock its user holds.
    outside_stack: AtomicU64,
    outside_locked: AtomicBool,
    /// The backend's outside work as the last turn saw it, for the
    /// platform's upkeep ([`SharedService::upkeep`]), which takes no turn;
    /// whether the platform was asked for one; and the ticks each part of
    /// the platform's look may take ([`SharedService::set_look_budget`]).
    outside_seen: Spin<Option<Arc<dyn Outside>>>,
    /// The device's completion marker as the last turn saw it, null for
    /// none or a lost device, and the processors reading it now: a turn
    /// that clears it waits for them, so no read outlives the device.
    marker: AtomicPtr<AtomicU32>,
    marker_readers: AtomicU32,
    upkeep_asked: AtomicBool,
    look_budget: AtomicU64,
    /// Refused submissions whose command buffers' connections were not yet
    /// told: raised before the refused submission's signals are made, so
    /// while it is not zero no poll is answered from the published serial,
    /// which cannot say which command buffer failed.
    refusals: Arc<AtomicU32>,
    /// `GetBytes` calls whose GPU copies are finished outside the turn.
    read_backs: ReadBacks,
    host: ServiceHost,
}

/// Deferred compilations and the calls that wait for them.
#[derive(Default)]
struct Jobs {
    /// Jobs not yet run, each with when it was queued.
    queued: VecDeque<(Job, u64)>,
    running: Option<[u8; 32]>,
    /// The job a slice is running now, with the ticks and slices it had
    /// completed before this slice and when it was queued: its `Active` is
    /// owned by the slice runner while it runs, so a stall report reads
    /// these instead.
    executing: Vec<([u8; 32], u64, u64, u64)>,
    /// Slices running now, of the queue's lane and of the set-aside one.
    foreground_running: u32,
    aside_running: u32,
    /// The compile stacks those slices run on: no two jobs share one.
    stacks_running: Vec<u64>,
    /// The job that ran a slice and gave its processor back, while no
    /// processor resumes it.
    active: Option<Active>,
    /// Long pipeline creations set aside for the queue
    /// ([`deferred::sets_aside`]), between their slices, the one to run
    /// next first, and their keys, each kept until its job ended.
    aside: VecDeque<Active>,
    aside_keys: Vec<[u8; 32]>,
    /// Slices of other jobs since one set aside last ran.
    since_aside: u32,
    /// Jobs that ran, for the next turn to adopt.
    done: Vec<Done>,
    /// Calls answered `Pending`, by the key they wait for.
    parked: VecDeque<Parked>,
    /// How long each connection that parked a call waited of late.
    waited: Vec<(u64, deferred::Waited)>,
    report: JobReport,
}

impl Jobs {
    /// Whether the job of `key` runs: in slices or set aside.
    fn runs(&self, key: [u8; 32]) -> bool {
        self.running == Some(key) || self.aside_keys.contains(&key)
    }

    /// How long `connection` waited for jobs of late.
    fn waited(&mut self, connection: u64) -> &mut deferred::Waited {
        let at = self
            .waited
            .iter()
            .position(|&(known, _)| known == connection)
            .unwrap_or_else(|| {
                self.waited.push((connection, deferred::Waited::default()));
                self.waited.len() - 1
            });
        &mut self.waited[at].1
    }

    /// The oldest queued job that may start: with two pipeline creations
    /// set aside, only one its calls cannot go on without, as a third long
    /// compile would take the last stack, and more memory than two.
    fn startable(&self) -> Option<usize> {
        let crowded = self.aside_keys.len() >= 2;
        self.queued
            .iter()
            .position(|(job, _)| !crowded || !job.passable)
    }

    /// Whether the job of `key` is still to run or runs.
    fn waits(&self, key: [u8; 32]) -> bool {
        self.runs(key) || self.queued.iter().any(|(job, _)| job.key == key)
    }

    /// Queues each of `new` at `now` unless one of its key is queued,
    /// running or done: those are answered, for the caller to drop outside
    /// the lock, as a job frees what it holds.
    fn enqueue(&mut self, new: Vec<Job>, now: u64) -> Vec<Job> {
        let mut unwanted = Vec::new();
        for job in new {
            if self.waits(job.key) || self.done.iter().any(|done| done.key == job.key) {
                unwanted.push(job);
            } else {
                self.queued.push_back((job, now));
            }
        }
        unwanted
    }
}

/// A job run in slices ([`SharedService::set_job_slicer`]), between them.
struct Active {
    sliced: Box<dyn Sliced>,
    /// What it made, once it ended.
    made: Arc<Spin<Option<Done>>>,
    /// The compile lock, from its first slice until what it made is
    /// published; none once it is set aside.
    _held: Option<SharedHold>,
    key: [u8; 32],
    /// Who adopts what it makes.
    owner: Owner,
    /// The compile stack it runs on.
    stack: u64,
    /// When it was queued.
    queued: u64,
    /// From queueing to its first slice.
    waited: u64,
    /// When its last slice ended.
    last: u64,
    /// Its slices' ticks, and how many it ran.
    ticks: u64,
    slices: u64,
}

/// Which job a slice ran.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Lane {
    Foreground,
    /// The one set aside of this key.
    Aside([u8; 32]),
}

/// What one [`SharedService::run_job`] ran.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct JobSlice {
    /// It began a job.
    pub started: bool,
    /// The job ended.
    pub finished: bool,
    /// Its ticks: one slice, or the whole job when it ran whole.
    pub ticks: u64,
    /// It ran a slice of the job set aside.
    pub aside: bool,
    /// The job it ran was set aside after it.
    pub set_aside: bool,
}

/// A call answered `Pending`: the same call made again is answered so
/// until the job of `key` has run.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Parked {
    connection: u64,
    record: u64,
    operation: u32,
    request: u64,
    key: [u8; 32],
    /// When it was first answered `Pending`, in the platform's ticks.
    at: u64,
    /// When it parked again after a run in the background.
    tried: Option<u64>,
}

/// What a call made again while it is parked is answered
/// ([`SharedService::still_pending`]).
enum Again {
    /// `Pending`, without a turn: its job still runs.
    Pending,
    /// A turn in the background ([`deferred::COMPILING`]): it waited long
    /// enough. When it first was answered `Pending`.
    Background(u64),
    /// A turn, as any call.
    Run,
}

/// Whether a call of `operation` that waits for a job goes on in the
/// background: a render pipeline creation, answered while its job runs, and
/// a commit, whose draws of render pipelines and variants that jobs still
/// make draw nothing.
fn backgrounds(operation: u32) -> bool {
    operation == Operation::NewRenderPipeline.raw() || operation == Operation::Commit.raw()
}

/// A call short of memory, made again as the GPU's work in flight finishes
/// ([`SharedService::set_memory_wait`]).
#[derive(Clone, Copy)]
struct Short {
    connection: u64,
    record: u64,
    operation: u32,
    request: u64,
    /// The newest serial submitted at its first try: once that completes
    /// and memory is still short, the call fails.
    until: u64,
    /// The serials complete at its first and its newest try.
    from: u64,
    completed: u64,
    /// When its newest try ended, and when a try last found more complete.
    tried: u64,
    progressed: u64,
    tries: u64,
    /// Which wait for memory of the boot it is.
    count: u64,
}

impl Short {
    fn is(&self, connection: NonZeroU64, record: u64, call: &GateCall) -> bool {
        (self.connection, self.record, self.operation, self.request)
            == (
                connection.get(),
                record,
                call.operation,
                call.request.address,
            )
    }
}

/// Calls short of memory kept at once; past it the oldest is forgotten, and
/// its wait starts over.
const SHORT: usize = 64;

/// The most job slices that run at once: one of the queue's and one set
/// aside, so a long compile's slices do not hold the other lane's.
const SLICES: u32 = 2;

/// The calls short of memory, and how many there were.
#[derive(Default)]
struct Shorts {
    calls: VecDeque<Short>,
    count: u64,
}

/// More calls than wait at once; the oldest is forgotten, and asks again.
const PARKED: usize = 128;

/// Jobs run since the last [`SharedService::take_job_report`], in the
/// platform's ticks.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct JobReport {
    pub ran: u64,
    pub ticks: u64,
    pub longest: u64,
    /// The host steps jobs ran in, and the longest one: a job run whole is
    /// one step.
    pub slices: u64,
    pub longest_slice: u64,
    /// From queueing to running, the longest and the total over `ran`.
    pub longest_queued: u64,
    pub queued: u64,
    /// Calls answered `Pending`, with a turn and without one.
    pub deferred: u64,
    pub repeated: u64,
    /// Parked calls made again after their job ran: how many, and from
    /// their first `Pending` to that call, the total and the longest. The
    /// time a guest thread waited for its job.
    pub resumed: u64,
    pub resumed_after: u64,
    pub longest_resumed_after: u64,
    /// Jobs set aside for the queue, and slices run of one set aside.
    pub set_aside: u64,
    pub aside_slices: u64,
    /// Parked calls that ran again in the background, and the jobs calls
    /// left there, which no call waits for.
    pub backgrounded: u64,
    pub background_jobs: u64,
}

/// A call's job that has not finished: its operation, how long its call
/// has waited, and the time and slices the job itself has run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct JobStall {
    pub operation: u32,
    pub waited: u64,
    pub ticks: u64,
    pub slices: u64,
    /// Whether a processor owns the job and has not published it: a whole
    /// run, or a slice in progress or between slices. `ticks` and `slices`
    /// describe the last slice it gave back, so a whole run leaves them 0.
    pub running: bool,
    /// Jobs queued behind it.
    pub queued: usize,
    /// Whether the compile lock is held, by the running job or a stuck one.
    pub locked: bool,
}

/// The operation [`Served`] names for the kext's import of wired memory,
/// which no frontend operation is: past every protocol operation's code.
pub const IMPORT_OPERATION: u32 = 0xff01;
/// The operation [`Served`] names for an import of the same guest RAM as one
/// of the [`RECENT_IMPORTS`] before it, such as a surface's pages each time a
/// texture is made of them: what keeping an import for its pages would save.
pub const IMPORT_AGAIN_OPERATION: u32 = 0xff02;

/// How many imports [`IMPORT_AGAIN_OPERATION`] looks back over.
const RECENT_IMPORTS: usize = 64;

/// The latest imports' ranges, each as an FNV-1a hash of its addresses and
/// lengths, oldest overwritten first.
struct RecentImports {
    hashes: [u64; RECENT_IMPORTS],
    next: usize,
}

impl Default for RecentImports {
    fn default() -> Self {
        Self {
            hashes: [0; RECENT_IMPORTS],
            next: 0,
        }
    }
}

impl RecentImports {
    /// Notes an import of `ranges`: whether one of the latest named the
    /// same.
    fn again(&mut self, ranges: &[MemoryRange]) -> bool {
        let hash = ranges
            .iter()
            .flat_map(|range| [range.address, range.bytes])
            .flat_map(u64::to_le_bytes)
            .fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
                (hash ^ u64::from(byte)).wrapping_mul(0x100_0000_01b3)
            });
        let again = self.hashes.contains(&hash);
        self.hashes[self.next] = hash;
        self.next = (self.next + 1) % RECENT_IMPORTS;
        again
    }
}

/// The bytes of a library a `NewLibrary` call reads and digests at once,
/// before its turn; a run reads pieces until its budget
/// ([`SharedService::set_library_budget`]) is spent, at least one.
pub(super) const LIBRARY_PIECE_BYTES: usize = 1 << 20;

/// Libraries read in part at once; past this the oldest is dropped, and its
/// call, made again, starts over.
const STAGED: usize = 4;

/// A `NewLibrary` call's library read so far ([`SharedService::stage_library`]).
///
/// A library is first read only to digest it, a piece at a time through one
/// piece buffer, keeping no byte: the device shares the bytes of a library
/// it already holds by their digest, and every process loads the same
/// system libraries of hundreds of megabytes. Only when the turn finds the
/// device holds no library of that digest is the library read again into
/// `kept`, digested again as it is copied, so the kept bytes are what the
/// digest names even when the caller changed them between the reads.
struct Staging {
    connection: u64,
    record: u64,
    span: Span,
    /// The bytes read and digested so far.
    read: usize,
    digest: Sha256,
    /// The buffer each piece is read into while only digesting.
    piece: Vec<u8>,
    /// The bytes, once the turn asked for them.
    kept: Option<Vec<u8>>,
}

/// What reading the next piece of a call's library found.
enum Staged {
    /// The call reads no library, or reading it failed without a fault the
    /// frontend can repair: its turn serves it as it is.
    Not,
    /// More bytes remain: the call is answered `Pending`.
    Pending,
    /// Part of the span is not mapped: the call is answered `Unmapped`,
    /// and the frontend maps it and calls again, keeping what was read.
    Unmapped,
    /// Every byte was read: the turn takes them.
    Ready,
}

/// A lock for short bookkeeping, which spins.
struct Spin<T> {
    held: AtomicBool,
    value: UnsafeCell<T>,
}

// SAFETY: the flag gives one caller at a time the value, which may cross
// processors.
unsafe impl<T: Send> Sync for Spin<T> {}

impl<T> Spin<T> {
    fn new(value: T) -> Self {
        Self {
            held: AtomicBool::new(false),
            value: UnsafeCell::new(value),
        }
    }

    /// Runs `body` on the value under the lock, which counts as held
    /// ([`deferred::hold_lock`]): a job's body publishes what it made
    /// through one, and bodies allocate.
    fn with<R>(&self, body: impl FnOnce(&mut T) -> R) -> R {
        let _held = deferred::hold_lock();
        while self
            .held
            .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            core::hint::spin_loop();
        }
        // SAFETY: the flag gives one caller at a time the value.
        let result = body(unsafe { &mut *self.value.get() });
        self.held.store(false, Ordering::Release);
        result
    }
}

/// The newest submissions, as a ring of serial and submission tick.
struct Pending {
    submitted: u64,
    ring: [(u64, u64); PENDING],
    head: usize,
    len: usize,
}

/// More submissions than are in flight at once; older ones go uncounted.
const PENDING: usize = 64;

/// More connections than a device's gates open.
const POLLING: usize = 64;
/// A lost device or this serial must use the normal poll path.
const POLL_UNAVAILABLE: u64 = u64::MAX;
/// Where [`SharedService::waited`] keeps the generation: serials stay below.
const WAITED_GENERATION: u64 = 1 << 48;

/// The waiter's newest reading of the current timeline, if any.
fn waited_value(waited: &AtomicU64, timeline: &AtomicU64) -> Option<u64> {
    let waited = waited.load(Ordering::Acquire);
    let timeline = timeline.load(Ordering::Acquire);
    (waited >> 48 == timeline & 0xffff && waited & (WAITED_GENERATION - 1) != 0)
        .then_some(waited & (WAITED_GENERATION - 1))
}

/// A slice at or past this many ticks of `tsc_hz` is logged once per job
/// key, each time it is longer than that key's last logged slice: it names
/// work no slice point could split, for tuning where a slice ends.
const SLOW_SLICE_NANOS: u64 = 12_000_000;

/// The longest slice logged so far, by a hash of the job key.
static SLOW_SLICES: [AtomicU64; 64] = [const { AtomicU64::new(0) }; 64];

/// Logs a slice that ran `ticks` of the platform's clock, `ticks_hz` per
/// second, if it is longer than any logged for its job.
fn note_slow_slice(key: [u8; 32], ticks: u64, ticks_hz: u64) {
    if ticks_hz == 0 {
        return;
    }
    let nanos = ticks.saturating_mul(1_000_000_000) / ticks_hz;
    if nanos < SLOW_SLICE_NANOS {
        return;
    }
    let hash = u64::from_le_bytes(key[..8].try_into().unwrap());
    let at = (hash as usize) % SLOW_SLICES.len();
    let previous = SLOW_SLICES[at].load(Ordering::Relaxed);
    if nanos <= previous
        || SLOW_SLICES[at]
            .compare_exchange(previous, nanos, Ordering::Relaxed, Ordering::Relaxed)
            .is_err()
    {
        return;
    }
    let phase = crate::metal::device::pass_times::current_phase();
    let phase = phase.split(|&byte| byte == 0).next().unwrap_or(&[]);
    let phase = core::str::from_utf8(phase).unwrap_or("?");
    let entry = crate::metal::device::pass_times::entry_of(key).map(|name| {
        let bytes = name.split(|&byte| byte == 0).next().unwrap_or(&[]);
        alloc::string::String::from(core::str::from_utf8(bytes).unwrap_or("?"))
    });
    let line = match entry {
        Some(name) => format!(
            "STELA SLICE OVER {} ms key={:02x}{:02x}{:02x}{:02x} entry={name} phase={phase}\n",
            nanos / 1_000_000,
            key[0],
            key[1],
            key[2],
            key[3]
        ),
        None => format!(
            "STELA SLICE OVER {} ms key={:02x}{:02x}{:02x}{:02x} phase={phase}\n",
            nanos / 1_000_000,
            key[0],
            key[1],
            key[2],
            key[3]
        ),
    };
    #[cfg(all(feature = "metal-linked", target_os = "uefi"))]
    {
        unsafe extern "C" {
            fn stela_libc_log(text: *const u8, size: usize);
        }
        // SAFETY: `line` lives through the call, which only writes its bytes.
        unsafe { stela_libc_log(line.as_ptr(), line.len()) };
    }
    #[cfg(not(all(feature = "metal-linked", target_os = "uefi")))]
    {
        let _ = line;
    }
}

/// What the platform does for the shared service.
#[derive(Clone, Copy)]
pub struct ServiceHost {
    /// Waits a moment for the turn's holder, in a wait with no bound: it may
    /// do the platform's work the holder waits for, however long that takes.
    pub relax: fn(),
    /// Waits a moment for the turn's holder, in a wait the wait bound ends
    /// ([`SharedService::set_wait_bound`]): it does nothing that can outlast
    /// the bound, and answers false when the wait should end at once, as the
    /// holder waits for work only this processor does once it stops waiting.
    pub relax_within: fn() -> bool,
    /// What `run` takes first: this service's stack.
    pub stack: u64,
    /// Calls its argument on a stack a compile fits on. Only a turn's holder
    /// comes here.
    pub run: fn(u64, &mut dyn FnMut()),
    /// Told why the service refused a guest's call.
    pub report: fn(&str),
    /// Told once when a standalone turn (an interrupt's completion look)
    /// found the device lost; served calls report it in `Served::lost`.
    pub loss: fn(),
    /// Told of each call's start and end, so a boot that stops mid-call
    /// names the operation it was in.
    pub trace: fn(&str),
    /// Whether `trace` records anything: while false, `serve` does not
    /// read the call or format its trace lines for it.
    pub trace_enabled: bool,
    /// Told what a guest's call made, such as a render pipeline's stages and
    /// vertex fetch.
    pub note: fn(&str),
    /// The platform's tick counter, which times [`Served`].
    pub ticks: fn() -> u64,
    /// Told of each guest call the gate served.
    pub served: fn(Served),
    /// Asks the platform to call [`SharedService::interrupted`] again soon,
    /// outside this turn: a turn held the service when the GPU interrupted.
    pub wake: fn(),
    /// Told what the kext found of the Metal plugin, which the platform's
    /// boot decides on: the plugin is the boot's.
    pub bundle: fn(BundleReport),
    /// Told that a call answered `Pending` waits for a job no processor has
    /// started: when it parks on the job, and each time it is made again
    /// while the job stays queued. The platform may call an idle processor
    /// to start it ([`SharedService::run_job`]) rather than leave it to the
    /// next one that looks.
    pub job_waiting: fn(),
}

/// Logs a call's return even when the caller leaves early: a boot that
/// stops with an `IN` and no `OUT` names the call it was in.
struct CallTrace {
    trace: fn(&str),
    line: String,
}

impl Drop for CallTrace {
    fn drop(&mut self) {
        (self.trace)(&self.line);
    }
}

/// A guest call the gate served, in the platform's ticks: the PE that rang
/// for it runs no guest code from the doorbell until the call returns.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Served {
    /// The call's operation code, zero when its record was out of reach.
    pub operation: u32,
    pub status: Status,
    /// Waiting for the turn another call held.
    pub waited: u64,
    /// Holding the turn, the look at completed work after the call included.
    pub held: u64,
    /// The serials of the last command buffer submitted and the last seen
    /// complete after the call, when it held the service.
    pub progress: Option<(u64, u64)>,
    /// Where the call's time went, for the operations timed by phase.
    pub phases: Option<CallPhases>,
    /// Compiling outside the lock for the call, which its other calls'
    /// turns were served meanwhile, and how many compilations that was:
    /// now always zero and one per call answered `Pending`, as the platform
    /// runs the jobs ([`SharedService::take_job_report`]).
    pub compiled: u64,
    pub deferrals: u32,
    /// The longest one of the call's waits for a turn.
    pub longest_wait: u64,
    /// Answered `Pending` once its wait for the turn passed the bound
    /// ([`SharedService::set_wait_bound`]).
    pub gave_up: bool,
    /// A device loss (not a stale connection's refusal) since the last
    /// served call: the platform's trusted crash-stop signal.
    pub lost: bool,
}

// SAFETY: the lock gives one PE at a time the service, which `Send` lets move
// between them; jobs are `Send` and their list is behind its own lock.
unsafe impl<B: Backend + Send, C: Compiler + Send> Sync for SharedService<B, C> {}
// SAFETY: every field is, given the bounds.
unsafe impl<B: Backend + Send, C: Compiler + Send> Send for SharedService<B, C> {}

/// Pieces of outside work one upkeep does at most ([`SharedService::upkeep`]).
pub(super) const UPKEEP_PIECES: usize = 16;

/// A turn at the service.
/// The service held, and whether a look in this turn found work completed.
pub(super) struct Turn<'a, B: Backend, C: Compiler>(&'a SharedService<B, C>, bool);

impl<B: Backend, C: Compiler> Deref for Turn<'_, B, C> {
    type Target = Service<B, C>;

    fn deref(&self) -> &Self::Target {
        // SAFETY: this turn holds the lock.
        unsafe { &*self.0.service.get() }
    }
}

impl<B: Backend, C: Compiler> DerefMut for Turn<'_, B, C> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        // SAFETY: this turn holds the lock.
        unsafe { &mut *self.0.service.get() }
    }
}

impl<B: Backend, C: Compiler> Turn<'_, B, C> {
    /// Asks the device what completed for the interrupt that raised `stale`.
    /// The turn's drop publishes what it found.
    fn look(&mut self) {
        self.0.stale.store(false, Ordering::SeqCst);
        let mut completed = false;
        // The waiter read the timeline as it woke, in Linux: its value spares
        // the driver query, a host kernel call that waits for the boot
        // processor. A value that shows nothing new still asks the driver,
        // which notices a loss.
        let waited = waited_value(&self.0.waited, &self.0.timeline);
        // The marker may show more, with no Linux work behind it.
        let waited = match (waited, self.0.marker_value()) {
            (Some(waited), Some(marked)) => Some(waited.max(marked)),
            (waited, marked) => waited.or(marked),
        };
        // The platform's processor waits for its look: what completed work
        // released is destroyed within the budget, and the rest is left for
        // the next look, which the drop asks for, or a call.
        let budget = self.0.look_budget.load(Ordering::Acquire);
        self.device().bound_destruction(budget);
        // Polling enters Vulkan too. An interrupt can take this path without
        // a guest call's stack switch around it.
        (self.0.host.run)(self.0.host.stack, &mut || {
            completed = match waited {
                Some(value) => (**self).signaled_reached(value),
                None => (**self).signaled(),
            }
        });
        let device = self.device();
        device.unbound_destruction();
        if device.destruction_left() {
            self.0.stale.store(true, Ordering::SeqCst);
        }
        self.1 |= completed;
    }
}

impl<B: Backend, C: Compiler> Turn<'_, B, C> {
    /// Looks at the device when a waiter published past what it last saw,
    /// so the call's answers agree with the completion the guest was told.
    ///
    /// The published serial is the waiter's reading of the timeline (or a
    /// turn's, which never passes it), and nothing is held while one is
    /// published, so the device takes it as the timeline's value instead of
    /// asking the driver: on a guest PE that query is a host kernel call the
    /// boot CPU serves while the PE spins.
    fn catch_up(&mut self) {
        let shown = self.0.reached.load(Ordering::Acquire);
        let device = self.device();
        if shown != POLL_UNAVAILABLE && !device.is_lost() && shown > device.completed_serial() {
            // An interrupt's look stays the platform's (`stale`): it may have
            // seen past what was published.
            let mut completed = false;
            (self.0.host.run)(self.0.host.stack, &mut || {
                completed = (**self).signaled_reached(shown);
            });
            self.1 |= completed;
        }
    }

    /// Notes when submissions through `submitted` were made and how long
    /// those through `reached` took to be seen complete.
    fn time_submissions(&self, submitted: u64, reached: u64) {
        // SAFETY: this turn holds the lock, which owns `pending`.
        let pending = unsafe { &mut *self.0.pending.get() };
        let due = pending.len != 0 && pending.ring[pending.head].0 <= reached;
        if pending.submitted >= submitted && !due {
            return;
        }
        let now = (self.0.host.ticks)();
        while pending.submitted < submitted {
            pending.submitted += 1;
            let at = (pending.head + pending.len) % PENDING;
            pending.ring[at] = (pending.submitted, now);
            if pending.len == PENDING {
                pending.head = (pending.head + 1) % PENDING;
            } else {
                pending.len += 1;
            }
        }
        while pending.len != 0 && pending.ring[pending.head].0 <= reached {
            let (serial, at) = pending.ring[pending.head];
            // Seen when a waiter published it, if one did first.
            let (published, when) = &self.0.early[serial as usize % PENDING];
            let seen = if published.load(Ordering::Acquire) == serial {
                when.load(Ordering::Relaxed).min(now)
            } else {
                now
            };
            let took = seen.wrapping_sub(at);
            pending.head = (pending.head + 1) % PENDING;
            pending.len -= 1;
            self.0.latency[0].fetch_add(1, Ordering::Relaxed);
            self.0.latency[1].fetch_add(took, Ordering::Relaxed);
            self.0.latency[2].fetch_max(took, Ordering::Relaxed);
        }
    }
}

impl<B: Backend, C: Compiler> Drop for Turn<'_, B, C> {
    fn drop(&mut self) {
        // A lost device answers without entering the driver.
        let mut completed = self.1;
        if self.device().is_lost() {
            (self.0.host.run)(self.0.host.stack, &mut || completed |= (**self).signaled());
        }
        let refusing = self.0.refusals.load(Ordering::Acquire) != 0;
        // Only a look sends work the kernel driver never saw again, and no
        // waiter asks for one while it is held: ask for it here, or a still
        // picture would stay until another call came.
        if !self.device().is_lost() && self.device().unsent() {
            self.0.stale.store(true, Ordering::SeqCst);
        }
        let device = self.device();
        let submitted = device.submitted_serial();
        let serial = device.completed_serial();
        let word = device.completion_word();
        // While some connection's work is held or completes on the late
        // timeline, completion differs by connection: the service answers
        // each poll, and no waiter publishes the timeline's value.
        let lost = device.is_lost();
        let reached = if lost || device.holds() || refusing {
            POLL_UNAVAILABLE
        } else {
            serial
        };
        self.time_submissions(submitted, if lost { reached } else { serial });
        self.0.submitted.store(submitted, Ordering::Release);
        // The marker of a live device, for readers outside the turn; a lost
        // device's is cleared before anything can replace the device.
        match word {
            Some(word) => self.0.marker.store(word.as_ptr(), Ordering::SeqCst),
            None => self.0.forget_marker(),
        }
        // Publish one snapshot before making the completion observable. A
        // waiter may have published past what this holder saw; a lost device
        // answers no poll, and its replacement starts again.
        let shown = self.0.reached.load(Ordering::Acquire);
        if reached == POLL_UNAVAILABLE || shown == POLL_UNAVAILABLE || shown > submitted {
            self.0.reached.store(reached, Ordering::Release);
        } else {
            self.0.reached.fetch_max(reached, Ordering::AcqRel);
        }
        if completed || self.retiring() {
            self.0.completed.store(true, Ordering::Release);
        }
        // A standalone turn (an interrupt's completion look) has no served
        // call to carry the loss: publish it after the lock goes, as a
        // served call's `Served::lost` does.
        let lost = core::mem::take(&mut self.loss_event);
        self.0.locked.store(false, Ordering::SeqCst);
        if lost {
            (self.0.host.loss)();
        }
        // An interrupt this turn kept from looking is the platform's to look
        // at again: a guest call's processor would wait for the boot
        // processor to answer the query on its behalf.
        if self.0.stale.load(Ordering::SeqCst) {
            (self.0.host.wake)();
        }
    }
}

impl<B: Backend, C: Compiler> SharedService<B, C> {
    /// The newest serial the device's completion marker shows, read from
    /// the host's view of the word the GPU writes after each submission
    /// ([`crate::metal::device::Device::completion_word`]): no driver call,
    /// no interrupt, no Linux work, from any processor. Its 32 bits are
    /// widened against the newest serial submitted.
    pub(super) fn marker_value(&self) -> Option<u64> {
        self.marker_readers.fetch_add(1, Ordering::SeqCst);
        let word = self.marker.load(Ordering::SeqCst);
        // SAFETY: a turn clears the pointer and waits for its readers before
        // the device that owns the word can go (`forget_marker`).
        let low = (!word.is_null()).then(|| unsafe { (*word).load(Ordering::Acquire) });
        self.marker_readers.fetch_sub(1, Ordering::SeqCst);
        let submitted = self.submitted.load(Ordering::Acquire);
        let value = (submitted & !0xffff_ffff) | u64::from(low?);
        Some(if value > submitted {
            value.checked_sub(1 << 32)?
        } else {
            value
        })
    }

    /// Clears the marker for readers and waits for those reading it.
    fn forget_marker(&self) {
        if self
            .marker
            .swap(core::ptr::null_mut(), Ordering::SeqCst)
            .is_null()
        {
            return;
        }
        while self.marker_readers.load(Ordering::SeqCst) != 0 {
            core::hint::spin_loop();
        }
    }
}

impl<B: Backend, C: Compiler + 'static> SharedService<B, C> {
    pub fn new(mut service: Service<B, C>, host: ServiceHost) -> Self {
        service.trace = host.trace;
        service.device().set_clock(host.ticks);
        // Completion needs no invalidation when every host-visible memory
        // type is coherent.
        let publishable = service
            .device()
            .backend()
            .physical_device()
            .memory
            .types
            .iter()
            .all(|kind| {
                !kind.properties.contains(MemoryProperties::HOST_VISIBLE)
                    || kind.properties.contains(MemoryProperties::HOST_COHERENT)
            });
        // The AIR compiler keeps what it reflects and compiles for the boot,
        // and defers its compilations once the platform runs jobs.
        let compile_lock = air(service.device().compiler_mut()).map(|compiler| {
            keep_compilations(compiler);
            compiler.compile_lock(host.relax)
        });
        // Refused submissions not yet answered, which keep polls from the
        // published serial.
        let refusals = Arc::new(AtomicU32::new(0));
        service.device().count_failures(&refusals);
        // A device reopened after a loss keeps the compilations too, under
        // the lock the jobs hold, and counts its own refusals from none.
        let lock = compile_lock.clone();
        let relax = host.relax;
        let counted = refusals.clone();
        // Texture reads copy out of host memory outside the turn; none
        // outlives the lost device's memory.
        service.reads_back = true;
        let read_backs = ReadBacks::new();
        let generation = read_backs.generation.clone();
        service.prepare_reopened(Box::new(move |device| {
            generation.end();
            device.count_failures(&counted);
            if let Some(lock) = &lock
                && let Some(compiler) = air(device.compiler_mut())
            {
                keep_compilations(compiler);
                compiler.share_compile_lock(lock.clone(), relax);
            }
        }));
        Self {
            service: UnsafeCell::new(service),
            locked: AtomicBool::new(false),
            stale: AtomicBool::new(false),
            completed: AtomicBool::new(false),
            reached: AtomicU64::new(0),
            polling: [const { AtomicU64::new(0) }; POLLING],
            pending: UnsafeCell::new(Pending {
                submitted: 0,
                ring: [(0, 0); PENDING],
                head: 0,
                len: 0,
            }),
            latency: [const { AtomicU64::new(0) }; 3],
            timeline: AtomicU64::new(0),
            submitted: AtomicU64::new(0),
            waited: AtomicU64::new(0),
            publishable: AtomicBool::new(publishable),
            early: [const { (AtomicU64::new(0), AtomicU64::new(0)) }; PENDING],
            compile_stack: AtomicU64::new(0),
            aside_stacks: [const { AtomicU64::new(0) }; 2],
            aside_after: AtomicU64::new(0),
            background_after: AtomicU64::new(0),
            shorts: Spin::new(Shorts::default()),
            memory_retry: AtomicU64::new(0),
            memory_stuck: AtomicU64::new(0),
            slicing: AtomicU32::new(0),
            slicer: AtomicUsize::new(0),
            waited_calls: AtomicU64::new(0),
            wait_bound: AtomicU64::new(0),
            job_lock: JobLock {
                lock: compile_lock.unwrap_or_default(),
                relax: host.relax,
            },
            jobs: Spin::new(Jobs::default()),
            staging: Spin::new(Vec::new()),
            library_budget: AtomicU64::new(0),
            library_piece: AtomicUsize::new(LIBRARY_PIECE_BYTES),
            imported: Spin::new(RecentImports::default()),
            outside_stack: AtomicU64::new(0),
            outside_locked: AtomicBool::new(false),
            outside_seen: Spin::new(None),
            marker: AtomicPtr::new(core::ptr::null_mut()),
            marker_readers: AtomicU32::new(0),
            upkeep_asked: AtomicBool::new(false),
            look_budget: AtomicU64::new(0),
            refusals,
            read_backs,
            host,
        }
    }

    /// Defers the compilations no cache holds to jobs, which the platform
    /// runs on `stack`, a stack as deep as the service's own, by
    /// [`Self::run_job`].
    pub fn set_compile_stack(&self, stack: u64) {
        self.compile_stack.store(stack, Ordering::Release);
    }

    /// Sets a pipeline creation that ran `after` ticks in its slices aside
    /// while another job waits, keeping `stack`, a second compile stack, for
    /// the queue's jobs ([`deferred::sets_aside`]). With a third stack, given
    /// by a second call, another is set aside while one is, for jobs
    /// calls cannot go on without ([`Jobs::startable`]). Before it, jobs ran one
    /// at a time to their end, the queue waiting behind a compile of 45 s.
    pub fn set_aside_stack(&self, stack: u64, after: u64) {
        self.aside_after.store(after, Ordering::Release);
        if let Some(free) = self
            .aside_stacks
            .iter()
            .find(|stack| stack.load(Ordering::Acquire) == 0)
        {
            free.store(stack, Ordering::Release);
        }
    }

    /// Runs a parked render pipeline creation or commit again once its
    /// process has waited `ticks` for jobs ([`deferred::Waited`]), letting
    /// it go on without what the job makes ([`deferred::COMPILING`]); zero
    /// waits for the job.
    pub fn set_background_after(&self, ticks: u64) {
        self.background_after.store(ticks, Ordering::Release);
    }

    /// Has a call that finds no memory while the GPU has work in flight
    /// wait for that work outside its turn: it is answered `Pending` and
    /// made again as command buffers finish, or every `retry` ticks, until
    /// all that were in flight at its first try are done. It fails before
    /// that only once none finished for `stuck` ticks, as when the work
    /// waits for something this very call holds up. Zero `stuck`, or no
    /// compile stack, leaves the device's own short wait.
    pub fn set_memory_wait(&self, retry: u64, stuck: u64) {
        self.memory_retry.store(retry, Ordering::Release);
        self.memory_stuck.store(stuck, Ordering::Release);
    }

    /// Answers the call at `record` `Pending` without a turn while it waits
    /// for memory and no command buffer finished since its last try.
    fn still_short(
        &self,
        connection: NonZeroU64,
        record: u64,
        caller: &mut dyn CallerMemory,
    ) -> Option<u32> {
        if self.shorts.with(|shorts| shorts.calls.is_empty()) {
            return None;
        }
        let call = read_call(record, caller)?;
        let short = self.shorts.with(|shorts| {
            let mut calls = shorts.calls.iter();
            calls
                .find(|short| short.is(connection, record, &call))
                .copied()
        })?;
        self.publish_marker();
        let reached = self.reached.load(Ordering::Acquire);
        let finished = reached != POLL_UNAVAILABLE && reached > short.completed;
        let since = (self.host.ticks)().wrapping_sub(short.tried);
        if finished || since >= self.memory_retry.load(Ordering::Acquire) {
            return None;
        }
        answer_pending(record, call, caller).ok()?;
        Some(call.operation)
    }

    /// Whether `call`, run now with `completed` the newest serial complete,
    /// may wait for memory (again).
    fn may_wait_for_memory(
        &self,
        connection: NonZeroU64,
        record: u64,
        call: &GateCall,
        completed: u64,
    ) -> bool {
        let stuck = self.memory_stuck.load(Ordering::Acquire);
        if stuck == 0 {
            return false;
        }
        self.shorts.with(|shorts| {
            let Some(at) = shorts
                .calls
                .iter()
                .position(|short| short.is(connection, record, call))
            else {
                return true;
            };
            let now = (self.host.ticks)();
            let short = &mut shorts.calls[at];
            // One its thread gave up, whose record a new call uses now, or
            // one of a device since replaced.
            if now.wrapping_sub(short.tried) >= stuck || completed < short.completed {
                shorts.calls.remove(at);
                return true;
            }
            if completed > short.completed {
                short.completed = completed;
                short.progressed = now;
            }
            completed < short.until && now.wrapping_sub(short.progressed) < stuck
        })
    }

    /// Keeps `call`, just answered `Pending` for want of memory: which wait
    /// of the boot it is, when this was its first try.
    fn keep_short(
        &self,
        connection: NonZeroU64,
        record: u64,
        call: &GateCall,
        (submitted, completed): (u64, u64),
    ) -> Option<u64> {
        let now = (self.host.ticks)();
        self.shorts.with(|shorts| {
            if let Some(short) = shorts
                .calls
                .iter_mut()
                .find(|short| short.is(connection, record, call))
            {
                if completed > short.completed {
                    short.completed = completed;
                    short.progressed = now;
                }
                short.tried = now;
                short.tries += 1;
                return None;
            }
            // A record holds one call at a time.
            shorts
                .calls
                .retain(|short| (short.connection, short.record) != (connection.get(), record));
            if shorts.calls.len() == SHORT {
                shorts.calls.pop_front();
            }
            shorts.count += 1;
            shorts.calls.push_back(Short {
                connection: connection.get(),
                record,
                operation: call.operation,
                request: call.request.address,
                until: submitted,
                from: completed,
                completed,
                tried: now,
                progressed: now,
                tries: 1,
                count: shorts.count,
            });
            Some(shorts.count)
        })
    }

    /// Forgets the wait for memory of a call that ended with `status`: a
    /// note of how it went, for the waits whose start was noted.
    fn end_short(
        &self,
        connection: NonZeroU64,
        record: u64,
        call: &GateCall,
        status: Status,
        completed: u64,
    ) -> Option<alloc::string::String> {
        let short = self.shorts.with(|shorts| {
            let at = shorts
                .calls
                .iter()
                .position(|short| short.is(connection, record, call))?;
            shorts.calls.remove(at)
        })?;
        short.count.is_power_of_two().then(|| {
            alloc::format!(
                "OUT OF MEMORY WAIT {} ended: operation {:#x} {} once the GPU finished {} command \
                 buffers, after {} tries",
                short.count,
                short.operation,
                if status == Status::Ok {
                    "was served"
                } else {
                    "failed"
                },
                completed.saturating_sub(short.from),
                short.tries,
            )
        })
    }

    /// The top of the stack this service's turns run on.
    pub fn stack(&self) -> u64 {
        self.host.stack
    }

    /// The platform withdrew a host call of the call this service serves
    /// now on this processor, as no task took it in time: whether that call
    /// will be made again if it fails ([`CompileLock::defer_for_wait`]),
    /// rather than failing for a wait.
    pub fn defer_for_wait(&self) -> bool {
        self.job_lock.lock.defer_for_wait()
    }

    /// Whether [`Self::defer_for_wait`] would have the call served now made
    /// again, asked without marking a withdrawal.
    pub fn may_defer_for_wait(&self) -> bool {
        self.job_lock.lock.may_defer()
    }

    /// Runs jobs in slices that `slicer` starts on the compile stack
    /// ([`Self::run_job`]), instead of whole.
    pub fn set_job_slicer(&self, slicer: Slicer) {
        self.slicer.store(slicer as usize, Ordering::Release);
    }

    fn slicer(&self) -> Option<Slicer> {
        match self.slicer.load(Ordering::Acquire) {
            0 => None,
            // SAFETY: only `set_job_slicer` stores a nonzero value, a `Slicer`.
            address => Some(unsafe { core::mem::transmute::<usize, Slicer>(address) }),
        }
    }

    /// Bounds a frontend call's wait for the turn to `ticks`: a call that
    /// waited so long ran nothing, so it is answered `Pending` and the
    /// frontend makes it again with its processor back in the guest, which
    /// takes no interrupt while it waits here.
    pub fn set_wait_bound(&self, ticks: u64) {
        self.wait_bound.store(ticks, Ordering::Release);
    }

    /// Runs imports' driver work outside the turn on `stack`, a stack as
    /// deep as the service's own ([`crate::metal::vulkan::backend::Outside`]).
    pub fn set_outside_stack(&self, stack: u64) {
        self.outside_stack.store(stack, Ordering::Release);
    }

    /// Runs `body` on the outside stack under the outside lock, holding no
    /// turn. Waiting for the lock relaxes, as a wait for the turn does.
    fn outside<R>(&self, stack: u64, body: impl FnOnce() -> R) -> R {
        while self
            .outside_locked
            .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            (self.host.relax)();
        }
        let (mut body, mut result) = (Some(body), None);
        (self.host.run)(stack, &mut || {
            result = body.take().map(|body| body());
        });
        self.outside_locked.store(false, Ordering::Release);
        result.expect("the platform runs what it is given")
    }

    /// Runs the frees a frontend call's turn let go of, unless another
    /// caller holds the outside lock: a frontend call waits for nothing
    /// but its bounded turn, and the frees wait for the next call (the
    /// backend frees in its turn past its queue's bound).
    fn try_outside_frees(&self, outside: &dyn Outside, stack: u64) {
        if self
            .outside_locked
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            return;
        }
        (self.host.run)(stack, &mut || {
            outside.run_frees();
        });
        self.outside_locked.store(false, Ordering::Release);
    }

    /// The backend's outside work and stack, for after this turn; tells
    /// the backend a service runs it, and keeps it for the platform's
    /// upkeep.
    fn after_turn(&self, turn: &mut Turn<'_, B, C>) -> Option<(Arc<dyn Outside>, u64)> {
        let stack = self.outside_stack.load(Ordering::Acquire);
        if stack == 0 {
            return None;
        }
        let outside = turn.device().outside()?;
        outside.enable();
        self.outside_seen.with(|seen| {
            let same = seen
                .as_ref()
                .is_some_and(|seen| core::ptr::addr_eq(Arc::as_ptr(seen), Arc::as_ptr(&outside)));
            if !same {
                *seen = Some(outside.clone());
            }
        });
        Some((outside, stack))
    }

    /// Asks the platform for an upkeep ([`Self::upkeep`]) when the outside
    /// work has some and none was asked for yet.
    fn ask_upkeep(&self, outside: &dyn Outside) {
        if outside.upkeep_due() && !self.upkeep_asked.swap(true, Ordering::AcqRel) {
            (self.host.wake)();
        }
    }

    /// Bounds what the platform's look ([`Self::interrupted`]) does on its
    /// processor, whose guest waits meanwhile, to about `ticks` per part:
    /// the destruction of released objects its retirement frees (the rest
    /// waits for the next look or call) and its upkeep ([`Self::upkeep`]).
    /// Zero bounds the upkeep by its count of pieces alone and leaves the
    /// destruction unbounded.
    pub fn set_look_budget(&self, ticks: u64) {
        self.look_budget.store(ticks, Ordering::Release);
    }

    /// The backend's work after its turns ([`Outside::upkeep`]): frees,
    /// destruction of released semaphores and semaphores made ahead, which
    /// the platform runs where a host kernel call costs least, on the
    /// outside stack and holding no turn. Bounded by [`UPKEEP_PIECES`] and
    /// the budget; what is left asks for the next. Nothing when another
    /// caller holds the outside lock: it asks again once it leaves.
    /// Answers the pieces done.
    pub fn upkeep(&self) -> usize {
        let stack = self.outside_stack.load(Ordering::Acquire);
        let Some(outside) = self.outside_seen.with(|seen| seen.clone()) else {
            return 0;
        };
        if stack == 0 || !outside.upkeep_due() {
            self.upkeep_asked.store(false, Ordering::Release);
            return 0;
        }
        let locked =
            self.outside_locked
                .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed);
        self.upkeep_asked.store(false, Ordering::Release);
        if locked.is_err() {
            return 0;
        }
        let (budget, began) = (
            self.look_budget.load(Ordering::Acquire),
            (self.host.ticks)(),
        );
        let mut done = 0;
        let mut pieces = 0;
        (self.host.run)(stack, &mut || {
            done = outside.upkeep(&mut || {
                pieces += 1;
                pieces <= UPKEEP_PIECES
                    && (budget == 0 || (self.host.ticks)().wrapping_sub(began) < budget)
            });
        });
        self.outside_locked.store(false, Ordering::Release);
        // A piece that cannot be done (a semaphore the driver refuses) asks
        // for no upkeep after it: the turns then make their own.
        if done != 0 {
            self.ask_upkeep(&*outside);
        }
        done
    }

    /// Runs deferred jobs a step: the platform calls it where long host
    /// work is allowed, between guest slices and never inside a guest's
    /// call. With a [`Slicer`], it resumes the job that ran a slice once
    /// `resume_after` ticks passed since that slice, else starts the oldest
    /// job that waited `older_than` ticks, for one slice; without one, it
    /// runs the oldest job whole. None when it ran nothing.
    pub fn run_job(&self, older_than: u64, resume_after: u64) -> Option<JobSlice> {
        self.run_job_at(older_than, resume_after, 0)
    }

    /// [`Self::run_job`], with the platform's clock frequency for the
    /// diagnostics that name a slice no slice point could split; zero turns
    /// them off.
    pub fn run_job_at(
        &self,
        older_than: u64,
        resume_after: u64,
        ticks_hz: u64,
    ) -> Option<JobSlice> {
        let stack = self.compile_stack.load(Ordering::Acquire);
        if stack == 0 {
            return None;
        }
        match self.slicer() {
            Some(slicer) => self.run_slice(stack, slicer, older_than, resume_after, ticks_hz),
            None => self.run_whole(stack, older_than),
        }
    }

    /// Takes the oldest job that waited `older_than` ticks at `now`, and
    /// marks it running.
    fn take_job(&self, now: u64, older_than: u64) -> Option<(Job, u64)> {
        self.jobs.with(|jobs| {
            let at = jobs.startable()?;
            let &(_, queued) = jobs.queued.get(at)?;
            if now.wrapping_sub(queued) < older_than {
                return None;
            }
            let (job, queued) = jobs.queued.remove(at)?;
            jobs.running = Some(job.key);
            Some((job, queued))
        })
    }

    /// Publishes what a job made, which ran `ticks` in `slices` steps after
    /// waiting `waited`: only then may another processor take the next job,
    /// which the caller's hold of the compile lock keeps from it. One of
    /// `lane` [`Lane::Aside`] was set aside, holding no lock.
    fn publish_done(&self, done: Option<Done>, ticks: u64, slices: u64, waited: u64, lane: Lane) {
        self.jobs.with(|jobs| {
            match lane {
                Lane::Foreground => jobs.running = None,
                Lane::Aside(ended) => jobs.aside_keys.retain(|&key| key != ended),
            }
            jobs.done.extend(done);
            let report = &mut jobs.report;
            report.ran += 1;
            report.ticks += ticks;
            report.longest = report.longest.max(ticks);
            report.slices += slices;
            report.longest_queued = report.longest_queued.max(waited);
            report.queued += waited;
        });
    }

    fn run_whole(&self, stack: u64, older_than: u64) -> Option<JobSlice> {
        let held = self.job_lock.lock.try_hold()?;
        let now = (self.host.ticks)();
        let (job, queued) = self.take_job(now, older_than)?;
        let mut job = Some(job);
        let mut done = None;
        (self.host.run)(stack, &mut || {
            done = job.take().map(|job| job.run(&held));
        });
        let ran = (self.host.ticks)().wrapping_sub(now);
        self.jobs.with(|jobs| {
            jobs.report.longest_slice = jobs.report.longest_slice.max(ran);
        });
        self.publish_done(done, ran, 1, now.wrapping_sub(queued), Lane::Foreground);
        drop(held);
        Some(JobSlice {
            started: true,
            finished: true,
            ticks: ran,
            aside: false,
            set_aside: false,
        })
    }

    fn run_slice(
        &self,
        stack: u64,
        slicer: Slicer,
        older_than: u64,
        resume_after: u64,
        ticks_hz: u64,
    ) -> Option<JobSlice> {
        // Up to SLICES slices at once: one of the queue's and one set aside.
        let mut running = self.slicing.load(Ordering::Acquire);
        loop {
            if running >= SLICES {
                return None;
            }
            match self.slicing.compare_exchange_weak(
                running,
                running + 1,
                Ordering::Acquire,
                Ordering::Relaxed,
            ) {
                Ok(_) => break,
                Err(now) => running = now,
            }
        }
        let slice = self.run_lanes(stack, slicer, older_than, resume_after, ticks_hz);
        self.slicing.fetch_sub(1, Ordering::Release);
        slice
    }

    /// [`Self::run_slice`]'s slice, which [`deferred::pick`] picks.
    fn run_lanes(
        &self,
        stack: u64,
        slicer: Slicer,
        older_than: u64,
        resume_after: u64,
        ticks_hz: u64,
    ) -> Option<JobSlice> {
        let now = (self.host.ticks)();
        let (resumed, aside_due) = self.jobs.with(|jobs| {
            let due = |active: &Active| now.wrapping_sub(active.last) >= resume_after;
            let free = |stack: u64| !jobs.stacks_running.contains(&stack);
            // The first set-aside job due on a stack of its own.
            let aside_at = jobs
                .aside
                .iter()
                .position(|aside| due(aside) && free(aside.stack));
            let lanes = Lanes {
                foreground: jobs
                    .active
                    .as_ref()
                    .filter(|active| free(active.stack))
                    .map(due),
                queued: jobs
                    .startable()
                    .is_some_and(|at| now.wrapping_sub(jobs.queued[at].1) >= older_than),
                aside: aside_at.map(|at| due(&jobs.aside[at])),
                since_aside: jobs.since_aside,
                foreground_busy: jobs.foreground_running != 0,
                aside_busy: jobs.aside_running != 0,
            };
            let taken = match deferred::pick(lanes) {
                Pick::Foreground => jobs.active.take().map(|active| (active, Lane::Foreground)),
                Pick::Aside => aside_at.and_then(|at| jobs.aside.remove(at)).map(|aside| {
                    let lane = Lane::Aside(aside.key);
                    (aside, lane)
                }),
                Pick::Start => None,
                Pick::Nothing => return None,
            };
            // The stack is this slice's from here to its end, and its lane
            // counts as running from this selection: another runner picking
            // meanwhile sees it busy.
            if let Some((active, lane)) = &taken {
                jobs.stacks_running.push(active.stack);
                match lane {
                    Lane::Aside(_) => jobs.aside_running += 1,
                    Lane::Foreground => jobs.foreground_running += 1,
                }
            }
            Some((taken, lanes.aside == Some(true)))
        })?;
        let (mut active, lane, started) = match resumed {
            Some((active, lane)) => (active, lane, false),
            None => match self.start_job(stack, slicer, now, older_than) {
                Some(active) => {
                    // The job lock handed this job to this runner alone.
                    self.jobs.with(|jobs| jobs.foreground_running += 1);
                    (active, Lane::Foreground, true)
                }
                // The compile lock is another's, as one destroying what jobs
                // use holds it while it waits for the job set aside.
                None if aside_due => {
                    let aside = self.jobs.with(|jobs| {
                        if jobs.aside_running != 0 {
                            return None;
                        }
                        let at = jobs
                            .aside
                            .iter()
                            .position(|aside| !jobs.stacks_running.contains(&aside.stack))?;
                        let aside = jobs.aside.remove(at)?;
                        jobs.stacks_running.push(aside.stack);
                        jobs.aside_running += 1;
                        Some(aside)
                    })?;
                    let lane = Lane::Aside(aside.key);
                    (aside, lane, false)
                }
                None => return None,
            },
        };
        let aside_now = lane != Lane::Foreground;
        self.jobs.with(|jobs| {
            jobs.executing
                .push((active.key, active.ticks, active.slices, active.queued));
        });
        let began = (self.host.ticks)();
        let finished = active.sliced.resume();
        let ended = (self.host.ticks)();
        let ran = ended.wrapping_sub(began);
        note_slow_slice(active.key, ran, ticks_hz);
        self.jobs.with(|jobs| {
            if let Some(at) = jobs
                .executing
                .iter()
                .position(|(key, ..)| *key == active.key)
            {
                jobs.executing.remove(at);
            }
            if aside_now {
                jobs.aside_running = jobs.aside_running.saturating_sub(1);
            } else {
                jobs.foreground_running = jobs.foreground_running.saturating_sub(1);
            }
        });
        active.ticks += ran;
        active.slices += 1;
        active.last = ended;
        self.jobs.with(|jobs| {
            jobs.report.longest_slice = jobs.report.longest_slice.max(ran);
            match lane {
                Lane::Aside(_) => {
                    jobs.report.aside_slices += 1;
                    jobs.since_aside = 0;
                }
                Lane::Foreground => jobs.since_aside = jobs.since_aside.saturating_add(1),
            }
        });
        let mut set_aside = false;
        // The stack stays this job's until it is stored again, or ended:
        // another job must not take it while this one still resumes on it.
        let release_stack = |stack: u64| {
            self.jobs.with(|jobs| {
                if let Some(at) = jobs.stacks_running.iter().position(|&s| s == stack) {
                    jobs.stacks_running.remove(at);
                }
            });
        };
        if finished {
            let stack = active.stack;
            let done = active.made.with(Option::take);
            self.publish_done(done, active.ticks, active.slices, active.waited, lane);
            // The compile lock goes with it, after the publication.
            drop(active);
            release_stack(stack);
            if lane != Lane::Foreground {
                self.job_lock.lock.leave_aside();
            }
        } else {
            let after = self.aside_after.load(Ordering::Acquire);
            let stacks = self
                .aside_stacks
                .iter()
                .filter(|stack| stack.load(Ordering::Acquire) != 0)
                .count();
            self.jobs.with(|jobs| {
                // The `Active` is back under the jobs lock below, in this
                // same closure on every path.
                if let Some(at) = jobs.stacks_running.iter().position(|&s| s == active.stack) {
                    jobs.stacks_running.remove(at);
                }
                if lane != Lane::Foreground {
                    // Those set aside take turns.
                    jobs.aside.push_back(active);
                    return;
                }
                let free = jobs.aside_keys.len() < stacks;
                // Beside one set aside, only for a job that may then start.
                let queued = jobs
                    .queued
                    .iter()
                    .any(|(job, _)| jobs.aside_keys.is_empty() || !job.passable);
                if !deferred::sets_aside(active.owner, active.ticks, after, queued, free) {
                    jobs.active = Some(active);
                    return;
                }
                // Counted before the lock goes: one who takes the lock to
                // destroy what jobs use then waits for this job too.
                self.job_lock.lock.enter_aside();
                active._held = None;
                jobs.aside_keys.extend(jobs.running.take());
                jobs.aside.push_back(active);
                jobs.since_aside = 0;
                jobs.report.set_aside += 1;
                set_aside = true;
            });
        }
        Some(JobSlice {
            started,
            finished,
            ticks: ran,
            aside: lane != Lane::Foreground,
            set_aside,
        })
    }

    /// Starts the oldest job that waited `older_than` ticks at `now`, for
    /// its first slice, under the compile lock: on `stack`, or on another
    /// while a job set aside keeps `stack`.
    fn start_job(&self, stack: u64, slicer: Slicer, now: u64, older_than: u64) -> Option<Active> {
        // No slice runs now, so every job set aside is there with its stack.
        let stack = self.jobs.with(|jobs| {
            let found = core::iter::once(stack)
                .chain(
                    self.aside_stacks
                        .iter()
                        .map(|stack| stack.load(Ordering::Acquire)),
                )
                .find(|&stack| {
                    stack != 0
                        && !jobs.stacks_running.contains(&stack)
                        && jobs.aside.iter().all(|aside| aside.stack != stack)
                })?;
            jobs.stacks_running.push(found);
            Some(found)
        })?;
        let release = |stack: u64| {
            self.jobs.with(|jobs| {
                if let Some(at) = jobs.stacks_running.iter().position(|&s| s == stack) {
                    jobs.stacks_running.remove(at);
                }
            });
        };
        let Some(held) = self.job_lock.lock.try_hold_shared() else {
            release(stack);
            return None;
        };
        let Some((job, queued)) = self.take_job(now, older_than) else {
            release(stack);
            return None;
        };
        let (key, owner) = (job.key, job.owner);
        let made = Arc::new(Spin::new(None));
        let into = made.clone();
        let sliced = slicer(
            stack,
            Box::new(move || {
                let done = job.run_sliced();
                into.with(|made| *made = Some(done));
            }),
        );
        Some(Active {
            sliced,
            made,
            _held: Some(held),
            key,
            owner,
            stack,
            queued,
            waited: now.wrapping_sub(queued),
            last: now,
            ticks: 0,
            slices: 0,
        })
    }

    /// Whether a deferred job waits to run.
    pub fn jobs_waiting(&self) -> bool {
        self.jobs
            .with(|jobs| !jobs.queued.is_empty() || jobs.active.is_some() || !jobs.aside.is_empty())
    }

    /// Whether a guest's call waits for a job now: a parked record whose job
    /// has completed stays until the guest retries, and names no wait.
    pub fn job_parked(&self) -> bool {
        self.jobs
            .with(|jobs| jobs.parked.iter().any(|parked| jobs.waits(parked.key)))
    }

    /// The longest-waiting call's job, for a report while it runs: the
    /// oldest parked record whose job still waits, and that job's own
    /// execution state (zero while it is only queued).
    pub fn job_stall(&self, now: u64) -> Option<JobStall> {
        self.jobs.with(|jobs| {
            let parked = jobs
                .parked
                .iter()
                .filter(|parked| jobs.waits(parked.key))
                .min_by_key(|parked| parked.at)?;
            let selected = jobs
                .active
                .as_ref()
                .filter(|active| active.key == parked.key)
                .or_else(|| jobs.aside.iter().find(|active| active.key == parked.key));
            // While a slice runs, its `Active` is owned by the runner:
            // the executing snapshot still names the job and the totals
            // through its last completed slice (zero before any slice).
            let (ticks, slices) = match selected {
                Some(active) => (active.ticks, active.slices),
                None => jobs
                    .executing
                    .iter()
                    .find(|(key, ..)| *key == parked.key)
                    .map_or((0, 0), |&(_, ticks, slices, _)| (ticks, slices)),
            };
            Some(JobStall {
                operation: parked.operation,
                waited: now.saturating_sub(parked.at),
                ticks,
                slices,
                // A job between its aside slices is in no active slot but
                // still has a processor: `runs` counts it.
                running: jobs.runs(parked.key)
                    || jobs.executing.iter().any(|(key, ..)| *key == parked.key),
                queued: jobs.queued.len(),
                locked: self.job_lock.lock.held(),
            })
        })
    }

    /// Whether a job waits in the queue for a processor to start it.
    pub fn job_queued(&self) -> bool {
        self.jobs.with(|jobs| !jobs.queued.is_empty())
    }

    /// Whether a job ran a slice and waits to be resumed: the queue's, or
    /// the one set aside.
    pub fn job_between_slices(&self) -> bool {
        self.jobs
            .with(|jobs| jobs.active.is_some() || !jobs.aside.is_empty())
    }

    /// Whether a job of the queue's, not the one set aside, ran a slice and
    /// waits to be resumed: no other starts meanwhile.
    pub fn queued_job_between_slices(&self) -> bool {
        self.jobs.with(|jobs| jobs.active.is_some())
    }

    /// How long the guest call that waited longest for a job still to run,
    /// queued or running, has waited at `now`, in the platform's ticks: from
    /// its first `Pending` answer. Zero while no call waits for one; a call
    /// whose job ran waits for nothing, made again or not.
    pub fn longest_parked_wait(&self, now: u64) -> u64 {
        self.jobs.with(|jobs| {
            jobs.parked
                .iter()
                .filter(|parked| jobs.waits(parked.key))
                .map(|parked| now.saturating_sub(parked.at))
                .max()
                .unwrap_or(0)
        })
    }

    /// How long the oldest queued, active or set-aside job has existed at
    /// `now`, in the platform's ticks. Background jobs have no parked call;
    /// their age still makes busy processors give them more slices.
    pub fn longest_job_wait(&self, now: u64) -> u64 {
        self.jobs.with(|jobs| {
            let queued = jobs
                .queued
                .front()
                .map_or(0, |&(_, at)| now.saturating_sub(at));
            let current = jobs
                .active
                .iter()
                .chain(jobs.aside.iter())
                .map(|active| now.saturating_sub(active.queued))
                .max()
                .unwrap_or(0);
            // A job owned by a runner is in no slot: its snapshot keeps
            // when it was queued.
            let executing = jobs
                .executing
                .iter()
                .map(|&(_, _, _, at)| now.saturating_sub(at))
                .max()
                .unwrap_or(0);
            queued.max(current).max(executing)
        })
    }

    /// What jobs did since the last call.
    pub fn take_job_report(&self) -> JobReport {
        self.jobs.with(|jobs| core::mem::take(&mut jobs.report))
    }

    /// Hands what jobs made to their owners, in a turn.
    fn adopt_jobs(&self, turn: &mut Turn<'_, B, C>) {
        let done = self.jobs.with(|jobs| core::mem::take(&mut jobs.done));
        let adopted = done.len() as u64;
        for done in done {
            match done.owner {
                Owner::Compiler => turn.device().compiler_mut().adopt_job(done),
                Owner::Backend => turn.device().backend().adopt_job(done),
            }
        }
        if adopted != 0 {
            turn.device().note_adopted(adopted);
        }
    }

    /// Queues jobs no call waits for: those of creations that went on in
    /// the background ([`deferred::COMPILING`]), unless one of their key is
    /// queued, running or done.
    fn queue_background(&self, new: Vec<Job>) {
        let now = (self.host.ticks)();
        let count = new.len() as u64;
        let (unwanted, unstarted) = self.jobs.with(|jobs| {
            let unwanted = jobs.enqueue(new, now);
            jobs.report.background_jobs += count;
            (unwanted, !jobs.queued.is_empty())
        });
        // Dropped outside the lock: a job frees what it holds.
        drop(unwanted);
        if unstarted {
            (self.host.job_waiting)();
        }
    }

    /// Render pipelines made in the background since the last call, unless
    /// a call holds the service now.
    pub fn background_report(&self) -> Option<alloc::string::String> {
        let mut turn = self.try_turn()?;
        let report = turn.device().take_background_report()?;
        let pending = turn.device().pending_render_pipelines();
        let mut line = alloc::format!("{report}");
        if !pending.is_empty() {
            line.push_str(&alloc::format!(" diag_pending=[{}]", pending.join(";")));
        }
        Some(line)
    }

    /// Answers the call at `record` `Pending` without a turn when it was
    /// answered so before and its job has not run. The job never runs here:
    /// a guest's call stays short however long its job waits, and the job
    /// runs where [`Self::run_job`] is called. A render pipeline creation or
    /// commit whose process waited [`Self::set_background_after`] for jobs
    /// runs again in the background instead ([`Again::Background`]).
    fn still_pending(
        &self,
        connection: NonZeroU64,
        record: u64,
        caller: &mut dyn CallerMemory,
    ) -> Again {
        let Some(call) = read_call(record, caller) else {
            return Again::Run;
        };
        let background_after = self.background_after.load(Ordering::Acquire);
        let mut unstarted = false;
        let pending = self.jobs.with(|jobs| {
            let at = jobs.parked.iter().position(|parked| {
                (
                    parked.connection,
                    parked.record,
                    parked.operation,
                    parked.request,
                ) == (
                    connection.get(),
                    record,
                    call.operation,
                    call.request.address,
                )
            })?;
            let Parked {
                key,
                at: first,
                tried,
                ..
            } = jobs.parked[at];
            // Read only for a call that parked: another reads the clock as
            // it rings, enters and leaves.
            let now = (self.host.ticks)();
            // A wait of any operation's counts: it holds the process too.
            // A call whose own wait is still short is not sent on in the
            // background even when earlier calls of the process used up
            // the allowance: WindowServer's many threads can accumulate
            // that while no one call has waited long, and answering the
            // pipeline creation early leaves its first draws out. Give
            // each call most of the allowance itself before it may go on
            // without its job.
            let cumulative =
                background_after != 0 && jobs.waited(connection.get()).again(now, background_after);
            let own = background_after != 0 && now.wrapping_sub(first) >= background_after * 2 / 3;
            let long = cumulative && own;
            if jobs.waits(key) {
                if long
                    && backgrounds(call.operation)
                    && deferred::runs_again(tried, now, background_after)
                {
                    jobs.parked.remove(at);
                    jobs.report.backgrounded += 1;
                    return Some(Again::Background(first));
                }
                jobs.report.repeated += 1;
                unstarted = !jobs.queued.is_empty();
                Some(Again::Pending)
            } else {
                jobs.parked.remove(at);
                let report = &mut jobs.report;
                let after = now.wrapping_sub(first);
                report.resumed += 1;
                report.resumed_after += after;
                report.longest_resumed_after = report.longest_resumed_after.max(after);
                Some(Again::Run)
            }
        });
        if unstarted {
            (self.host.job_waiting)();
        }
        match pending {
            Some(Again::Pending) if answer_pending(record, call, caller).is_ok() => Again::Pending,
            Some(Again::Background(first)) => Again::Background(first),
            _ => Again::Run,
        }
    }

    /// Bounds how long a `NewLibrary` call reads and digests its library at
    /// one run to about `ticks`, before its turn and holding none: a library
    /// of hundreds of megabytes is read over many runs answered `Pending`,
    /// rather than in one exit holding every other call's turn.
    pub fn set_library_budget(&self, ticks: u64) {
        self.library_budget.store(ticks, Ordering::Release);
    }

    /// Reads libraries `bytes` at a time, so small ones take several runs.
    #[cfg(test)]
    pub(crate) fn set_library_piece(&self, bytes: usize) {
        self.library_piece.store(bytes.max(1), Ordering::Release);
    }

    /// Reads the next piece of the library of the `NewLibrary` call at
    /// `record`, before its turn and outside every lock, and digests it.
    fn stage_library(
        &self,
        connection: NonZeroU64,
        record: u64,
        caller: &mut dyn CallerMemory,
    ) -> Staged {
        let Some(call) = read_call(record, caller) else {
            return Staged::Not;
        };
        let mut raw = [0; size_of::<NewLibraryRequest>()];
        if call.operation != Operation::NewLibrary.raw()
            || call.request.length != raw.len() as u64
            || caller.read(call.request.address, &mut raw).is_err()
        {
            return Staged::Not;
        }
        let Ok(NewLibraryRequest { data: span }) = wire::read(&raw) else {
            return Staged::Not;
        };
        let Ok(length) = usize::try_from(span.length) else {
            return Staged::Not;
        };
        let at = (connection.get(), record, span);
        let kept = self.staging.with(|staging| {
            let found = staging
                .iter()
                .position(|staged| (staged.connection, staged.record, staged.span) == at)?;
            Some(staging.remove(found))
        });
        let piece = self.library_piece.load(Ordering::Acquire);
        let mut staged = match kept {
            Some(staged) => staged,
            None => {
                let mut buffer = Vec::new();
                // Without room the turn reports the failure.
                if buffer.try_reserve_exact(piece.min(length)).is_err() {
                    return Staged::Not;
                }
                Staging {
                    connection: connection.get(),
                    record,
                    span,
                    read: 0,
                    digest: Sha256::new(),
                    piece: buffer,
                    kept: None,
                }
            }
        };
        // The second read keeps every byte: the one allocation of the
        // library's size, made only for a library the device does not hold.
        if let Some(kept) = &mut staged.kept
            && kept.capacity() < length
            && kept.try_reserve_exact(length).is_err()
        {
            return Staged::Not;
        }
        let budget = self.library_budget.load(Ordering::Acquire);
        let began = (self.host.ticks)();
        let found = loop {
            let start = staged.read;
            if start == length {
                break Staged::Ready;
            }
            let end = start.saturating_add(piece).min(length);
            let target = match &mut staged.kept {
                Some(kept) => {
                    kept.resize(end, 0);
                    &mut kept[start..end]
                }
                None => {
                    staged.piece.resize(end - start, 0);
                    &mut staged.piece[..end - start]
                }
            };
            if let Err(error) = caller.read(span.address + start as u64, target) {
                if let Some(kept) = &mut staged.kept {
                    kept.truncate(start);
                }
                match error {
                    CallerFault::Denied { .. } => break Staged::Unmapped,
                    _ => return Staged::Not,
                }
            }
            staged.digest.update(&*target);
            staged.read = end;
            if end < length && (self.host.ticks)().wrapping_sub(began) >= budget {
                break Staged::Pending;
            }
        };
        self.staging.with(|staging| {
            if staging.len() == STAGED {
                staging.remove(0);
            }
            staging.push(staged);
        });
        found
    }

    /// The library the call at `record` read whole before this turn.
    fn staged_library(&self, connection: NonZeroU64, record: u64) -> Option<StagedLibrary> {
        let staged = self.staging.with(|staging| {
            let found = staging.iter().position(|staged| {
                (staged.connection, staged.record) == (connection.get(), record)
                    && staged.read as u64 == staged.span.length
            })?;
            Some(staging.remove(found))
        })?;
        Some(StagedLibrary {
            span: staged.span,
            bytes: staged.kept,
            digest: staged.digest.finalize().into(),
        })
    }

    /// Reads the library of the call at `record` again, keeping its bytes,
    /// once its turn found the device holds no library of its digest.
    fn keep_library(&self, connection: NonZeroU64, record: u64, span: Span) {
        let staged = Staging {
            connection: connection.get(),
            record,
            span,
            read: 0,
            digest: Sha256::new(),
            piece: Vec::new(),
            kept: Some(Vec::new()),
        };
        self.staging.with(|staging| {
            if staging.len() == STAGED {
                staging.remove(0);
            }
            staging.push(staged);
        });
    }

    /// Queues each of `jobs` unless one of its key is queued, running or
    /// done, and parks the call at `record` on the one that runs last: jobs
    /// run one at a time, oldest first. A call that ran again in the
    /// background keeps `first`, when it was first answered `Pending`.
    fn park(
        &self,
        connection: NonZeroU64,
        record: u64,
        call: GateCall,
        jobs: Vec<Job>,
        first: Option<u64>,
    ) {
        let keys: Vec<[u8; 32]> = jobs.iter().map(|job| job.key).collect();
        let now = (self.host.ticks)();
        let mut parked = Parked {
            connection: connection.get(),
            record,
            operation: call.operation,
            request: call.request.address,
            key: keys[0],
            at: first.unwrap_or(now),
            tried: first.map(|_| now),
        };
        let new = jobs;
        let (unwanted, unstarted) = self.jobs.with(|jobs| {
            jobs.report.deferred += 1;
            jobs.waited(connection.get()).begin(now);
            jobs.parked.retain(|other| {
                (other.connection, other.record) != (parked.connection, parked.record)
            });
            if jobs.parked.len() == PARKED {
                jobs.parked.pop_front();
            }
            let unwanted = jobs.enqueue(new, now);
            if let Some((last, _)) = jobs
                .queued
                .iter()
                .rev()
                .find(|(queued, _)| keys.contains(&queued.key))
            {
                parked.key = last.key;
            } else if let Some(running) = jobs
                .running
                .into_iter()
                .chain(jobs.aside_keys.iter().copied())
                .find(|running| keys.contains(running))
            {
                parked.key = running;
            }
            jobs.parked.push_back(parked);
            (unwanted, !jobs.queued.is_empty())
        });
        // Dropped outside the lock: a job frees what it holds.
        drop(unwanted);
        if unstarted {
            (self.host.job_waiting)();
        }
    }

    /// The compiler's counts, unless a call holds the service now.
    pub fn compiler_report(&self) -> Option<alloc::string::String> {
        let mut turn = self.try_turn()?;
        air(turn.device().compiler_mut()).map(|compiler| compiler.report())
    }

    /// A descriptor of the device's completion timeline, once per device,
    /// unless a call holds the service now, with the timeline's generation
    /// for [`Self::completed_through`]: the platform waits on it to look
    /// for completed work as soon as some completes.
    pub fn take_completion(&self) -> Option<(i32, u64)> {
        let fd = self
            .try_turn()
            .and_then(|mut turn| turn.device().take_completion())?;
        Some((fd, self.timeline.fetch_add(1, Ordering::AcqRel) + 1))
    }

    /// Offers the device's completion timeline again
    /// ([`Self::take_completion`]), for a waiter started in place of one that
    /// left by itself ([`super::waiters`]): whether one is offered. False
    /// while a call holds the service, or once the device is lost.
    pub fn rearm_completion(&self) -> bool {
        self.try_turn()
            .is_some_and(|mut turn| turn.device().rearm_completion())
    }

    /// Whether work was submitted that is not yet published complete: a
    /// waiter whose wait times out then has the platform look at the device,
    /// which notices a loss the stalled timeline never signals. Not once
    /// polls are unavailable: the loss is already known.
    pub fn awaits_completion(&self) -> bool {
        let reached = self.reached.load(Ordering::Acquire);
        reached != POLL_UNAVAILABLE && self.submitted.load(Ordering::Acquire) > reached
    }

    /// The platform's waiter saw the completion timeline of generation
    /// `timeline` reach `value`, every serial through it complete. Published
    /// at once when a waiter may publish, so a call holding the service
    /// delays no frame; the platform still looks at the device
    /// ([`Self::interrupted`]) once a turn is free.
    pub fn completed_through(&self, timeline: u64, value: u64) {
        if timeline == self.timeline.load(Ordering::Acquire) && value < WAITED_GENERATION {
            self.waited
                .fetch_max((timeline & 0xffff) << 48 | value, Ordering::AcqRel);
        }
        if timeline == self.timeline.load(Ordering::Acquire) {
            self.publish(value);
        }
        // The look itself is the platform's, outside the waiter's context
        // (`interrupted`): it enters the driver.
        self.stale.store(true, Ordering::SeqCst);
    }

    /// Publishes every serial through `value` complete, when a waiter or
    /// the marker may publish: the guest is told at once, whatever holds
    /// the service.
    fn publish(&self, value: u64) {
        if !self.publishable.load(Ordering::Acquire) || self.refusing() {
            return;
        }
        let value = value.min(self.submitted.load(Ordering::Acquire));
        let mut shown = self.reached.load(Ordering::Acquire);
        while shown != POLL_UNAVAILABLE && shown < value {
            match self.reached.compare_exchange_weak(
                shown,
                value,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => {
                    let now = (self.host.ticks)();
                    // The newest PENDING serials are those timed.
                    for serial in shown.max(value.saturating_sub(PENDING as u64)) + 1..=value {
                        let (published, when) = &self.early[serial as usize % PENDING];
                        when.store(now, Ordering::Relaxed);
                        published.store(serial, Ordering::Release);
                    }
                    self.completed.store(true, Ordering::Release);
                    break;
                }
                Err(now) => shown = now,
            }
        }
    }

    /// Publishes what the completion marker shows past what is published,
    /// while work is outstanding.
    fn publish_marker(&self) {
        if self.awaits_completion()
            && let Some(value) = self.marker_value()
        {
            self.publish(value);
        }
    }

    /// Whether command buffer `serial` of the device of generation `epoch`
    /// completed: from the published completion when it shows, else from a
    /// turn's poll unless a call holds the service. `None` once its device
    /// was lost or replaced.
    fn serial_done(&self, epoch: u64, serial: u64) -> Option<bool> {
        let generation = &self.read_backs.generation;
        if generation.current() != epoch {
            return None;
        }
        self.publish_marker();
        let reached = self.reached.load(Ordering::Acquire);
        // The device may reopen between the check above and this sample, and
        // its replacement can complete the same serial: the fast answers are
        // valid only for the epoch that made the read.
        if generation.current() != epoch {
            return None;
        }
        if reached != POLL_UNAVAILABLE && reached >= serial {
            return Some(true);
        }
        // A waiter publishes it, with no driver query here.
        if reached != POLL_UNAVAILABLE && self.publishable.load(Ordering::Acquire) {
            return Some(false);
        }
        let Some(mut turn) = self.try_turn() else {
            return Some(false);
        };
        if generation.current() != epoch {
            return None;
        }
        let mut done = Ok(false);
        (self.host.run)(self.host.stack, &mut || {
            done = turn.device().completes(serial);
        });
        drop(turn);
        match done {
            Ok(done) => Some(done),
            // Only the loss of the device (or its replacement, caught by the
            // generation checks) ends a read: another queue's ordinary
            // failure leaves this serial's completion unknown, so keep it
            // pending rather than let the display release it early.
            Err(Error::DeviceLost) => None,
            Err(_) => Some(false),
        }
    }

    /// Submissions seen complete since the last call, the ticks from their
    /// submission until a holder saw them complete, and the longest of those.
    pub fn take_latency(&self) -> (u64, u64, u64) {
        (
            self.latency[0].swap(0, Ordering::Relaxed),
            self.latency[1].swap(0, Ordering::Relaxed),
            self.latency[2].swap(0, Ordering::Relaxed),
        )
    }

    /// Whether a refused submission's command buffer is not yet answered.
    fn refusing(&self) -> bool {
        self.refusals.load(Ordering::Acquire) != 0
    }

    fn polls(&self, connection: NonZeroU64) -> bool {
        self.polling
            .iter()
            .any(|slot| slot.load(Ordering::Acquire) == connection.get())
    }

    /// Answers `connection`'s `Poll` at `record` from `reached`, or leaves
    /// the call to the service: any other operation or record, a connection
    /// the service never answered a poll for, a lost device, held work, or
    /// a span out of the caller's reach.
    pub(super) fn poll_published(
        &self,
        connection: NonZeroU64,
        record: u64,
        caller: &mut dyn CallerMemory,
    ) -> bool {
        let mut raw = [0; size_of::<GateCall>()];
        if caller.read(record, &mut raw).is_err() {
            return false;
        }
        let mut call: GateCall = wire::read(&raw).expect("a record of its own size");
        let (request_bytes, response_bytes) = Operation::Poll.sizes();
        if call.operation != Operation::Poll.raw()
            || call.request.length != request_bytes as u64
            || call.response.length != response_bytes as u64
        {
            return false;
        }
        // What the GPU finished, as it wrote the marker.
        self.publish_marker();
        let reached = self.reached.load(Ordering::Acquire);
        // Check membership after acquiring the serial. A close that
        // precedes its publication has already removed that connection.
        // A refusal counted before its signals showed keeps this serial
        // from answering for the command buffer that failed.
        if reached == POLL_UNAVAILABLE || !self.polls(connection) || self.refusing() {
            return false;
        }
        let value = wire::PollResponse {
            value: reached,
            refused: 0,
        };
        let mut response = [0; size_of::<wire::PollResponse>()];
        wire::write(&value, &mut response).expect("a record of its own size");
        if caller.write(call.response.address, &response).is_err() {
            return false;
        }
        call.status = Status::Ok.raw();
        call.reason_length = 0;
        wire::write(&call, &mut raw).expect("a record of its own size");
        caller.write(record, &raw).is_ok()
    }

    pub(super) fn try_turn(&self) -> Option<Turn<'_, B, C>> {
        let mut turn = (!self.locked.swap(true, Ordering::SeqCst)).then(|| Turn(self, false))?;
        // A lost device may be replaced in this turn, its marker with it.
        if !self.marker.load(Ordering::Relaxed).is_null() && turn.device().is_lost() {
            self.forget_marker();
        }
        Some(turn)
    }

    fn turn(&self) -> Turn<'_, B, C> {
        loop {
            if let Some(turn) = self.try_turn() {
                return turn;
            }
            (self.host.relax)();
        }
    }

    /// The turn, unless the wait bound ([`Self::set_wait_bound`]) passes
    /// first, counted from `rang`, or the platform ends the wait
    /// ([`ServiceHost::relax_within`]). Without a bound it waits as
    /// [`Self::turn`] does.
    fn turn_within(&self, rang: u64) -> Option<Turn<'_, B, C>> {
        let bound = self.wait_bound.load(Ordering::Acquire);
        loop {
            if let Some(turn) = self.try_turn() {
                return Some(turn);
            }
            if bound == 0 {
                (self.host.relax)();
                continue;
            }
            if (self.host.ticks)().wrapping_sub(rang) >= bound || !(self.host.relax_within)() {
                return None;
            }
        }
    }

    /// Runs `call` on the service in a turn of its own.
    fn call<R>(&self, call: impl FnOnce(&mut Service<B, C>) -> R) -> R {
        let mut turn = self.turn();
        turn.catch_up();
        let (mut call, mut result) = (Some(call), None);
        (self.host.run)(self.host.stack, &mut || {
            if let Some(call) = call.take() {
                result = Some(call(&mut turn));
            }
        });
        result.expect("the platform runs what it is given")
    }

    /// How the device stands after a loss ([`Service::loss`]), unless a
    /// call holds the service now.
    pub fn loss(&self) -> Option<super::Loss> {
        self.try_turn().map(|turn| turn.loss())
    }

    /// What the service holds, unless a call holds it now: a report never
    /// waits for the service.
    pub fn memory(&self) -> Option<super::MemoryReport> {
        self.try_turn().map(|turn| turn.memory())
    }

    /// The memory the guest is told it works in and the Vulkan driver's
    /// heaps as it counts them now, for the boot log's summary of the GPU;
    /// `None` while a call holds the service.
    pub fn memory_plan(&self) -> Option<(u64, Vec<crate::metal::vulkan::backend::HeapUse>)> {
        self.try_turn().map(|mut turn| {
            let device = turn.device();
            let working = device.capabilities().recommended_max_working_set_size;
            (working, device.backend().memory_heaps())
        })
    }

    /// What keeps the device from Metal3 or Apple7, for the boot log
    /// ([`crate::metal::capabilities::Capabilities::family_shortfall`]);
    /// `None` for a device in both, or while a call holds the service.
    pub fn family_shortfall(&self) -> Option<alloc::string::String> {
        self.try_turn()
            .and_then(|mut turn| turn.device().capabilities().family_shortfall())
    }

    /// What the device claims of Apple4 to Apple6 without multisampled
    /// storage images, and the first of them it is out of, for the boot log
    /// ([`crate::metal::capabilities::Capabilities::family_note`]); `None`
    /// for a device that needs no word on them, or while a call holds the
    /// service.
    pub fn family_note(&self) -> Option<alloc::string::String> {
        self.try_turn()
            .and_then(|mut turn| turn.device().capabilities().family_note())
    }

    /// Stela diagnostics: notes of the CPU-visible contents of the textures
    /// over surfaces whose seeds changed, for the boot's periodic report;
    /// empty while a call holds the service.
    pub fn take_surface_notes(&self) -> Vec<alloc::string::String> {
        self.try_turn()
            .map(|mut turn| turn.device().take_surface_notes())
            .unwrap_or_default()
    }

    /// Why the boot leaves the device unused, in no Apple GPU family
    /// ([`crate::metal::capabilities::Capabilities::no_apple_family`]);
    /// `None` for a device in Apple3, or while a call holds the service,
    /// which no call does as the boot opens it.
    pub fn no_apple_family(&self) -> Option<alloc::string::String> {
        self.try_turn()
            .and_then(|mut turn| turn.device().capabilities().no_apple_family())
    }

    /// Where retired command buffers' time went since the last call, unless
    /// a call holds the service now; it is then counted for the next.
    pub fn gpu_times(&self) -> Option<crate::metal::device::gpu_times::GpuTimes> {
        self.try_turn()
            .map(|mut turn| turn.device().take_gpu_times())
    }

    /// `--profile`'s GPU time per pass since the last call, unless a call
    /// holds the service now or passes are not profiled
    /// ([`set_pass_profile`](crate::metal::device::pass_times::set_pass_profile)).
    pub fn pass_times(&self) -> Option<crate::metal::device::pass_times::PassTimes> {
        self.try_turn()
            .and_then(|mut turn| turn.device().take_pass_times())
    }

    /// Whether the device has GPU timestamps, without which passes are not
    /// timed; `None` while a call holds the service.
    pub fn has_timestamps(&self) -> Option<bool> {
        self.try_turn()
            .map(|mut turn| turn.device().capabilities().timestamp_frequency != 0)
    }

    /// The GPU interrupted: look for what completed now or, while a call
    /// holds the service, once it leaves.
    pub fn interrupted(&self) {
        self.stale.store(true, Ordering::SeqCst);
        let Some(mut turn) = self.try_turn() else {
            // The call may be this processor's own, waiting in the driver
            // for the Linux work that led here: ANV submits holding the
            // device's mutex, which the upkeep's frees take. The look the
            // call asks for as it leaves runs the upkeep.
            return;
        };
        turn.look();
        drop(turn);
        // The platform looks where a host kernel call costs least, which is
        // where the work after the turns costs least too.
        if self.upkeep_asked.load(Ordering::Acquire) {
            self.upkeep();
        }
    }

    /// Closes admission while holding the same turn as guest calls, so a
    /// call either precedes closure or observes it.
    pub fn begin_quiesce(&self) {
        self.call(|service| service.begin_quiesce());
    }

    /// Advances the native owner's GPU stop protocol on the service stack.
    /// An idle answer does not disconnect the gate or invalidate DMA maps.
    pub fn quiesce_step(&self) -> crate::metal::device::lifecycle::QuiesceStatus {
        self.call(|service| service.quiesce_step())
    }
}

impl<B: Backend + Send, C: Compiler + Send + 'static> GateService for SharedService<B, C> {
    fn connect(&self) -> Result<NonZeroU64, &'static str> {
        let (connected, refused) =
            self.call(|service| (service.connect(), core::mem::take(&mut service.refused)));
        // What opening met, such as why a lost device did not reopen: a
        // refused connection serves no call that would report it later.
        for reason in &refused {
            (self.host.report)(reason);
        }
        connected.map_err(|fault| {
            (self.host.report)(&alloc::format!("{fault} in a connection"));
            fault.reason
        })
    }

    fn disconnect(&self, connection: NonZeroU64) {
        self.jobs.with(|jobs| {
            jobs.parked
                .retain(|parked| parked.connection != connection.get());
            jobs.waited.retain(|&(known, _)| known != connection.get());
        });
        self.shorts.with(|shorts| {
            shorts
                .calls
                .retain(|short| short.connection != connection.get());
        });
        // What the client held when it closed: a WindowServer that stops
        // without presenting names its last call here.
        if let Some(summary) = self.call(|service| service.connection_summary(connection)) {
            (self.host.note)(&alloc::format!(
                "CONNECTION CLOSED id={connection} {summary}"
            ));
        }
        self.staging
            .with(|staging| staging.retain(|staged| staged.connection != connection.get()));
        self.forget_read_backs(connection);
        // The gate closes only connections it opened and holds.
        let (closed, refused) = self.call(|service| {
            self.free_read_backs(service);
            for slot in &self.polling {
                let _ =
                    slot.compare_exchange(connection.get(), 0, Ordering::AcqRel, Ordering::Acquire);
            }
            (
                service.disconnect(connection),
                core::mem::take(&mut service.refused),
            )
        });
        // What the close met, such as a reopen it tried, whether or not any
        // connection serves another call.
        for reason in &refused {
            (self.host.report)(reason);
        }
        debug_assert!(closed.is_ok());
    }

    fn serve(
        &self,
        connection: NonZeroU64,
        record: u64,
        caller: &mut dyn CallerMemory,
    ) -> Result<(), CallerFault> {
        let rang = (self.host.ticks)();
        let traced = self.host.trace_enabled;
        let operation = if traced {
            read_call(record, caller).map_or(0, |call| call.operation)
        } else {
            0
        };
        let connection_id = connection.get();
        if traced {
            (self.host.trace)(&format!("CALL IN op={operation:#x} c={connection_id}"));
        }
        let mut trace = CallTrace {
            trace: self.host.trace,
            line: if traced {
                format!("CALL OUT op={operation:#x} c={connection_id} status=early")
            } else {
                String::new()
            },
        };
        let served_at_once = |operation: u32, status: Status| {
            let left = (self.host.ticks)();
            (self.host.served)(Served {
                operation,
                status,
                waited: 0,
                held: left.wrapping_sub(rang),
                progress: None,
                phases: None,
                compiled: 0,
                deferrals: u32::from(status == Status::Pending),
                longest_wait: 0,
                gave_up: false,
                lost: false,
            });
        };
        // A call that waited long enough for a render pipeline's job runs
        // again in the background: it goes on without what the job makes.
        let background = match self.still_pending(connection, record, caller) {
            Again::Pending => {
                let operation = read_call(record, caller).map_or(0, |call| call.operation);
                served_at_once(operation, Status::Pending);
                return Ok(());
            }
            Again::Background(first) => Some(first),
            Again::Run => None,
        };
        // A call that waits for memory takes no turn until the GPU
        // finished something more.
        if let Some(operation) = self.still_short(connection, record, caller) {
            served_at_once(operation, Status::Pending);
            return Ok(());
        }
        // A texture read's band whose GPU copy completed is copied to the
        // caller here, holding no turn.
        let read_back_from = match self.read_back_step(connection, record, caller)? {
            Step::Not => None,
            Step::From(band) => Some(band),
            Step::Answered(status) => {
                served_at_once(Operation::GetBytes.raw(), status);
                return Ok(());
            }
        };
        // A poll answers from the completion a turn or the waiter published,
        // whether or not a call holds the service: a turn would ask the
        // device again, a timeline query the host's Linux environment
        // serves while this PE spins, and every completion is published
        // before the kext wakes a frontend to poll.
        if self.poll_published(connection, record, caller) {
            served_at_once(Operation::Poll.raw(), Status::Ok);
            return Ok(());
        }
        // A library's bytes are read a piece at each run, before any turn.
        let staged = match self.stage_library(connection, record, caller) {
            Staged::Not => false,
            Staged::Ready => true,
            staged @ (Staged::Pending | Staged::Unmapped) => {
                let status = match staged {
                    Staged::Pending => Status::Pending,
                    _ => Status::Unmapped,
                };
                answer(record, read_record(record, caller)?, status, caller)?;
                served_at_once(Operation::NewLibrary.raw(), status);
                return Ok(());
            }
        };
        let Some(mut turn) = self.turn_within(rang) else {
            // Nothing of the call ran: it is made again once the frontend
            // has had its processor back.
            if let Some(band) = read_back_from {
                self.resume_read_back(connection, record, caller, band);
            }
            let call = read_record(record, caller)?;
            answer_pending(record, call, caller)?;
            let left = (self.host.ticks)();
            (self.host.served)(Served {
                operation: call.operation,
                status: Status::Pending,
                waited: left.wrapping_sub(rang),
                held: 0,
                progress: None,
                phases: None,
                compiled: 0,
                deferrals: 0,
                longest_wait: left.wrapping_sub(rang),
                gave_up: true,
                lost: false,
            });
            return Ok(());
        };
        let entered = (self.host.ticks)();
        let waited = entered.wrapping_sub(rang);
        // Read only where a call may be made again.
        let call = (self.compile_stack.load(Ordering::Acquire) != 0)
            .then(|| read_call(record, caller))
            .flatten();
        let deferring = call.as_ref().is_some_and(defers);
        turn.catch_up();
        // A heap's texture with memory of its own compiles nothing, and one
        // that fails gives its place in the heap back: it can wait too.
        let repeats = deferring
            || call
                .as_ref()
                .is_some_and(|call| call.operation == Operation::NewHeapTexture.raw());
        let completed = turn.device().completed_serial();
        let memory_waits = repeats
            && call
                .as_ref()
                .is_some_and(|call| self.may_wait_for_memory(connection, record, call, completed));
        let job_lock = deferring.then_some(&self.job_lock);
        let mut answer = None;
        let mut read_back = None;
        self.job_lock.lock.set_deferred(false);
        self.job_lock.lock.take_waited();
        self.job_lock.lock.clear_withdrawn();
        self.job_lock.lock.take_short();
        self.job_lock.lock.set_may_defer(deferring);
        self.job_lock.lock.set_memory_waits(memory_waits);
        (self.host.run)(self.host.stack, &mut || {
            turn.device().watch_host_calls(&self.job_lock.lock);
            self.free_read_backs(&mut turn);
            self.adopt_jobs(&mut turn);
            turn.device().compiler_mut().defer_compiles(deferring);
            turn.device().backend().defer_pipelines(job_lock);
            turn.device().set_background(background.is_some());
            // A job made in the background may be the one a pending render
            // pipeline waited for; its own draws may not come for minutes.
            turn.device().drain_pending();
            let mut deferrable = Deferrable {
                caller: &mut *caller,
                lock: job_lock.map(|jobs| &*jobs.lock),
            };
            if staged {
                turn.staged_library = self.staged_library(connection, record);
            }
            turn.read_back_from = read_back_from;
            let served = turn.serve(connection, record, &mut deferrable);
            turn.read_back_from = None;
            // Read while the turn holds the device it came from.
            read_back = turn
                .read_back_started
                .take()
                .map(|started| (started, self.read_backs.generation.current()));
            turn.staged_library = None;
            if let Some(span) = turn.library_wanted.take() {
                self.keep_library(connection, record, span);
            }
            let device = turn.device();
            // A call that went on past a deferral may have left several.
            let mut jobs: Vec<Job> =
                core::iter::from_fn(|| device.compiler_mut().take_job()).collect();
            jobs.extend(core::iter::from_fn(|| device.backend().take_job()));
            device.compiler_mut().defer_compiles(false);
            device.backend().defer_pipelines(None);
            device.set_background(false);
            // Any call's draws may leave them, of a pipeline answered while
            // its job ran.
            let background_jobs = device.take_background_jobs();
            answer = Some((
                served,
                core::mem::take(&mut turn.refused),
                turn.noted.take(),
                turn.served,
                jobs,
                background_jobs,
            ));
        });
        let (
            mut served,
            mut refused,
            mut noted,
            (mut operation, mut status),
            mut jobs,
            background_jobs,
        ) = answer.expect("the platform runs what it is given");
        if !background_jobs.is_empty() {
            self.queue_background(background_jobs);
        }
        self.job_lock.lock.set_may_defer(false);
        // A call that failed only because a host call it made was withdrawn,
        // no task having taken it in time, waited and did not fail: it is
        // answered `Pending` and made again once a job that does nothing
        // ran, as a call that waits for the compile lock is.
        let waited_for_host = self.job_lock.lock.take_waited();
        let short = self.job_lock.lock.take_short() && !self.job_lock.lock.withdrawn();
        let failed = jobs.is_empty() && !matches!(status, Status::Ok | Status::Pending);
        // An `Unmapped` call is made again by the frontend itself.
        if short && failed && status != Status::Unmapped {
            // It failed only for want of memory the GPU's work in flight
            // holds back: it is made again as that work finishes.
            refused.clear();
            noted = None;
            let answered = read_record(record, caller)
                .and_then(|call| answer_pending(record, call, caller).map(|()| call));
            match answered {
                Ok(call) => {
                    let progress = turn.device().progress();
                    let first = self.keep_short(connection, record, &call, progress);
                    noted = first.filter(|count| count.is_power_of_two()).map(|count| {
                        let held = turn.device().memory();
                        alloc::format!(
                            "OUT OF MEMORY WAIT {count}: operation {:#x} is made again as the GPU \
                             finishes the {} command buffers in flight; the device holds \
                             allocated={}M deferred={}M",
                            call.operation,
                            held.in_flight,
                            held.allocated >> 20,
                            held.deferred_bytes >> 20,
                        )
                    });
                    (operation, status, served) = (call.operation, Status::Pending, Ok(()));
                }
                Err(fault) => served = Err(fault),
            }
        } else if waited_for_host && !short && failed {
            let count = self.waited_calls.fetch_add(1, Ordering::Relaxed) + 1;
            let mut key = [0xfd; 32];
            key[..8].copy_from_slice(&count.to_le_bytes());
            jobs.push(Job::new(key, Owner::Compiler, || Box::new(()) as Made));
            refused.clear();
            noted = None;
        }
        if let Some((started, epoch)) = read_back {
            self.started_read_back(connection, record, caller, started, epoch);
        }
        if !jobs.is_empty() {
            // The call left nothing but the compilation: it is answered
            // `Pending`, and made again once the job has run.
            let deferral = alloc::format!("{}", super::wire::Fault::from(compiler::DEFERRED));
            refused.retain(|reason| !reason.contains(&deferral));
            // The run's own writes were dropped once it deferred, so a
            // record that takes no `Pending` is untouched: the caller learns
            // why from the gate's fault, and makes the call again.
            let answered = read_record(record, caller)
                .and_then(|call| answer_pending(record, call, caller).map(|()| call));
            match answered {
                Ok(call) => {
                    self.park(connection, record, call, jobs, background);
                    (operation, status, served) = (call.operation, Status::Pending, Ok(()));
                }
                Err(fault) => {
                    drop(jobs);
                    // The call is not parked: its deferred jobs never run,
                    // so no reflection adopts them and the cancelled entry
                    // must not outlive it.
                    if let Some(compiler) = air(turn.device().compiler_mut()) {
                        compiler.forget_deferred();
                    }
                    served = Err(fault);
                }
            }
        }
        if let Some(compiler) = air(turn.device().compiler_mut()) {
            compiler.end_call();
        }
        if served.is_ok()
            && operation == Operation::Poll.raw()
            && status == Status::Ok
            && !self.polls(connection)
        {
            // The turn serializes enrollment with other polls and close.
            let _ = self.polling.iter().find(|slot| {
                slot.compare_exchange(0, connection.get(), Ordering::AcqRel, Ordering::Acquire)
                    .is_ok()
            });
        }
        let progress = turn.device().progress();
        let ended = call
            .as_ref()
            .filter(|_| repeats && status != Status::Pending)
            .and_then(|call| self.end_short(connection, record, call, status, progress.1));
        let phases = turn.device().take_phases();
        let lost = core::mem::take(&mut turn.loss_event);
        let outside = self.after_turn(&mut turn);
        drop(turn);
        let left = (self.host.ticks)();
        (self.host.served)(Served {
            operation,
            status,
            waited,
            held: left.wrapping_sub(entered),
            progress: Some(progress),
            phases,
            compiled: 0,
            deferrals: u32::from(status == Status::Pending),
            longest_wait: waited,
            gave_up: false,
            lost,
        });
        if traced {
            trace.line = format!("CALL OUT op={operation:#x} c={connection_id} status={status:?}");
        }
        for reason in &refused {
            (self.host.report)(reason);
        }
        for text in noted.into_iter().chain(ended) {
            (self.host.note)(&text);
        }
        // The frees the call's turn let go of, holding no turn, when the
        // platform's upkeep fell behind; the rest is the upkeep's.
        if let Some((outside, stack)) = outside {
            if outside.frees_pending() {
                self.try_outside_frees(&*outside, stack);
            }
            self.ask_upkeep(&*outside);
        }
        // `CALL OUT` marks the call's return, after its cleanup (the outside
        // frees above may wait for host Linux).
        drop(trace);
        served
    }

    fn import(
        &self,
        connection: NonZeroU64,
        ranges: &[MemoryRange],
        token: NonZeroU64,
    ) -> Result<NonZeroU64, &'static str> {
        let rang = (self.host.ticks)();
        let again = self.imported.with(|recent| recent.again(ranges));
        let mut turn = self.turn();
        let entered = (self.host.ticks)();
        turn.catch_up();
        // An import nothing kept is exported and imported by the driver
        // after the turn: those host kernel calls wait for the boot
        // processor, and no other connection's call should wait with them.
        let stack = self.outside_stack.load(Ordering::Acquire);
        let mut prepared = None;
        let mut away = 0;
        if stack != 0
            && let Some(outside) = turn.device().import_outside(ranges)
        {
            drop(turn);
            let left = (self.host.ticks)();
            prepared = Some(self.outside(stack, || outside.prepare_import(ranges)));
            turn = self.turn();
            away = (self.host.ticks)().wrapping_sub(left);
            turn.catch_up();
        }
        let mut imported = None;
        (self.host.run)(self.host.stack, &mut || {
            imported = Some(match prepared.take() {
                // An import the driver refused, or a device that closed.
                Some(Err(error)) => Err(error.into()),
                Some(Ok(made)) => turn.import_with(connection, ranges, token, made),
                None => turn.import(connection, ranges, token),
            });
        });
        let outside = self.after_turn(&mut turn);
        drop(turn);
        let imported = imported.expect("the platform runs what it is given");
        // Frees the turn let go of, after it too.
        if let Some((outside, stack)) = outside {
            if outside.frees_pending() {
                self.outside(stack, || outside.run_frees());
            }
            self.ask_upkeep(&*outside);
        }
        // The kext's import holds the turn as a frontend call does, and its
        // host kernel calls are its own in the platform's count
        // (`GPU CALLS`, 0xff01 and 0xff02).
        let left = (self.host.ticks)();
        (self.host.served)(Served {
            operation: if again {
                IMPORT_AGAIN_OPERATION
            } else {
                IMPORT_OPERATION
            },
            status: imported
                .as_ref()
                .map_or_else(|fault| fault.status, |_| Status::Ok),
            waited: entered.wrapping_sub(rang),
            // The driver work outside the turn held nothing.
            held: left.wrapping_sub(entered).wrapping_sub(away),
            progress: None,
            phases: None,
            compiled: 0,
            deferrals: 0,
            longest_wait: entered.wrapping_sub(rang),
            gave_up: false,
            // An import that met a lost device is a real loss, not a stale
            // connection's refusal.
            lost: imported
                .as_ref()
                .err()
                .is_some_and(|fault| fault.status == Status::DeviceLost),
        });
        imported.map_err(|fault| {
            let bytes: u64 = ranges.iter().map(|range| range.bytes).sum();
            (self.host.report)(&alloc::format!(
                "{fault} in an import of {} ranges, {bytes} bytes",
                ranges.len()
            ));
            fault.reason
        })
    }

    fn retired(&self) -> Option<NonZeroU64> {
        self.call(|service| service.retired())
    }

    fn quiesced(&self) -> bool {
        self.call(|service| service.quiesced())
    }

    fn signaled(&self) -> bool {
        // Whichever processor advances the gate notices what the GPU
        // finished, as soon as it wrote the marker.
        self.publish_marker();
        self.completed.swap(false, Ordering::Acquire)
    }

    fn awaits_completion(&self) -> bool {
        SharedService::awaits_completion(self)
    }

    fn bundle(&self, report: BundleReport) {
        (self.host.bundle)(report);
    }

    fn dropped(&self, reason: &'static str) {
        (self.host.report)(reason);
    }
}

/// The device's compiler, when it is the AIR compiler, whose compilations
/// can run outside the lock.
fn air<C: Compiler + 'static>(compiler: &mut C) -> Option<&mut AirCompiler> {
    (compiler as &mut dyn Any).downcast_mut::<AirCompiler>()
}

/// Makes `compiler` keep what it reflects and compiles for the boot; a warm
/// boot deserializes the NIR the pipeline store kept, and an evicted
/// compilation of this boot what the store took from it.
fn keep_compilations(compiler: &mut AirCompiler) {
    compiler.keep_compilations(compiler::NIR_BUDGET);
    #[cfg(feature = "metal-vulkan")]
    {
        use crate::metal::native::pipeline_store;
        compiler.persist(
            pipeline_store::stored_nir(),
            pipeline_store::add_nir,
            pipeline_store::recall_nir,
        );
    }
}

/// The call record at `record`, unless it is out of the caller's reach.
fn read_call(record: u64, caller: &mut dyn CallerMemory) -> Option<GateCall> {
    read_record(record, caller).ok()
}

/// The call record at `record`, or why it is out of the caller's reach.
fn read_record(record: u64, caller: &mut dyn CallerMemory) -> Result<GateCall, CallerFault> {
    let mut raw = [0; size_of::<GateCall>()];
    caller.read(record, &mut raw)?;
    Ok(wire::read(&raw).expect("a record of its own size"))
}

/// Whether `call` creates a pipeline or a texture or
/// commits commands, whose compilations and new textures' kernel memory
/// may be made outside the lock, or creates a buffer or a heap: nothing
/// it does before it defers stays.
/// A commit's replay compiles the variants its draws and dispatches
/// need, and its command buffer is discarded when it defers one; once
/// replay changes an indirect command buffer, it compiles in its turn
/// ([`Compiler::stop_deferring`]).
fn defers(call: &GateCall) -> bool {
    [
        Operation::NewSourceLibrary,
        Operation::NewStitchedLibrary,
        Operation::NewFunction,
        Operation::FunctionBindings,
        Operation::ArgumentLayout,
        Operation::NewRenderPipeline,
        Operation::NewMeshPipeline,
        Operation::NewComputePipeline,
        Operation::NewTilePipeline,
        Operation::NewTexture,
        // Each allocates first and keeps nothing when that fails, so
        // one whose kernel allocation was withdrawn is made again.
        Operation::NewBuffer,
        Operation::NewHeap,
        Operation::Commit,
    ]
    .iter()
    .any(|operation| operation.raw() == call.operation)
}

/// Completes `call` at `record` as `Pending`, with no reason: whether the
/// record took it.
fn answer_pending(
    record: u64,
    call: GateCall,
    caller: &mut dyn CallerMemory,
) -> Result<(), CallerFault> {
    answer(record, call, Status::Pending, caller)
}

/// Completes `call` at `record` with `status` and no reason: whether the
/// record took it.
fn answer(
    record: u64,
    mut call: GateCall,
    status: Status,
    caller: &mut dyn CallerMemory,
) -> Result<(), CallerFault> {
    call.status = status.raw();
    call.reason_length = 0;
    let mut raw = [0; size_of::<GateCall>()];
    wire::write(&call, &mut raw).expect("a record of its own size");
    caller.write(record, &raw)
}

/// [`answer`] with a fault's reason, as the service answers any refused
/// call: a read-back whose submission was refused must name why.
fn answer_fault(
    record: u64,
    mut call: GateCall,
    fault: wire::Fault,
    caller: &mut dyn CallerMemory,
) -> Result<(), CallerFault> {
    let reason = fault.reason.as_bytes();
    call.status = fault.status.raw();
    call.reason_length = reason.len() as u64;
    if !reason.is_empty() && call.reason.length >= call.reason_length {
        caller.write(call.reason.address, reason)?;
    }
    let mut raw = [0; size_of::<GateCall>()];
    wire::write(&call, &mut raw).expect("a record of its own size");
    caller.write(record, &raw)
}

/// The caller's memory for a run that may defer a compilation: once one is
/// deferred, the run's writes, which only answer the deferral, are dropped,
/// as the call runs again.
struct Deferrable<'a> {
    caller: &'a mut dyn CallerMemory,
    lock: Option<&'a CompileLock>,
}

impl CallerMemory for Deferrable<'_> {
    fn read(&mut self, address: u64, buffer: &mut [u8]) -> Result<(), CallerFault> {
        self.caller.read(address, buffer)
    }

    fn write(&mut self, address: u64, data: &[u8]) -> Result<(), CallerFault> {
        if self.lock.is_some_and(CompileLock::deferred) {
            return Ok(());
        }
        self.caller.write(address, data)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metal::{
        device::fixture::{MockBackend, device_on},
        service::identity::DeviceEpoch,
    };

    const HOST: ServiceHost = ServiceHost {
        relax: || panic!("nothing waits"),
        relax_within: || panic!("nothing waits"),
        stack: 0x4000,
        run: |_, call| call(),
        loss: || {},
        report: |_| {},
        trace: |_| {},
        trace_enabled: false,
        note: |_| {},
        ticks: || 7,
        served: |_| {},
        wake: || {},
        bundle: |_| {},
        job_waiting: || {},
    };

    fn shared() -> SharedService<MockBackend, crate::metal::device::fixture::MockCompiler> {
        let service = Service::new(
            device_on(MockBackend::new()),
            DeviceEpoch::from_registered(NonZeroU64::MIN),
        );
        SharedService::new(service, HOST)
    }

    #[test]
    fn a_waiter_publishes_completion_while_a_call_holds_the_service() {
        let shared = shared();
        shared.publishable.store(true, Ordering::Release);
        shared.submitted.store(3, Ordering::Release);
        let timeline = shared.timeline.fetch_add(1, Ordering::AcqRel) + 1;
        let held = shared.try_turn().unwrap();
        // Another timeline's waiter, and one past what was submitted.
        shared.completed_through(timeline + 1, 2);
        assert!(!shared.signaled());
        shared.completed_through(timeline, 5);
        assert!(shared.signaled());
        assert_eq!(shared.reached.load(Ordering::Acquire), 3);
        assert_eq!(shared.early[3].0.load(Ordering::Acquire), 3);
        // An older point publishes nothing more.
        shared.completed_through(timeline, 2);
        assert!(!shared.signaled());
        assert!(shared.stale.load(Ordering::Acquire));
        drop(held);
    }

    #[test]
    fn only_unpublished_submissions_await_completion() {
        let shared = shared();
        // Idle: nothing submitted past what was published.
        assert!(!shared.awaits_completion());
        shared.submitted.store(3, Ordering::Release);
        assert!(shared.awaits_completion());
        shared.reached.store(3, Ordering::Release);
        assert!(!shared.awaits_completion());
        // A known loss needs no look.
        shared.submitted.store(4, Ordering::Release);
        shared.reached.store(POLL_UNAVAILABLE, Ordering::Release);
        assert!(!shared.awaits_completion());
    }

    #[test]
    fn without_coherent_memory_completion_waits_for_a_turn() {
        let shared = shared();
        shared.publishable.store(false, Ordering::Release);
        shared.submitted.store(3, Ordering::Release);
        let timeline = shared.timeline.fetch_add(1, Ordering::AcqRel) + 1;
        let held = shared.try_turn().unwrap();
        shared.completed_through(timeline, 3);
        assert!(!shared.signaled());
        assert_eq!(shared.reached.load(Ordering::Acquire), 0);
        drop(held);
    }

    /// A job's completion is published before another processor can take
    /// the next job: the next job stays marked running while it runs, so a
    /// call parked on it is still answered `Pending` and its job is not
    /// queued a second time.
    #[test]
    fn a_finished_job_leaves_the_next_job_marked_running() {
        extern crate std;
        use std::{
            sync::{Mutex, OnceLock},
            thread::JoinHandle,
            time::{Duration, Instant},
        };
        type Mock = SharedService<MockBackend, crate::metal::device::fixture::MockCompiler>;
        static SHARED: OnceLock<Arc<Mock>> = OnceLock::new();
        static FIRST_RAN: AtomicBool = AtomicBool::new(false);
        static SECOND_RUNS: AtomicBool = AtomicBool::new(false);
        static SECOND_MAY_END: AtomicBool = AtomicBool::new(false);
        static SECOND: Mutex<Option<JoinHandle<()>>> = Mutex::new(None);
        /// Whether `done` came true within `within`.
        fn within(within: Duration, done: impl Fn() -> bool) -> bool {
            let started = Instant::now();
            while !done() {
                if started.elapsed() > within {
                    return false;
                }
                std::thread::yield_now();
            }
            true
        }
        const LONG: Duration = Duration::from_secs(10);
        // The first reading after the first job ran: another processor
        // tries to take the second job, and is given a short while to.
        fn ticks() -> u64 {
            if FIRST_RAN.swap(false, Ordering::AcqRel) {
                let shared = SHARED.get().unwrap().clone();
                let second = std::thread::spawn(move || {
                    assert!(
                        within(LONG, || shared.run_job(0, 0).is_some()),
                        "the second job never ran"
                    );
                });
                *SECOND.lock().unwrap() = Some(second);
                within(Duration::from_millis(50), || {
                    SECOND_RUNS.load(Ordering::Acquire)
                });
            }
            7
        }
        let service = Service::new(
            device_on(MockBackend::new()),
            DeviceEpoch::from_registered(NonZeroU64::MIN),
        );
        let shared = Arc::new(SharedService::new(service, ServiceHost { ticks, ..HOST }));
        assert!(SHARED.set(shared.clone()).is_ok());
        shared.set_compile_stack(1);
        shared.jobs.with(|jobs| {
            jobs.queued.push_back((
                Job::new([1; 32], Owner::Compiler, || {
                    FIRST_RAN.store(true, Ordering::Release);
                    Box::new(())
                }),
                0,
            ));
            jobs.queued.push_back((
                Job::new([2; 32], Owner::Compiler, || {
                    SECOND_RUNS.store(true, Ordering::Release);
                    assert!(within(LONG, || SECOND_MAY_END.load(Ordering::Acquire)));
                    Box::new(())
                }),
                0,
            ));
        });
        assert!(shared.run_job(0, 0).is_some());
        assert!(
            within(LONG, || SECOND_RUNS.load(Ordering::Acquire)),
            "the second job never started"
        );
        let running = shared.jobs.with(|jobs| jobs.running);
        SECOND_MAY_END.store(true, Ordering::Release);
        let second = SECOND.lock().unwrap().take().unwrap();
        second.join().unwrap();
        assert_eq!(running, Some([2; 32]));
        shared.jobs.with(|jobs| {
            assert_eq!(jobs.running, None);
            assert_eq!(jobs.done.len(), 2);
        });
    }

    /// italiano's stall: one call parked since tick 100 on a job queued
    /// behind a long one that runs, another since tick 400 on the running
    /// one, a third on a job that already ran. The longest wait is the
    /// first's, then the second's once the queued job is gone, and none
    /// once nothing it waits for remains.
    #[test]
    fn the_longest_parked_wait_counts_calls_whose_job_has_yet_to_run() {
        let shared = shared();
        let parked = |key: u8, at: u64| Parked {
            connection: 1,
            record: u64::from(key),
            operation: 0x301,
            request: 0,
            key: [key; 32],
            at,
            tried: None,
        };
        assert_eq!(shared.longest_parked_wait(1_000), 0);
        shared.jobs.with(|jobs| {
            jobs.running = Some([1; 32]);
            jobs.queued
                .push_back((Job::new([2; 32], Owner::Backend, || Box::new(())), 100));
            jobs.parked.push_back(parked(2, 100));
            jobs.parked.push_back(parked(1, 400));
            jobs.parked.push_back(parked(3, 50));
        });
        assert_eq!(shared.longest_parked_wait(1_000), 900);
        // A clock read behind a call's park counts no wait.
        assert_eq!(shared.longest_parked_wait(90), 0);
        shared.jobs.with(|jobs| jobs.queued.clear());
        assert_eq!(shared.longest_parked_wait(1_000), 600);
        shared.jobs.with(|jobs| jobs.running = None);
        assert_eq!(shared.longest_parked_wait(1_000), 0);
    }

    #[test]
    fn a_deferred_run_writes_nothing_to_its_caller() {
        struct Writes(u32);
        impl CallerMemory for Writes {
            fn read(&mut self, _: u64, _: &mut [u8]) -> Result<(), CallerFault> {
                Ok(())
            }
            fn write(&mut self, _: u64, _: &[u8]) -> Result<(), CallerFault> {
                self.0 += 1;
                Ok(())
            }
        }
        let lock = CompileLock::new_for_tests();
        let mut writes = Writes(0);
        let mut deferrable = Deferrable {
            caller: &mut writes,
            lock: Some(&lock),
        };
        deferrable.write(0, &[1]).unwrap();
        lock.set_deferred_for_tests(true);
        deferrable.write(0, &[1]).unwrap();
        assert_eq!(writes.0, 1);
    }
}
