//! `--profile`'s GPU time per pass, from the command buffers' timestamps.
//!
//! Without the profile a command buffer marks the ends of its first
//! [`PASS_MARKS`](super::queue) passes and dispatch groups. With it, it
//! marks up to [`PROFILE_MARKS`] times: also wherever its work changes kind
//! (a render pass, a dispatch group, a texel conversion, a transfer, the
//! device's own kernels), so a pass's start and end conversions and the
//! copies around it are timed apart from its draws. A mark between two kinds
//! of work the GPU would have overlapped serializes them, so the profile's
//! totals are an upper bound of what the work costs without it.
//!
//! The spans are summed per beat by what they did: their kind, the entry
//! points of the pipelines they bound, and for a render pass the first
//! attachment's size, format and memory. [`PassTimes`] makes the
//! `GPU PASSES` line of the most expensive ones, with per command buffer
//! counts of submissions, passes and copies, and the `GPU SAMPLED` line of
//! what the longest render pass of each samples ([`PassNote`]).
use crate::metal::{
    pixel_format::PixelFormat,
    vulkan::{AttachmentLoadOp, AttachmentStoreOp, command::Command},
};
use alloc::{collections::BTreeMap, string::String, vec::Vec};
use core::{
    fmt,
    sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering},
};

/// Marks a command buffer's timestamps make under the profile.
pub(super) const PROFILE_MARKS: u32 = 1022;

/// Distinct entries a beat keeps; later new ones are summed as `other`.
const MAX_ENTRIES: usize = 512;

/// Entries the line shows.
const SHOWN: usize = 8;

/// Textures a pass note keeps; it counts those past them.
pub(super) const NOTED_TEXTURES: usize = 6;

static PROFILE: AtomicBool = AtomicBool::new(false);

/// A short lock for the diagnostic records below: their related atomics are
/// read and reset as one snapshot, never as a mixed old/new record. The
/// sections hold only a few atomic operations, no call or allocation.
struct Spin(AtomicBool);

impl Spin {
    const fn new() -> Self {
        Self(AtomicBool::new(false))
    }

    fn lock(&self) -> SpinGuard<'_> {
        while self
            .0
            .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            core::hint::spin_loop();
        }
        SpinGuard(&self.0)
    }
}

struct SpinGuard<'a>(&'a AtomicBool);

impl Drop for SpinGuard<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

/// Stela: the entry point a compile job key names, so a slow slice's key
/// names the shader it was compiling. Keys hold the first eight bytes; names
/// hold up to 60 bytes plus a terminator. Slots are fixed: no allocation on
/// a compile's path or on the report path.
const JOB_ENTRIES: usize = 128;
const JOB_NAME: usize = 64;
static JOB_KEYS: [AtomicU64; JOB_ENTRIES] = [const { AtomicU64::new(0) }; JOB_ENTRIES];
static JOB_NAMES: [[AtomicU8; JOB_NAME]; JOB_ENTRIES] =
    [const { [const { AtomicU8::new(0) }; JOB_NAME] }; JOB_ENTRIES];

/// Notes that compile job `key` is for shader `entry`.
pub fn note_job_entry(key: [u8; 32], entry: &str) {
    let prefix = u64::from_le_bytes(key[..8].try_into().unwrap());
    if prefix == 0 {
        return;
    }
    let _held = SURFACE_LOCK.lock();
    let mut slot = (prefix as usize) % JOB_ENTRIES;
    for _ in 0..JOB_ENTRIES {
        let known = JOB_KEYS[slot].load(Ordering::Relaxed);
        if known == 0 || known == prefix {
            break;
        }
        slot = (slot + 1) % JOB_ENTRIES;
    }
    JOB_KEYS[slot].store(prefix, Ordering::Relaxed);
    let bytes = entry.as_bytes();
    let len = bytes.len().min(JOB_NAME - 1);
    for (at, byte) in JOB_NAMES[slot]
        .iter()
        .zip(bytes[..len].iter().chain(core::iter::once(&0u8)))
    {
        at.store(*byte, Ordering::Relaxed);
    }
}

/// The shader entry named by compile job `key`, if known.
pub fn entry_of(key: [u8; 32]) -> Option<[u8; JOB_NAME]> {
    let prefix = u64::from_le_bytes(key[..8].try_into().unwrap());
    let mut slot = (prefix as usize) % JOB_ENTRIES;
    for _ in 0..JOB_ENTRIES {
        let known = JOB_KEYS[slot].load(Ordering::Relaxed);
        if known == prefix {
            let mut name = [0u8; JOB_NAME];
            for (at, byte) in name.iter_mut().zip(&JOB_NAMES[slot]) {
                *at = byte.load(Ordering::Relaxed);
            }
            return Some(name);
        }
        if known == 0 {
            return None;
        }
        slot = (slot + 1) % JOB_ENTRIES;
    }
    None
}

/// Stela: the compile phase the running job is in, for `STELA SLICE OVER`.
/// `note_compile_phase` records the phase a phase boundary just finished, and
/// `install_pending_phase` installs it at the next slice point, which is the
/// start of the following phase. Names hold up to 30 bytes plus a terminator.
const PHASE_NAME: usize = 32;
static PHASE_PENDING: [AtomicU8; PHASE_NAME] = [const { AtomicU8::new(0) }; PHASE_NAME];
static PHASE_CURRENT: [AtomicU8; PHASE_NAME] = [const { AtomicU8::new(0) }; PHASE_NAME];

/// Notes the AIR phase that just finished, to be installed at its next slice
/// point (the start of the following phase).
pub fn note_compile_phase(name: &str) {
    let bytes = name.as_bytes();
    let len = bytes.len().min(PHASE_NAME - 1);
    for (at, byte) in PHASE_PENDING
        .iter()
        .zip(bytes[..len].iter().chain(core::iter::once(&0u8)))
    {
        at.store(*byte, Ordering::Relaxed);
    }
}

/// Installs a pending phase name as the current one at a slice point.
pub fn install_pending_phase() {
    if PHASE_PENDING[0].load(Ordering::Relaxed) == 0 {
        return;
    }
    for (at, byte) in PHASE_CURRENT.iter().zip(&PHASE_PENDING) {
        at.store(byte.load(Ordering::Relaxed), Ordering::Relaxed);
    }
    PHASE_PENDING[0].store(0, Ordering::Relaxed);
}

/// The compile phase at the current slice point, or an empty name.
pub fn current_phase() -> [u8; PHASE_NAME] {
    let mut name = [0u8; PHASE_NAME];
    for (at, byte) in name.iter_mut().zip(&PHASE_CURRENT) {
        *at = byte.load(Ordering::Relaxed);
    }
    name
}

/// Stela: which IOSurface a texture's handle names, as the guest's
/// `SurfaceUse` reports it, for matching sampled textures and render targets
/// to the surfaces the display reads. Keys hold `texture handle + 1`; values
/// hold `surface | seed << 32`. Slots are fixed so this needs no allocation
/// on the commit or report paths.
const SURFACE_SLOTS: usize = 256;
static SURFACE_KEYS: [AtomicU64; SURFACE_SLOTS] = [const { AtomicU64::new(0) }; SURFACE_SLOTS];
static SURFACE_VALUES: [AtomicU64; SURFACE_SLOTS] = [const { AtomicU64::new(0) }; SURFACE_SLOTS];
static SURFACE_REPORTED: [AtomicU64; SURFACE_SLOTS] = [const { AtomicU64::new(0) }; SURFACE_SLOTS];
static SURFACE_LOCK: Spin = Spin::new();

/// Notes that texture `texture` lies in IOSurface `surface` at `seed`.
pub fn note_surface(texture: u32, surface: u32, seed: u32) {
    if surface == 0 {
        return;
    }
    let key = u64::from(texture) + 1;
    let value = u64::from(surface) | (u64::from(seed) << 32);
    let _held = SURFACE_LOCK.lock();
    let mut empty = usize::MAX;
    for index in 0..SURFACE_SLOTS {
        let known = SURFACE_KEYS[index].load(Ordering::Relaxed);
        if known == key {
            SURFACE_VALUES[index].store(value, Ordering::Release);
            return;
        }
        if known == 0 && empty == usize::MAX {
            empty = index;
        }
    }
    let index = if empty == usize::MAX {
        (texture as usize) % SURFACE_SLOTS
    } else {
        empty
    };
    SURFACE_VALUES[index].store(value, Ordering::Release);
    SURFACE_KEYS[index].store(key, Ordering::Release);
}

/// The IOSurface and seed a texture handle was last reported in.
pub fn surface_of(texture: u32) -> Option<(u32, u32)> {
    let key = u64::from(texture) + 1;
    for index in 0..SURFACE_SLOTS {
        if SURFACE_KEYS[index].load(Ordering::Acquire) == key {
            let value = SURFACE_VALUES[index].load(Ordering::Acquire);
            let surface = value as u32;
            if surface != 0 {
                return Some((surface, (value >> 32) as u32));
            }
        }
    }
    None
}

/// The newest seed the guest reported for `surface`, across every texture
/// over it, or `None` when none reported it.
pub fn seed_of_surface(surface: u32) -> Option<u32> {
    let _held = SURFACE_LOCK.lock();
    let mut seed = None;
    for index in 0..SURFACE_SLOTS {
        if SURFACE_KEYS[index].load(Ordering::Relaxed) == 0 {
            continue;
        }
        let value = SURFACE_VALUES[index].load(Ordering::Relaxed);
        if value as u32 != surface {
            continue;
        }
        let now = (value >> 32) as u32;
        seed = Some(seed.map_or(now, |known: u32| known.max(now)));
    }
    seed
}

/// `GPU SURFACES`'s line since the last call: each texture-to-surface pair
/// whose mapping or seed changed, or empty while none changed.
pub fn take_surface_line() -> String {
    use core::fmt::Write as _;
    let mut line = String::new();
    let _held = SURFACE_LOCK.lock();
    for index in 0..SURFACE_SLOTS {
        let key = SURFACE_KEYS[index].load(Ordering::Relaxed);
        if key == 0 {
            continue;
        }
        let value = SURFACE_VALUES[index].load(Ordering::Relaxed);
        if SURFACE_REPORTED[index].load(Ordering::Relaxed) == value {
            continue;
        }
        SURFACE_REPORTED[index].store(value, Ordering::Relaxed);
        if !line.is_empty() {
            line.push(' ');
        }
        let _ = write!(
            line,
            "tex={}:surface={}/seed={}",
            key - 1,
            value as u32,
            (value >> 32) as u32
        );
    }
    line
}

/// Stela: the two-plane conversions since the last beat, and the last
/// IOSurface pass that stored one, reported as `GPU EXTENDED`. The display's
/// main surface is a two-plane XR10 one, and the panel stayed black: these
/// say whether an encode ran and where it wrote, without `--profile` or GPU
/// timestamps.
static CONVERSIONS: [AtomicU64; 4] = [
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
];
static CONVERSION_TEXELS: [AtomicU64; 4] = [
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
];
static LAST_SURFACE: AtomicU64 = AtomicU64::new(u64::MAX);
static LAST_COLOR: AtomicU64 = AtomicU64::new(0);
static LAST_ALPHA: AtomicU64 = AtomicU64::new(0);
static LAST_ROWS: AtomicU64 = AtomicU64::new(0);
static LAST_FLAGS: AtomicU64 = AtomicU64::new(0);
static LAST_ENCODING: AtomicU64 = AtomicU64::new(0);
static ENC_SURFACE: AtomicU64 = AtomicU64::new(0);
static ENC_STORES: AtomicU64 = AtomicU64::new(0);
static ENC_CONVERSIONS: AtomicU64 = AtomicU64::new(0);
static ENC_ZERO: AtomicU64 = AtomicU64::new(0);
static CONVERSION_LOCK: Spin = Spin::new();

/// Notes the end of a pass over the named extended-range IOSurface for the
/// profile's report: whether its store action made it store, and how many
/// conversions it ran (zero when the encode was skipped). Which copy the
/// display takes is device state published at commit, not this recorder's.
pub fn note_encode(surface: u32, _copy: u64, stores: bool, conversions: u32) {
    // The record and the zero count are one update: a snapshot reads them
    // together, and the zero count drains with them.
    let _held = CONVERSION_LOCK.lock();
    ENC_SURFACE.store(u64::from(surface), Ordering::Relaxed);
    ENC_STORES.store(u64::from(stores), Ordering::Relaxed);
    ENC_CONVERSIONS.store(u64::from(conversions), Ordering::Relaxed);
    if conversions == 0 {
        ENC_ZERO.fetch_add(1, Ordering::Relaxed);
    }
}

static BUF_IMPORTED: AtomicU64 = AtomicU64::new(0);
static BUF_BYTES: AtomicU64 = AtomicU64::new(0);

/// Notes the buffer behind an IOSurface texture: whether it is the guest's
/// imported memory (which the display scans) or an allocation of the
/// device's own (which the display never sees).
pub fn note_buffer(imported: bool, bytes: u64) {
    let _held = CONVERSION_LOCK.lock();
    BUF_IMPORTED.store(u64::from(imported), Ordering::Relaxed);
    BUF_BYTES.store(bytes, Ordering::Relaxed);
}

/// Notes one conversion of the extended-plane encode/decode path: `decoded`
/// before a pass, `direct`, `copied` (staged through the device copy) or
/// `stamped` (only the tiles the pass drew) after it, of `texels`.
pub fn note_conversion(decoded: bool, staged: bool, stamped: bool, texels: u32) {
    let index = if decoded {
        0
    } else if staged {
        2
    } else if stamped {
        3
    } else {
        1
    };
    let _held = CONVERSION_LOCK.lock();
    CONVERSIONS[index].fetch_add(1, Ordering::Relaxed);
    CONVERSION_TEXELS[index].fetch_add(u64::from(texels), Ordering::Relaxed);
}

/// Notes the last extended-range IOSurface pass *planned*: `surface` (zero
/// when the guest named none), the plane addresses and rows the pass is to
/// store into, and what it loads, stores and considers current. The
/// destination is planned here; the encode fields of the report come from
/// [`note_encode`] at the pass's end, so each group is labelled for what it
/// is rather than read as one pass's pair.
#[allow(clippy::too_many_arguments)]
pub fn note_extended(
    surface: u32,
    color: u64,
    alpha: u64,
    color_bytes_per_row: u32,
    alpha_bytes_per_row: u32,
    loads: bool,
    stores: bool,
    settled: bool,
    current: bool,
    copy: bool,
    encoding: u32,
) {
    // One pass's record, stored as a unit: the reporter never pairs one
    // pass's surface with another's addresses or rows.
    let _held = CONVERSION_LOCK.lock();
    LAST_SURFACE.store(u64::from(surface), Ordering::Relaxed);
    LAST_COLOR.store(color, Ordering::Relaxed);
    LAST_ALPHA.store(alpha, Ordering::Relaxed);
    LAST_ROWS.store(
        u64::from(color_bytes_per_row) | u64::from(alpha_bytes_per_row) << 32,
        Ordering::Relaxed,
    );
    LAST_FLAGS.store(
        u64::from(loads)
            | u64::from(stores) << 1
            | u64::from(settled) << 2
            | u64::from(current) << 3
            | u64::from(copy) << 4,
        Ordering::Relaxed,
    );
    LAST_ENCODING.store(u64::from(encoding), Ordering::Relaxed);
}

/// `GPU EXTENDED`'s line since the last call, or the empty string while
/// nothing converted.
pub fn take_extended_line() -> alloc::string::String {
    // Every counter and every metadata record is read under one lock, so
    // the line pairs one pass's surface with its own addresses, rows and
    // encode, never with another pass's.
    let (
        decoded,
        direct,
        copied,
        stamped,
        decoded_texels,
        direct_texels,
        copied_texels,
        stamped_texels,
        encode_zero,
        rows,
        flags,
        surface,
        color,
        alpha,
        encoding,
        encode_surface,
        encode_stores,
        encode_conversions,
        buffer_imported,
        buffer_bytes,
    ) = {
        let _held = CONVERSION_LOCK.lock();
        (
            CONVERSIONS[0].swap(0, Ordering::Relaxed),
            CONVERSIONS[1].swap(0, Ordering::Relaxed),
            CONVERSIONS[2].swap(0, Ordering::Relaxed),
            CONVERSIONS[3].swap(0, Ordering::Relaxed),
            CONVERSION_TEXELS[0].swap(0, Ordering::Relaxed),
            CONVERSION_TEXELS[1].swap(0, Ordering::Relaxed),
            CONVERSION_TEXELS[2].swap(0, Ordering::Relaxed),
            CONVERSION_TEXELS[3].swap(0, Ordering::Relaxed),
            ENC_ZERO.swap(0, Ordering::Relaxed),
            LAST_ROWS.load(Ordering::Relaxed),
            LAST_FLAGS.load(Ordering::Relaxed),
            LAST_SURFACE.load(Ordering::Relaxed),
            LAST_COLOR.load(Ordering::Relaxed),
            LAST_ALPHA.load(Ordering::Relaxed),
            LAST_ENCODING.load(Ordering::Relaxed),
            ENC_SURFACE.load(Ordering::Relaxed),
            ENC_STORES.load(Ordering::Relaxed),
            ENC_CONVERSIONS.load(Ordering::Relaxed),
            BUF_IMPORTED.load(Ordering::Relaxed),
            BUF_BYTES.load(Ordering::Relaxed),
        )
    };
    if decoded | direct | copied | stamped | encode_zero == 0
        && decoded_texels | direct_texels | copied_texels | stamped_texels == 0
    {
        return alloc::string::String::new();
    }
    alloc::format!(
        "decoded={decoded}/{decoded_texels} direct={direct}/{direct_texels} \
         copied={copied}/{copied_texels} stamped={stamped}/{stamped_texels} \
         planned_surface={surface} planned_color={color:#x} planned_alpha={alpha:#x} \
         planned_color_bpr={} planned_alpha_bpr={} \
         loads={} stores={} settled={} current={} copy={} encoding={} \
         encode_surface={encode_surface} encode_stores={} encode_conversions={} \
         encode_zero={encode_zero} last_buffer_imported={} last_buffer_bytes={}",
        rows as u32,
        (rows >> 32) as u32,
        flags & 1 != 0,
        flags & 2 != 0,
        flags & 4 != 0,
        flags & 8 != 0,
        flags & 16 != 0,
        encoding as u32,
        encode_stores != 0,
        encode_conversions,
        buffer_imported != 0,
        buffer_bytes,
    )
}

/// Turns the per-pass timing on for every device, for `--profile`.
pub fn set_pass_profile(on: bool) {
    PROFILE.store(on, Ordering::Relaxed);
}

/// Whether `--profile` asked for per-pass timing.
pub fn pass_profile() -> bool {
    PROFILE.load(Ordering::Relaxed)
}

/// What kind of work a span between marks did.
#[derive(Clone, Copy, Debug, Default, Eq, Ord, PartialEq, PartialOrd)]
pub enum SpanKind {
    /// Barriers, resets, timestamps: nothing of its own.
    #[default]
    None,
    /// A render pass instance and its draws.
    Render,
    /// Dispatches, including a pass's tile dispatches.
    Compute,
    /// The store texels kernel: a texture of another encoding filled from
    /// a buffer, such as a pass's start decoding an IOSurface's planes.
    StoreTexels,
    /// The load texels kernel: such a texture copied out to a buffer, such
    /// as a pass's end encoding the planes.
    LoadTexels,
    /// The device's other kernels: resolves, block decodes, averaging,
    /// query accumulation.
    Internal,
    /// Copies, blits, clears and fills.
    Transfer,
}

impl SpanKind {
    /// The kind of `command`'s work; [`SpanKind::None`] for commands that
    /// only order, bind or set state.
    pub fn of(command: &Command) -> Self {
        match command {
            Command::BeginRendering(_)
            | Command::EndRendering
            | Command::Draw { .. }
            | Command::DrawIndexed { .. }
            | Command::DrawIndirect { .. }
            | Command::DrawIndexedIndirect { .. }
            | Command::DrawMeshTasks(_)
            | Command::DrawMeshTasksIndirect { .. } => Self::Render,
            Command::Dispatch(_) | Command::DispatchIndirect { .. } => Self::Compute,
            Command::StoreTexels { .. } => Self::StoreTexels,
            Command::LoadTexels { .. } => Self::LoadTexels,
            Command::AccumulateResults { .. }
            | Command::SelectCommands { .. }
            | Command::ResolveDraws { .. }
            | Command::ResolveDispatches { .. }
            | Command::DecodeBlocks { .. }
            | Command::ReorderBlocks { .. }
            | Command::Compose { .. }
            | Command::AverageSamples { .. } => Self::Internal,
            Command::CopyBuffer { .. }
            | Command::CopyBufferRegions { .. }
            | Command::CopyBufferToImage { .. }
            | Command::CopyImageToBuffer { .. }
            | Command::CopyImage { .. }
            | Command::BlitImage { .. }
            | Command::ClearColorImage { .. }
            | Command::FillBuffer { .. }
            | Command::CopyQueryResults { .. } => Self::Transfer,
            _ => Self::None,
        }
    }

    pub const fn name(self) -> &'static str {
        match self {
            Self::None => "idle",
            Self::Render => "render",
            Self::Compute => "compute",
            Self::StoreTexels => "store_texels",
            Self::LoadTexels => "load_texels",
            Self::Internal => "internal",
            Self::Transfer => "transfer",
        }
    }
}

/// Texels a copy or conversion command moves, and whether it copies a
/// whole image region or converts texels (the copies the line counts).
pub fn copied_texels(command: &Command) -> Option<u64> {
    let volume = |extent: [u32; 3]| extent.iter().map(|&side| u64::from(side)).product::<u64>();
    match command {
        Command::CopyImage { regions, .. } => {
            Some(regions.iter().map(|region| volume(region.extent)).sum())
        }
        Command::BlitImage { regions, .. } => Some(
            regions
                .iter()
                .map(|region| {
                    let [low, high] = region.dst_bounds;
                    (0..3)
                        .map(|axis| u64::from(high[axis].abs_diff(low[axis])))
                        .product::<u64>()
                })
                .sum(),
        ),
        Command::CopyBufferToImage { region, .. } | Command::CopyImageToBuffer { region, .. } => {
            Some(volume(region.extent))
        }
        Command::StoreTexels { count, .. } | Command::LoadTexels { count, .. } => {
            Some(u64::from(*count))
        }
        _ => None,
    }
}

/// Where a render pass's first attachment's texels are.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TargetMemory {
    /// An optimally tiled image of the device's own.
    Optimal,
    /// A linear image in a buffer's memory the CPU reaches through its
    /// cache: system memory, which the GPU reaches across the bus.
    LinearShared,
    /// A linear image in write-combined CPU-visible memory, normally
    /// device memory behind the BAR.
    LinearWriteCombined,
    /// A linear image in a private buffer's device memory.
    LinearPrivate,
    /// An IOSurface's extended-range planes, rendered in a working image
    /// that the pass's start and end convert.
    Planes,
}

impl TargetMemory {
    pub const fn name(self) -> &'static str {
        match self {
            Self::Optimal => "optimal",
            Self::LinearShared => "linear-sys",
            Self::LinearWriteCombined => "linear-wc",
            Self::LinearPrivate => "linear-vram",
            Self::Planes => "planes",
        }
    }
}

/// A render pass's first attachment, as the line names it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TargetInfo {
    pub format: PixelFormat,
    pub memory: TargetMemory,
    /// Stela diagnostics: the IOSurface the attachment lies in and the seed
    /// the guest saw encoding the pass, when the pass names one.
    pub surface: Option<(u32, u32)>,
    /// Stela diagnostics: the texture the attachment renders into, which
    /// names a target that lies in no named surface (the layer textures the
    /// WindowServer composes from, for one).
    pub id: Option<u32>,
}

/// A texture a render pass binds for its functions, as the `GPU SAMPLED`
/// line names it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SampledTexture {
    pub extent: [u32; 2],
    pub format: PixelFormat,
    pub memory: TargetMemory,
    pub levels: u32,
    pub samples: u32,
    /// Stela diagnostics: the bound texture's handle and the root it views.
    /// `None` in synthetic notes, which then print no handle.
    pub id: Option<u32>,
    pub root: Option<u32>,
}

impl fmt::Display for SampledTexture {
    /// `WxH/format/memory`, then `/mips=N`, `/xN` past one, and for a real
    /// texture its handle, root and IOSurface when the guest reported it.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "{}x{}/{:?}/{}",
            self.extent[0],
            self.extent[1],
            self.format,
            self.memory.name()
        )?;
        if self.levels > 1 {
            write!(formatter, "/mips={}", self.levels)?;
        }
        if self.samples > 1 {
            write!(formatter, "/x{}", self.samples)?;
        }
        if let Some(id) = self.id {
            write!(formatter, "/id={id}")?;
            if let Some(root) = self.root
                && root != id
            {
                write!(formatter, "/root={root}")?;
            }
            if let Some((surface, seed)) = surface_of(self.root.unwrap_or(id)) {
                write!(formatter, "/surface={surface}/seed={seed}")?;
            }
        }
        Ok(())
    }
}

/// What one profiled render pass samples and how it begins and ends: the
/// textures bound for its functions by `set*Texture:atIndex:` (not those an
/// argument buffer reaches), its sample count and layers, and its first
/// attachment's load and store operations and whether it resolves.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PassNote {
    pub textures: Vec<SampledTexture>,
    /// Distinct textures bound past [`NOTED_TEXTURES`].
    pub more: u32,
    pub samples: u32,
    pub layers: u32,
    pub load: AttachmentLoadOp,
    pub store: AttachmentStoreOp,
    pub resolves: bool,
}

impl PassNote {
    /// Notes `texture` bound, once.
    pub fn bind(&mut self, texture: SampledTexture) {
        if self.textures.contains(&texture) {
            return;
        }
        if self.textures.len() < NOTED_TEXTURES {
            self.textures.push(texture);
        } else {
            self.more = self.more.saturating_add(1);
        }
    }
}

impl fmt::Display for PassNote {
    /// `xS/layers=L/load/store[/resolve]/textures=a,b,…[+N]`, `-` for none.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let load = match self.load {
            AttachmentLoadOp::Load => "load",
            AttachmentLoadOp::Clear => "clear",
            AttachmentLoadOp::DontCare => "dontcare",
        };
        let store = match self.store {
            AttachmentStoreOp::Store => "store",
            AttachmentStoreOp::DontCare => "dontcare",
        };
        write!(
            formatter,
            "x{}/layers={}/{load}/{store}{}/textures=",
            self.samples,
            self.layers,
            if self.resolves { "/resolve" } else { "" }
        )?;
        if self.textures.is_empty() {
            formatter.write_str("-")?;
        }
        for (index, texture) in self.textures.iter().enumerate() {
            if index != 0 {
                formatter.write_str(",")?;
            }
            write!(formatter, "{texture}")?;
        }
        if self.more != 0 {
            write!(formatter, "+{}", self.more)?;
        }
        Ok(())
    }
}

/// One kind of span's times in a beat.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Entry {
    pub count: u64,
    pub total_ns: u64,
    pub longest_ns: u64,
    pub draws: u64,
    pub dispatches: u64,
    pub texels: u64,
    /// The workgroups its direct dispatches ran.
    pub groups: u64,
}

/// What one span did, as [`PassTimes::span`] sums it.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct SpanWork {
    pub ns: u64,
    pub draws: u64,
    pub dispatches: u64,
    pub texels: u64,
    /// The workgroups its direct dispatches ran.
    pub groups: u64,
}

/// A sum and the largest of one count per command buffer.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Tally {
    pub total: u64,
    pub most: u64,
}

impl Tally {
    fn add(&mut self, value: u64) {
        self.total += value;
        self.most = self.most.max(value);
    }
}

/// One command buffer's counts.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct CommandBufferCounts {
    /// `vkQueueSubmit2` calls, and the Vulkan command buffers (segments)
    /// they submitted.
    pub submits: u64,
    pub segments: u64,
    /// Render pass instances (a Metal pass split by barriers or tile
    /// dispatches is several).
    pub passes: u64,
    /// Whole-region copies and texel conversions, and the texels they
    /// moved.
    pub copies: u64,
    pub copied_texels: u64,
    /// Whether its marks ran out before its work did: the last span holds
    /// the rest.
    pub out_of_marks: bool,
}

/// What committed passes converted of IOSurface two-plane extended-range
/// textures: the encodes into the planes, how each wrote them, and the
/// decodes from them.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct PlaneCounts {
    /// Encodes whose kernel wrote the planes in guest RAM, and their texels.
    pub direct: u64,
    pub direct_texels: u64,
    /// Encodes into the planes' device copy alone that copies moved into
    /// the planes ([`ExtendedPlanes::STAGED_TEXELS`]), and their texels.
    ///
    /// [`ExtendedPlanes::STAGED_TEXELS`]: crate::metal::pass::ExtendedPlanes::STAGED_TEXELS
    pub copied: u64,
    pub copied_texels: u64,
    /// Encodes of a pass's dirty tiles, and the tiles they looked at.
    pub stamped: u64,
    pub stamped_tiles: u64,
    /// Decodes, and their texels.
    pub decoded: u64,
    pub decoded_texels: u64,
    /// Reported uses of such a texture without a device copy on a GPU of
    /// its own memory, which samples the planes in guest RAM across the
    /// bus: one only sampled, such as another process's over a surface it
    /// does not render.
    pub in_place: u64,
}

impl PlaneCounts {
    pub fn add(&mut self, other: Self) {
        self.direct += other.direct;
        self.direct_texels += other.direct_texels;
        self.copied += other.copied;
        self.copied_texels += other.copied_texels;
        self.stamped += other.stamped;
        self.stamped_tiles += other.stamped_tiles;
        self.decoded += other.decoded;
        self.decoded_texels += other.decoded_texels;
        self.in_place += other.in_place;
    }
}

/// The beat's spans by what they did, and the command buffers' counts.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PassTimes {
    pub entries: BTreeMap<String, Entry>,
    pub command_buffers: u64,
    pub spans: u64,
    pub busy_ns: u64,
    pub out_of_marks: u64,
    pub submits: Tally,
    pub segments: Tally,
    pub passes: Tally,
    pub copies: Tally,
    pub copied_texels: Tally,
    pub planes: PlaneCounts,
    /// By key, the note of its longest span that had one, and that span's
    /// time.
    pub notes: BTreeMap<String, (u64, String)>,
}

impl PassTimes {
    /// Adds a span that did what `key` names.
    pub fn span(&mut self, key: String, work: SpanWork) {
        self.spans += 1;
        self.busy_ns += work.ns;
        let entry = if self.entries.len() < MAX_ENTRIES || self.entries.contains_key(&key) {
            self.entries.entry(key).or_default()
        } else {
            self.entries.entry(String::from("other")).or_default()
        };
        entry.count += 1;
        entry.total_ns += work.ns;
        entry.longest_ns = entry.longest_ns.max(work.ns);
        entry.draws += work.draws;
        entry.dispatches += work.dispatches;
        entry.texels += work.texels;
        entry.groups += work.groups;
    }

    /// Keeps `note` as what `key`'s span of `ns` sampled when it is the
    /// longest of the key's spans noted so far.
    pub fn note(&mut self, key: &str, ns: u64, note: &PassNote) {
        if !self.entries.contains_key(key) {
            return;
        }
        match self.notes.get_mut(key) {
            Some(kept) if kept.0 >= ns => {}
            Some(kept) => *kept = (ns, alloc::format!("{note}")),
            None => {
                self.notes
                    .insert(String::from(key), (ns, alloc::format!("{note}")));
            }
        }
    }

    /// Adds a timed command buffer's counts.
    pub fn command_buffer(&mut self, counts: CommandBufferCounts) {
        self.command_buffers += 1;
        self.out_of_marks += u64::from(counts.out_of_marks);
        self.submits.add(counts.submits);
        self.segments.add(counts.segments);
        self.passes.add(counts.passes);
        self.copies.add(counts.copies);
        self.copied_texels.add(counts.copied_texels);
    }

    pub fn take(&mut self) -> Self {
        core::mem::take(self)
    }

    /// The entries by GPU time, most first.
    pub fn top(&self) -> Vec<(&str, Entry)> {
        let mut entries: Vec<_> = self
            .entries
            .iter()
            .map(|(key, entry)| (key.as_str(), *entry))
            .collect();
        entries.sort_by(|a, b| b.1.total_ns.cmp(&a.1.total_ns).then(a.0.cmp(b.0)));
        entries
    }
}

/// `kind:names@WxH/format/memory`, or `kind:names` without a target.
pub fn span_key(
    kind: SpanKind,
    names: &str,
    extent: [u32; 2],
    target: Option<TargetInfo>,
) -> String {
    let names = if names.is_empty() { "-" } else { names };
    match target {
        Some(target) => {
            let surface = match target.surface {
                Some((surface, seed)) => alloc::format!("/surface={surface}/seed={seed}"),
                None => String::new(),
            };
            let id = match target.id {
                Some(id) => alloc::format!("/id={id}"),
                None => String::new(),
            };
            alloc::format!(
                "{}:{names}@{}x{}/{:?}/{}{surface}{id}",
                kind.name(),
                extent[0],
                extent[1],
                target.format,
                target.memory.name()
            )
        }
        None => alloc::format!("{}:{names}", kind.name()),
    }
}

/// `GPU PASSES command_buffers=… spans=… busy_us=… out_of_marks=…
/// per_cb=submits:avg/max segments:… passes:… copies:… copied_ktexels:…
/// planes=direct:count/ktexels copied:count/ktexels stamped:count/tiles
/// decoded:count/ktexels top=key:count/total_us/longest_us/draws/dispatches/ktexels/kgroups …`,
/// then on a line of its own `GPU SAMPLED longest key:us:note …` of the
/// keys' longest noted spans, longest first.
impl fmt::Display for PassTimes {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let average = |tally: Tally| {
            let count = self.command_buffers.max(1);
            alloc::format!(
                "{}.{}/{}",
                tally.total / count,
                tally.total % count * 10 / count,
                tally.most
            )
        };
        write!(
            formatter,
            "GPU PASSES command_buffers={} spans={} busy_us={} out_of_marks={} per_cb=submits:{} \
             segments:{} passes:{} copies:{} copied_ktexels:{}/{} planes=direct:{}/{} \
             copied:{}/{} stamped:{}/{} decoded:{}/{} in_place:{} top",
            self.command_buffers,
            self.spans,
            self.busy_ns / 1000,
            self.out_of_marks,
            average(self.submits),
            average(self.segments),
            average(self.passes),
            average(self.copies),
            self.copied_texels.total / self.command_buffers.max(1) / 1000,
            self.copied_texels.most / 1000,
            self.planes.direct,
            self.planes.direct_texels / 1000,
            self.planes.copied,
            self.planes.copied_texels / 1000,
            self.planes.stamped,
            self.planes.stamped_tiles,
            self.planes.decoded,
            self.planes.decoded_texels / 1000,
            self.planes.in_place,
        )?;
        for (key, entry) in self.top().into_iter().take(SHOWN) {
            write!(
                formatter,
                " {key}:{}/{}/{}/{}/{}/{}/{}",
                entry.count,
                entry.total_ns / 1000,
                entry.longest_ns / 1000,
                entry.draws,
                entry.dispatches,
                entry.texels / 1000,
                entry.groups / 1000,
            )?;
        }
        // The longest noted passes, longest first.
        let mut notes: Vec<_> = self.notes.iter().collect();
        notes.sort_by(|a, b| b.1.0.cmp(&a.1.0).then(a.0.cmp(b.0)));
        if !notes.is_empty() {
            formatter.write_str("\nGPU SAMPLED longest")?;
        }
        for (key, (ns, note)) in notes.into_iter().take(SHOWN) {
            write!(formatter, " {key}:{}:{note}", ns / 1000)?;
        }
        Ok(())
    }
}

static PROBE_AREA: AtomicU64 = AtomicU64::new(0);
static PROBE_EXTENT: AtomicU64 = AtomicU64::new(0);
static PROBE_CLEAR_LO: AtomicU64 = AtomicU64::new(0);
static PROBE_CLEAR_HI: AtomicU64 = AtomicU64::new(0);
static PROBE_FLAGS: AtomicU64 = AtomicU64::new(0);
static PROBE_VALID: AtomicU64 = AtomicU64::new(0);
static PROBE_LOCK: Spin = Spin::new();

/// Stela: notes the largest render pass's clear colour, the frame's backing
/// and what the guest clears it to: a display that stays black under a clear
/// of a colour is not the guest's empty frame.
pub fn note_render(extent: [u32; 2], clear: [f32; 4], clears: bool, stores: bool) {
    let area = u64::from(extent[0]) * u64::from(extent[1]);
    let _held = PROBE_LOCK.lock();
    if area >= PROBE_AREA.load(Ordering::Relaxed) {
        PROBE_AREA.store(area, Ordering::Relaxed);
        PROBE_EXTENT.store(
            (u64::from(extent[0]) << 32) | u64::from(extent[1]),
            Ordering::Relaxed,
        );
        PROBE_FLAGS.store(
            u64::from(clears) | (u64::from(stores) << 1),
            Ordering::Relaxed,
        );
        PROBE_CLEAR_LO.store(
            u64::from(clear[0].to_bits()) | (u64::from(clear[1].to_bits()) << 32),
            Ordering::Relaxed,
        );
        PROBE_CLEAR_HI.store(
            u64::from(clear[2].to_bits()) | (u64::from(clear[3].to_bits()) << 32),
            Ordering::Relaxed,
        );
        PROBE_VALID.store(1, Ordering::Relaxed);
    }
}

/// [`note_render`]'s line since the last call, or the empty string.
pub fn take_render_line() -> String {
    let Some((extent, lo, hi, flags)) = ({
        let _held = PROBE_LOCK.lock();
        if PROBE_VALID.load(Ordering::Relaxed) == 0 {
            None
        } else {
            let snapshot = (
                PROBE_EXTENT.load(Ordering::Relaxed),
                PROBE_CLEAR_LO.load(Ordering::Relaxed),
                PROBE_CLEAR_HI.load(Ordering::Relaxed),
                PROBE_FLAGS.load(Ordering::Relaxed),
            );
            // The next interval selects its own largest pass from zero.
            PROBE_VALID.store(0, Ordering::Relaxed);
            PROBE_AREA.store(0, Ordering::Relaxed);
            Some(snapshot)
        }
    }) else {
        return String::new();
    };
    let channel = |packed: u64, high: bool| {
        let bits = if high {
            (packed >> 32) as u32
        } else {
            packed as u32
        };
        f32::from_bits(bits)
    };
    alloc::format!(
        "extent={}x{} clear={} store={} clear=[{:.3},{:.3},{:.3},{:.3}]",
        extent >> 32,
        extent & 0xffff_ffff,
        flags & 1 != 0,
        flags & 2 != 0,
        channel(lo, false),
        channel(lo, true),
        channel(hi, false),
        channel(hi, true),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metal::vulkan::{
        ImageAspects,
        command::{ImageCopy, Subresource},
    };

    #[test]
    fn sums_spans_by_key_and_shows_the_costliest_first() {
        let mut times = PassTimes::default();
        let target = TargetInfo {
            format: PixelFormat::Bgra8Unorm,
            memory: TargetMemory::LinearShared,
            surface: None,
            id: None,
        };
        let render = span_key(SpanKind::Render, "a+b", [2560, 1440], Some(target));
        assert_eq!(render, "render:a+b@2560x1440/Bgra8Unorm/linear-sys");
        // Stela diagnostics: a target that names no surface names its texture.
        let named = TargetInfo {
            id: Some(19),
            ..target
        };
        let named_render = span_key(SpanKind::Render, "a+b", [1366, 768], Some(named));
        assert_eq!(
            named_render,
            "render:a+b@1366x768/Bgra8Unorm/linear-sys/id=19"
        );
        let store = span_key(SpanKind::StoreTexels, "", [0, 0], None);
        assert_eq!(store, "store_texels:-");
        let work = |ns, draws, texels| SpanWork {
            ns,
            draws,
            dispatches: 0,
            texels,
            groups: 0,
        };
        times.span(render.clone(), work(3_000_000, 4, 0));
        times.span(render, work(1_000_000, 2, 0));
        times.span(store, work(2_500_000, 0, 3_686_400));
        // A compute span: its dispatches' workgroups.
        let blur = span_key(SpanKind::Compute, "blur", [0, 0], None);
        times.span(
            blur,
            SpanWork {
                ns: 1_500_000,
                dispatches: 2,
                groups: 8_000,
                ..SpanWork::default()
            },
        );
        times.command_buffer(CommandBufferCounts {
            submits: 1,
            segments: 1,
            passes: 2,
            copies: 1,
            copied_texels: 3_686_400,
            out_of_marks: false,
        });
        times.planes.add(PlaneCounts {
            direct: 2,
            direct_texels: 5_000,
            copied: 1,
            copied_texels: 3_686_400,
            stamped: 1,
            stamped_tiles: 920,
            decoded: 1,
            decoded_texels: 2_000,
            in_place: 4,
        });
        let top = times.top();
        assert_eq!(top[0].0, "render:a+b@2560x1440/Bgra8Unorm/linear-sys");
        assert_eq!(
            top[0].1,
            Entry {
                count: 2,
                total_ns: 4_000_000,
                longest_ns: 3_000_000,
                draws: 6,
                dispatches: 0,
                texels: 0,
                groups: 0,
            }
        );
        let line = alloc::format!("{times}");
        assert_eq!(
            line,
            "GPU PASSES command_buffers=1 spans=4 busy_us=8000 out_of_marks=0 \
             per_cb=submits:1.0/1 segments:1.0/1 passes:2.0/2 copies:1.0/1 \
             copied_ktexels:3686/3686 planes=direct:2/5 copied:1/3686 stamped:1/920 \
             decoded:1/2 in_place:4 top render:a+b@2560x1440/Bgra8Unorm/linear-sys:2/4000/3000/6/0/0/0 \
             store_texels:-:1/2500/2500/0/0/3686/0 compute:blur:1/1500/1500/0/2/0/8"
        );
        assert_eq!(times.take().spans, 4);
        assert_eq!(times, PassTimes::default());
    }

    #[test]
    fn notes_what_the_longest_pass_of_a_key_samples() {
        let texture = |width, memory, levels| SampledTexture {
            extent: [width, 1440],
            format: PixelFormat::Bgra8Unorm,
            memory,
            levels,
            samples: 1,
            id: None,
            root: None,
        };
        let mut note = PassNote {
            textures: Vec::new(),
            more: 0,
            samples: 4,
            layers: 3,
            load: AttachmentLoadOp::Load,
            store: AttachmentStoreOp::DontCare,
            resolves: true,
        };
        assert_eq!(
            alloc::format!("{note}"),
            "x4/layers=3/load/dontcare/resolve/textures=-"
        );
        note.bind(texture(2560, TargetMemory::LinearShared, 1));
        note.bind(texture(2560, TargetMemory::LinearShared, 1));
        note.bind(texture(1280, TargetMemory::Optimal, 5));
        for width in 0..NOTED_TEXTURES as u32 {
            note.bind(texture(width, TargetMemory::Optimal, 1));
        }
        assert_eq!(note.textures.len(), NOTED_TEXTURES);
        assert_eq!(note.more, 2);
        let line = alloc::format!("{note}");
        assert!(
            line.starts_with(
                "x4/layers=3/load/dontcare/resolve/textures=2560x1440/Bgra8Unorm/linear-sys,\
                 1280x1440/Bgra8Unorm/optimal/mips=5,"
            ),
            "{line}"
        );
        assert!(line.ends_with("+2"), "{line}");

        let mut times = PassTimes::default();
        let key = "render:a@2560x1440/Bgra8Unorm/planes";
        let work = |ns| SpanWork {
            ns,
            ..SpanWork::default()
        };
        // A key the beat does not keep notes nothing.
        times.note(key, 5, &note);
        assert!(times.notes.is_empty());
        let short = PassNote {
            textures: Vec::new(),
            more: 0,
            ..note.clone()
        };
        times.span(String::from(key), work(2_000_000));
        times.note(key, 2_000_000, &short);
        times.span(String::from(key), work(9_000_000));
        times.note(key, 9_000_000, &note);
        times.span(String::from(key), work(1_000_000));
        times.note(key, 1_000_000, &short);
        assert_eq!(times.notes[key], (9_000_000, line.clone()));
        let report = alloc::format!("{times}");
        let sampled = report.lines().nth(1).unwrap();
        assert_eq!(
            sampled,
            alloc::format!("GPU SAMPLED longest {key}:9000:{line}")
        );
    }

    #[test]
    fn keeps_a_bounded_number_of_entries() {
        let mut times = PassTimes::default();
        for index in 0..MAX_ENTRIES + 3 {
            times.span(alloc::format!("compute:k{index}"), SpanWork::default());
        }
        assert_eq!(times.entries.len(), MAX_ENTRIES + 1);
        assert_eq!(times.entries["other"].count, 3);
    }

    #[test]
    fn classifies_commands_and_counts_copied_texels() {
        assert_eq!(SpanKind::of(&Command::EndRendering), SpanKind::Render);
        assert_eq!(
            SpanKind::of(&Command::Dispatch([1, 1, 1])),
            SpanKind::Compute
        );
        let store = Command::StoreTexels {
            arguments: 0,
            count: 7,
        };
        assert_eq!(SpanKind::of(&store), SpanKind::StoreTexels);
        assert_eq!(copied_texels(&store), Some(7));
        assert_eq!(
            SpanKind::of(&Command::SetBlendConstants([0.0; 4])),
            SpanKind::None
        );
        let layer = Subresource {
            aspects: ImageAspects::COLOR,
            mip_level: 0,
            base_array_layer: 0,
            layer_count: 1,
        };
        let copy = Command::CopyImage {
            src: crate::metal::vulkan::object::Image(1),
            dst: crate::metal::vulkan::object::Image(2),
            regions: alloc::vec![ImageCopy {
                src: layer,
                src_offset: [0; 3],
                dst: layer,
                dst_offset: [0; 3],
                extent: [4, 3, 1],
            }],
        };
        assert_eq!(SpanKind::of(&copy), SpanKind::Transfer);
        assert_eq!(copied_texels(&copy), Some(12));
        assert_eq!(copied_texels(&Command::EndRendering), None);
    }
}
