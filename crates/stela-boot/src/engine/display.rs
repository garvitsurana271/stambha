//! The guest's display on the firmware's framebuffer.
//!
//! iBoot hands XNU a linear framebuffer through `boot_args.Video` and the
//! DeviceTree's `/vram`; XNU's boot console and verbose output draw into it.
//! The mount gives the guest one of the screen mode's size (the mode
//! `console::mode` chose, which the DCP model can advertise), 32 bits per
//! pixel, at the top of guest DRAM, outside the range the kernel manages
//! (`stela_formats::boot_bundle::Machine`), and shows only the frames the
//! modeled DCP presents. XNU's 32-bit pixels are x8r8g8b8 with blue in the
//! low byte (public XNU `osfmk/console/video_console.c`), GOP's BGR order;
//! an RGB or channel-mask mode re-encodes each pixel.
use crate::Result;
use crate::console::{self, Framebuffer};
#[cfg(feature = "nvk")]
use crate::engine::host;
use crate::output;
use alloc::vec::Vec;
#[cfg(feature = "nvk")]
use alloc::{boxed::Box, vec};
use core::ops::Range;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use stela_boot_core::staged_frame::StagedFrame;
use stela_contracts::refuse;
use stela_formats::boot_bundle;
use stela_soc::machine::{DisplayLog, MonitorId, Scanout, ScanoutFormat, ScanoutMode};
use stela_soc::scanout::union;

#[cfg(feature = "nvk")]
use super::gpu::client::{present_took, timed_present as timed};
/// Counts a present that took `ticks`; the GPU's reports count presents
/// only with a GPU.
#[cfg(not(feature = "nvk"))]
fn present_took(_ticks: u64) {}

/// Whether the DCP model's frames have the screen: the first one takes it
/// from Stela's console, and so does the first after an install's progress
/// took it back ([`show_progress`]).
static DCP_PRESENTED: AtomicBool = AtomicBool::new(false);

/// The frames the DCP model presented to the firmware's screen.
static PRESENTS: AtomicU64 = AtomicU64::new(0);

/// The frames presented to the firmware's screen so far.
pub fn presents() -> u64 {
    PRESENTS.load(Ordering::Relaxed)
}

/// Whether the DCP model's frames have the screen, rather than Stela's
/// console.
pub fn frames_shown() -> bool {
    DCP_PRESENTED.load(Ordering::Relaxed)
}

/// Take the firmware's screen back from the DCP model's frames for Stela's
/// console, which an install shows its progress on while macOS draws
/// nothing new; the next frame takes it again, as the first did
/// ([`take_screen`]), written whole. Whether the console has the screen.
///
/// Only the boot PE calls this, between its slices, and while the console
/// has the screen only the boot PE writes frames ([`Turn::Home`]), so no
/// frame is written while the console draws. Nothing is taken while a frame
/// is being written or one waits, or from another scanout's screen: a GPU's
/// display, where the console's text is kept for a stop, keeps its frames.
pub fn show_progress() -> bool {
    let base = with_staged(|staged| {
        let staged = staged
            .as_mut()
            .filter(|staged| !staged.writing && !staged.frame.pending())?;
        if !DCP_PRESENTED.swap(false, Ordering::Relaxed) {
            return None;
        }
        // The console draws over the frame on screen, in the screen's
        // first frame where it has two: each of them lacks the next whole.
        let (_, height) = staged.screen.resolution();
        staged.stale = [0..height, 0..height];
        Some(staged.screen.base)
    });
    let Some(base) = base else {
        return false;
    };
    if console::reclaim_on(base) {
        return true;
    }
    // Another console operation was active: the frame stays on screen.
    DCP_PRESENTED.store(true, Ordering::Relaxed);
    false
}

/// The host scanout the modeled DCP presents completed swaps to: the UEFI GOP
/// framebuffer at its own mode. The DCP model composes each swap's layers in
/// this scanout's pixel order (blue-low, which `Framebuffer::show_row` writes,
/// re-encoding it for an RGB or channel-mask mode), so a frame arrives here
/// as rows ready for the firmware's mode.
///
/// The model presents under the devices' lock, and video memory is slow to
/// write (a hypervisor that tracks its writes takes a fault for each page),
/// so a present only fills the frame kept in RAM
/// ([`stela_boot_core::staged_frame`]): its rows reach the screen from the
/// PEs' work between slices ([`flush`]), outside that lock, mostly from
/// waiting PEs and in bounded steps from busy ones other than the boot PE.
///
/// Where the display has two frames (a virtual display's DISPI registers), the rows go
/// into the hidden one, which is then shown, and only the rows that frame
/// lacks since it last held a frame.
pub struct GopScanout {
    mode: ScanoutMode,
    refresh_millihertz: u32,
    size_mm: Option<(u32, u32)>,
    monitor: Option<MonitorId>,
    /// The guest's display power as last requested ([`Scanout::set_power`]):
    /// a retime's relight queues only while it is on.
    lit: bool,
    /// The GPU's composition of the guest's layers into its own buffer, its
    /// rows copied to the firmware framebuffer once complete.
    #[cfg(feature = "nvk")]
    gpu: Option<crate::engine::gpu::display::GpuScanout>,
    /// How many TSC ticks apart the working-image probes run, and when the
    /// next is due.
    #[cfg(feature = "nvk")]
    probe_every: u64,
    #[cfg(feature = "nvk")]
    next_probe: u64,
    /// The kept frame's rows are a GPU read-back's working image, not the
    /// CPU's composition of the guest's planes: a later partial composition
    /// keeps them as its bottom layer ([`Scanout::keeps_read_back`]).
    #[cfg(feature = "nvk")]
    read_back: bool,
    /// This frame's layers reached `try_present_gpu`: rows staged after it
    /// are that offer's CPU fallback, not a new frame staged in place.
    #[cfg(feature = "nvk")]
    offered: bool,
    /// Whether `--display-trace` asked for exact per-pixel samples in the
    /// scanout diagnostics; the aggregate counts log either way.
    trace: bool,
}

/// The screen and the frame kept for it ([`GopScanout`]).
struct Staged {
    screen: Framebuffer,
    frame: StagedFrame,
    /// For each of the screen's two frames, the rows that differ from the
    /// kept frame as the screen last took it ([`StagedFrame::take`]).
    stale: [Range<usize>; 2],
    /// The rows the frame being written took from the kept one, which a
    /// refused frame puts back ([`StagedFrame::put_back`]).
    taken: Range<usize>,
    /// Whether the hidden frame is being brought up to the kept one, since
    /// when, and the ticks that has taken so far.
    writing: bool,
    started: u64,
    spent: u64,
    /// The row copied before it is written to video memory.
    row: Vec<u8>,
    /// Whether a refused frame was reported.
    refused: bool,
}

/// The one screen's [`Staged`], which the model's presents and the PEs'
/// flushes take in turn.
struct StagedScreen {
    held: AtomicBool,
    staged: core::cell::UnsafeCell<Option<Staged>>,
}

// SAFETY: `held` admits one user of `staged` at a time ([`with_staged`]).
unsafe impl Sync for StagedScreen {}

static STAGED: StagedScreen = StagedScreen {
    held: AtomicBool::new(false),
    staged: core::cell::UnsafeCell::new(None),
};

/// Run `f` on the staged screen, after any other processor's use of it: a
/// present fills rows in RAM and a flush writes [`FLUSH_ROWS`] rows at a
/// time, so a wait is a fraction of a millisecond.
fn with_staged<R>(f: impl FnOnce(&mut Option<Staged>) -> R) -> R {
    while STAGED
        .held
        .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
        .is_err()
    {
        core::hint::spin_loop();
    }
    // SAFETY: `held` excludes every other reference until it is released.
    let result = f(unsafe { &mut *STAGED.staged.get() });
    STAGED.held.store(false, Ordering::Release);
    result
}

/// The rows of video memory one turn at the staged screen writes: what a
/// present under the devices' lock, or a waiting PE's interrupt, may wait
/// for, and what a busy PE gives the screen between two slices.
const FLUSH_ROWS: usize = 64;

/// A busy PE gives the screen at most one part in this of its time
/// ([`Turn::Busy`]).
pub const BUSY_SHARE: u64 = 16;

/// How long a frame may stay due with no PE taking it before the boot PE
/// does, and how long one may take to write before the next PE to come
/// finishes it whole: about a frame at 60 Hz, so a frame being written
/// reaches the screen promptly whoever started it.
const LATE_MICROS: u64 = 16_000;

/// The host counter's ticks per second, which the run tells before its
/// first frame: the firmware's own record of it is gone by then. Until it
/// is told, every pending frame counts as late.
static TICK_RATE: AtomicU64 = AtomicU64::new(0);

/// The host counter runs at `hz` ticks per second.
pub fn set_tick_rate(hz: u64) {
    TICK_RATE.store(hz, Ordering::Relaxed);
}

/// Who gives the screen its rows ([`flush`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Turn {
    /// The one processor, with guest code to run: frames as their share
    /// allows ([`StagedFrame::due`]), each whole.
    Alone,
    /// The boot PE, which the GPUs' work and the devices also need: the
    /// first frame, which takes the screen from the console, and frames no
    /// other PE took or finished in time.
    Home,
    /// Another PE between two slices: one step of [`FLUSH_ROWS`] rows, of a
    /// frame whose share allows it, within its own [`BUSY_SHARE`].
    Busy,
    /// A PE that waits for an interrupt: until one comes for it. It has no
    /// guest code to run, so the screen then costs the guest nothing.
    Idle,
}

/// Give the screen the rows its kept frame changed, holding no lock of the
/// devices', as `turn` does; the ticks it took.
pub fn flush(turn: Turn) -> u64 {
    let begun = super::host::rdtsc();
    loop {
        if STAGED.held.load(Ordering::Relaxed) {
            break;
        }
        let more = with_staged(|staged| {
            let staged = staged.as_mut()?;
            let started = super::host::rdtsc();
            let stepped = staged.step(turn, started);
            let finished = super::host::rdtsc();
            staged.spent += finished.wrapping_sub(started);
            match stepped {
                Ok(Step::More { whole }) => Some(whole),
                Ok(Step::Idle) => None,
                Ok(Step::Shown) => {
                    let spent = core::mem::take(&mut staged.spent);
                    present_took(spent);
                    staged.frame.spent(spent, finished);
                    None
                }
                Err(reason) => {
                    // The frame stays hidden, and its rows pending for a
                    // later turn, as the boot PE's at its next slice's end
                    // for one a busy console refused; a screen gone for
                    // good takes none.
                    staged.writing = false;
                    staged.spent = 0;
                    let taken = core::mem::take(&mut staged.taken);
                    if staged.screen.available() {
                        staged.frame.put_back(taken);
                    }
                    if !core::mem::replace(&mut staged.refused, true) {
                        output::arguments(format_args!("DISPLAY refused a frame: {reason}\n"));
                    }
                    None
                }
            }
        });
        let Some(whole) = more else {
            break;
        };
        let stop = match turn {
            Turn::Busy => !whole,
            Turn::Idle => !whole && super::host::interrupted(),
            Turn::Alone | Turn::Home => false,
        };
        if stop {
            break;
        }
    }
    super::host::rdtsc().wrapping_sub(begun)
}

/// What a turn at the staged screen left ([`Staged::step`]).
enum Step {
    /// Nothing to write, or not this PE's to write now.
    Idle,
    /// Rows written; the hidden frame lacks more, which must be written
    /// `whole` now, the frame being late.
    More { whole: bool },
    /// The hidden frame was completed and shown.
    Shown,
}

impl Staged {
    /// Write the next [`FLUSH_ROWS`] rows the hidden frame lacks, and show
    /// it once it lacks none. A display with one frame takes the kept frame
    /// whole. A frame starts with the rows changed until then; those that
    /// change while it is written wait for the next, so a frame ends.
    fn step(&mut self, turn: Turn, now: u64) -> Result<Step> {
        let late = TICK_RATE.load(Ordering::Relaxed) / 1000 * LATE_MICROS / 1000;
        if !self.writing {
            let first = !DCP_PRESENTED.load(Ordering::Relaxed);
            let may = match turn {
                Turn::Alone => self.frame.due(now),
                // Only the boot PE takes the screen from the console.
                Turn::Home => (first && self.frame.due(now)) || self.frame.overdue(now, late),
                Turn::Busy => !first && self.frame.due(now),
                Turn::Idle => !first && self.frame.pending(),
            };
            if !may {
                return Ok(Step::Idle);
            }
            self.writing = true;
            self.started = now;
            let pending = self.frame.take();
            for stale in &mut self.stale {
                *stale = union(stale.clone(), pending.clone());
            }
            self.taken = pending;
        } else if turn == Turn::Home && now.wrapping_sub(self.started) < late {
            // Another PE writes it.
            return Ok(Step::Idle);
        }
        let (width, height) = self.screen.resolution();
        let row_bytes = width * 4;
        let frame = &self.frame;
        let mut fill = |y: usize, row: &mut [u8]| {
            row[..row_bytes].copy_from_slice(frame.row(y));
            Ok(())
        };
        let Some(hidden) = self.screen.hidden_half() else {
            // One frame in video memory, which holds what both would.
            if !self.screen.show_frame(self.frame.frame(), take_screen) {
                return Err(refuse!("firmware framebuffer access was refused"));
            }
            self.stale = [0..0, 0..0];
            self.writing = false;
            return Ok(Step::Shown);
        };
        self.row.resize(row_bytes, 0);
        let lacking = self.stale[hidden].start..self.stale[hidden].end.min(height);
        let rows = lacking.start..lacking.end.min(lacking.start + FLUSH_ROWS);
        self.screen
            .fill_rows(hidden, rows.clone(), &mut self.row, &mut fill)?;
        self.stale[hidden] = rows.end..lacking.end;
        if !self.stale[hidden].is_empty() {
            return Ok(Step::More {
                whole: now.wrapping_sub(self.started) >= late,
            });
        }
        self.stale[hidden] = 0..0;
        self.screen
            .show_half(hidden, &mut self.row, &mut fill, take_screen)?;
        self.writing = false;
        Ok(Step::Shown)
    }
}

/// Whether the guest's first frame took the screen from Stela's console.
pub(super) fn guest_shown() -> bool {
    DCP_PRESENTED.load(Ordering::Relaxed)
}

/// Take the screen from Stela's console for the DCP's first frame.
fn take_screen() -> bool {
    if !DCP_PRESENTED.load(Ordering::Relaxed) {
        if !console::release() {
            return false;
        }
        DCP_PRESENTED.store(true, Ordering::Relaxed);
    }
    true
}

/// The float of a little-endian IEEE binary16 in `lo`, `hi`, without libm:
/// a half's sign, exponent and mantissa become an f32's bits.
#[cfg(feature = "nvk")]
fn half_to_f32(lo: u8, hi: u8) -> f32 {
    let half = u16::from_le_bytes([lo, hi]) as u32;
    let sign = (half & 0x8000) << 16;
    let exponent = half & 0x7c00;
    let mantissa = half & 0x03ff;
    let bits = if exponent == 0 {
        if mantissa == 0 {
            sign
        } else {
            // A subnormal: normalize the mantissa's leading one.
            let mut mantissa = mantissa;
            let mut shift = 0u32;
            while mantissa & 0x0400 == 0 {
                mantissa <<= 1;
                shift += 1;
            }
            let exponent = 113u32.saturating_sub(shift);
            sign | (exponent << 23) | ((mantissa & 0x03ff) << 13)
        }
    } else if exponent == 0x7c00 {
        sign | 0x7f80_0000 | (mantissa << 13)
    } else {
        sign | ((exponent + ((127 - 15) << 10)) << 13) | (mantissa << 13)
    };
    f32::from_bits(bits)
}

/// `ln` of a positive value, for building [`SRGB_LEVELS`] at compile time.
#[cfg(feature = "nvk")]
const fn srgb_ln(x: f64) -> f64 {
    let mut m = x;
    let mut e = 0.0;
    while m >= core::f64::consts::SQRT_2 {
        m /= 2.0;
        e += 1.0;
    }
    while m < core::f64::consts::FRAC_1_SQRT_2 {
        m *= 2.0;
        e -= 1.0;
    }
    let s = (m - 1.0) / (m + 1.0);
    let s2 = s * s;
    let mut term = s;
    let mut sum = 0.0;
    let mut k = 1.0;
    while k < 60.0 {
        sum += term / k;
        term *= s2;
        k += 2.0;
    }
    2.0 * sum + e * core::f64::consts::LN_2
}

/// `e^x` for [`SRGB_LEVELS`]'s small arguments.
#[cfg(feature = "nvk")]
const fn srgb_exp(x: f64) -> f64 {
    let y = x / 256.0;
    let mut term = 1.0;
    let mut sum = 1.0;
    let mut k = 1.0;
    while k < 20.0 {
        term *= y / k;
        sum += term;
        k += 1.0;
    }
    let mut squarings = 0;
    while squarings < 8 {
        sum *= sum;
        squarings += 1;
    }
    sum
}

/// The linear value of an sRGB-encoded value.
#[cfg(feature = "nvk")]
const fn srgb_linear(encoded: f64) -> f64 {
    if encoded <= 0.04045 {
        encoded / 12.92
    } else {
        srgb_exp(2.4 * srgb_ln((encoded + 0.055) / 1.055))
    }
}

/// The plane encoder's binary32 sum of an sRGB-encoded value into a code
/// (`metal_abi.c`'s `xr_code`).
#[cfg(feature = "nvk")]
const fn srgb_scaled(encoded: f32) -> f32 {
    encoded * 510.0f32 + 384.0f32
}

/// The 10-bit code the plane encoder gives a non-negative linear value:
/// its binary32 sRGB curve and nearest-even rounding (metal_abi.c's
/// `xr_code`), clamped to the plane's range.
#[cfg(feature = "nvk")]
const fn srgb_code(value: f32) -> u32 {
    let encoded = if value <= 0.0031308f32 {
        value * 12.92f32
    } else {
        let curve = srgb_exp(srgb_ln(value as f64) / 2.4) as f32;
        curve * 1.055f32 - 0.055f32
    };
    let scaled = srgb_scaled(encoded);
    let floor = scaled as u32;
    let fraction = scaled - floor as f32;
    let code = floor
        + if fraction > 0.5 || fraction == 0.5 && floor & 1 == 1 {
            1
        } else {
            0
        };
    if code > 1023 { 1023 } else { code }
}

/// The smallest linear value whose plane code reaches display `level`
/// (`1..=255`). The code's binary32 sum rounds in steps of its own ULP, so
/// the boundary is found through that sum first and only then through the
/// curve's binary32 rounding: a value on the even side of a tie stays at
/// the lower level, as the plane does.
#[cfg(feature = "nvk")]
const fn srgb_threshold(level: u32) -> f32 {
    // Every level's first code is odd (383 + 2*level): its midpoint ties
    // to the even code below, so the smallest sum of this level is the
    // next representable float above the midpoint.
    let boundary = 383 + 2 * level;
    let midpoint = (boundary as f32) - 0.5f32;
    let sum = f32::from_bits(midpoint.to_bits() + 1);
    // The encoded value whose sum reaches `sum`, through the encoder's own
    // binary32 multiply-add.
    let estimate = ((sum as f64 - 384.0) / 510.0) as f32;
    let mut bits = estimate.to_bits();
    while bits > 0 && srgb_scaled(f32::from_bits(bits - 1)) >= sum {
        bits -= 1;
    }
    while srgb_scaled(f32::from_bits(bits)) < sum {
        bits += 1;
    }
    let encoded = f32::from_bits(bits);
    // The linear value that encodes to it; the ULP walk above the estimate
    // only settles the curve's own binary32 rounding.
    let estimate = if encoded <= 0.04045f32 {
        encoded / 12.92f32
    } else {
        srgb_linear(encoded as f64) as f32
    };
    let mut bits = estimate.to_bits();
    while bits > 0 && srgb_code(f32::from_bits(bits - 1)) >= boundary {
        bits -= 1;
    }
    while srgb_code(f32::from_bits(bits)) < boundary {
        bits += 1;
    }
    f32::from_bits(bits)
}

/// Linear values at which an sRGB XR10 plane code's display level starts
/// the next level: the 10-bit code rounds to the nearest even code, whose
/// 8-bit display level changes at the code's boundary.
#[cfg(feature = "nvk")]
static SRGB_LEVELS: [f32; 255] = {
    let mut levels = [0.0f32; 255];
    let mut level = 0;
    while level < 255 {
        levels[level] = srgb_threshold(level as u32 + 1);
        level += 1;
    }
    levels
};

/// The display level of a linear color value for a surface written through
/// an sRGB XR10 view: the plane holds the sRGB-encoded code, so encode the
/// linear working-image value before mapping it to eight bits.
#[cfg(feature = "nvk")]
fn srgb_level(value: f32) -> u8 {
    if !(value > 0.0) {
        return 0;
    }
    if value >= 1.0 {
        return 255;
    }
    // A threshold is the first value of its level, so equality counts.
    SRGB_LEVELS.partition_point(|&threshold| threshold <= value) as u8
}

/// The display level of a linear color value for a surface written through a
/// linear XR10 view: the plane rounds the value to its 10-bit code (nearest,
/// ties to even), and the decoder maps that code back to eight bits, so round
/// to the code first to match the plane exactly.
#[cfg(feature = "nvk")]
fn linear_level(value: f32) -> u8 {
    if !(value > 0.0) {
        return 0;
    }
    if value >= 1.0 {
        return 255;
    }
    let scaled = value * 510.0 + 384.0;
    let floor = scaled as u32;
    let fraction = scaled - floor as f32;
    let code = floor + u32::from(fraction > 0.5 || fraction == 0.5 && floor & 1 == 1);
    ((code - 383) / 2) as u8
}

/// One channel of a working image's texel as a display level: the texel is
/// RGBA half floats when `texel` is eight bytes and RGBA full floats when
/// sixteen. Color channels of a writer through an XR10 view are linear values
/// and take the encoding the plane's codes hold; alpha stays linear.
#[cfg(feature = "nvk")]
fn texel_channel(texel: usize, source: &[u8], at: usize, channel: usize, srgb: bool) -> u8 {
    let base = at + channel * (texel / 4);
    let value = if texel == 16 {
        f32::from_le_bytes(source[base..base + 4].try_into().expect("4 bytes"))
    } else {
        half_to_f32(source[base], source[base + 1])
    };
    if channel < 3 {
        if srgb {
            srgb_level(value)
        } else {
            linear_level(value)
        }
    } else {
        // The plane encoder rounds alpha to its byte nearest, ties to even
        // (metal_abi.c's `fround_even`), so decode it the same way.
        let scaled = value.clamp(0.0, 1.0) * 255.0;
        let floor = scaled as u32;
        let fraction = scaled - floor as f32;
        (floor + u32::from(fraction > 0.5 || fraction == 0.5 && floor & 1 == 1)) as u8
    }
}

/// Print one display-log entry: what the guest sent the DCP model. Each
/// line starts `DCP `.
pub fn print_log(entry: &DisplayLog) {
    output::arguments(format_args!("{entry}\n"));
    match entry {
        DisplayLog::Pacing(pacing) => super::session::presented(pacing.presented),
        // Logged at every close: WindowServer exited, however it did.
        DisplayLog::Call { name, .. } if *name == stela_soc::dcp::iomfb::CLIENT_CLOSE => {
            super::session::display_closed();
        }
        _ => {}
    }
}

/// `--scanout-mirror`: any scanout, with its newest frame kept at one address
/// that the boot log names. A debugger reads it from there, as QEMU's `memsave`
/// does; a frame's rows are blue-low `width` pixels top to bottom.
/// Its presents are timed for the GPU's reports.
#[cfg(feature = "nvk")]
pub struct MirroredScanout {
    scanout: Box<dyn Scanout>,
    frame: Box<[u8]>,
}

#[cfg(feature = "nvk")]
impl MirroredScanout {
    pub fn new(scanout: Box<dyn Scanout>) -> Self {
        Self {
            scanout,
            frame: Box::default(),
        }
    }

    /// Size the mirror for frames of `bytes`, naming its address when it
    /// moves; whether it is new.
    fn fit(&mut self, bytes: usize) -> bool {
        if self.frame.len() == bytes {
            return false;
        }
        self.frame = vec![0; bytes].into_boxed_slice();
        let mode = self.mode();
        output::arguments(format_args!(
            "DISPLAY mirror address={:#x} bytes={:#x} mode={}x{}\n",
            self.frame.as_ptr() as usize,
            bytes,
            mode.width,
            mode.height,
        ));
        true
    }
}

#[cfg(feature = "nvk")]
impl Scanout for MirroredScanout {
    fn mode(&self) -> ScanoutMode {
        self.scanout.mode()
    }

    fn refresh_millihertz(&self) -> u32 {
        self.scanout.refresh_millihertz()
    }

    fn physical_size_mm(&self) -> Option<(u32, u32)> {
        self.scanout.physical_size_mm()
    }

    fn monitor(&self) -> Option<MonitorId> {
        self.scanout.monitor()
    }

    fn present(&mut self, rows: &[u8]) -> Result<()> {
        timed(|| {
            self.fit(rows.len());
            self.frame.copy_from_slice(rows);
            self.scanout.present(rows)
        })
    }

    /// The rows the scanout takes from the composer are copied as they pass,
    /// so a frame costs the mirror only the rows it changed, as it costs the
    /// scanout, rather than a whole-frame composition and copy.
    fn try_present_rows(
        &mut self,
        damage: Option<Range<usize>>,
        fill: &mut dyn FnMut(usize, &mut [u8]) -> Result<()>,
    ) -> Result<bool> {
        let mode = self.mode();
        let row_bytes = mode.width as usize * 4;
        // A new mirror holds no frame yet: every row is needed.
        let damage = if self.fit(row_bytes * mode.height as usize) {
            None
        } else {
            damage
        };
        let frame = &mut self.frame;
        let scanout = &mut self.scanout;
        timed(|| {
            scanout.try_present_rows(damage, &mut |y, row| {
                fill(y, row)?;
                if let (Some(kept), Some(row)) = (
                    frame.get_mut(y * row_bytes..(y + 1) * row_bytes),
                    row.get(..row_bytes),
                ) {
                    kept.copy_from_slice(row);
                }
                Ok(())
            })
        })
    }

    fn refresh_rates(&self) -> Vec<u32> {
        self.scanout.refresh_rates()
    }

    fn keeps_read_back(&self) -> bool {
        self.scanout.keeps_read_back()
    }

    /// A frame the GPU composes is not kept here: the mirror holds the
    /// frames the CPU composes.
    fn try_present_gpu(
        &mut self,
        layers: &[stela_soc::scanout::Layer],
        damage: Option<Range<usize>>,
        physical: &dyn Fn(u64) -> Option<u64>,
    ) -> Result<stela_soc::scanout::GpuPresent> {
        self.scanout.try_present_gpu(layers, damage, physical)
    }

    fn take_gpu_stats(&mut self) -> stela_soc::scanout::GpuStats {
        self.scanout.take_gpu_stats()
    }

    fn set_refresh(&mut self, millihertz: u32) -> Result<()> {
        self.scanout.set_refresh(millihertz)
    }

    fn vblank_age_ns(&self) -> Option<u64> {
        self.scanout.vblank_age_ns()
    }

    fn queued(&self) -> bool {
        self.scanout.queued()
    }

    fn flush(&mut self) -> Result<()> {
        timed(|| self.scanout.flush())
    }

    fn wants_frame(&self) -> bool {
        self.scanout.wants_frame()
    }
}

impl GopScanout {
    /// A scanout over `screen`, already relocated to the engine's physmap.
    /// With `mirror` (`--scanout-mirror`) the boot log names the address of
    /// its kept frame, which a debugger reads as QEMU's `memsave` does: its
    /// rows are blue-low `width` pixels top to bottom. `trace`
    /// (`--display-trace`) adds exact pixel samples to the diagnostics.
    pub fn new(screen: Framebuffer, mirror: bool, trace: bool, tsc_hz: u64) -> Self {
        let (width, height) = screen.resolution();
        #[cfg(feature = "nvk")]
        let probe_every = tsc_hz / 4;
        #[cfg(not(feature = "nvk"))]
        let _ = tsc_hz;
        let scanout = Self {
            mode: ScanoutMode {
                width: width as u32,
                height: height as u32,
                // show_row takes blue-low pixels and re-encodes them for the mode.
                format: ScanoutFormat::Bgra8888,
            },
            refresh_millihertz: screen.refresh_millihertz(),
            size_mm: screen.size_mm(),
            monitor: screen.monitor(),
            lit: true,
            #[cfg(feature = "nvk")]
            gpu: None,
            #[cfg(feature = "nvk")]
            probe_every,
            #[cfg(feature = "nvk")]
            next_probe: host::rdtsc().saturating_add(probe_every),
            #[cfg(feature = "nvk")]
            read_back: false,
            #[cfg(feature = "nvk")]
            offered: false,
            trace,
        };
        let frame = StagedFrame::new(width * 4, height);
        if mirror {
            output::arguments(format_args!(
                "DISPLAY mirror address={:#x} bytes={:#x} mode={width}x{height}\n",
                frame.address(),
                frame.bytes(),
            ));
        }
        // Both of the screen's frames hold the console's text, not a
        // presented frame, and the kept frame nothing to show yet.
        let mut frame = frame;
        frame.take();
        with_staged(|staged| {
            *staged = Some(Staged {
                screen,
                frame,
                stale: [0..height, 0..height],
                taken: 0..0,
                writing: false,
                started: 0,
                spent: 0,
                row: Vec::new(),
                refused: false,
            });
        });
        scanout
    }

    /// This scanout shows frames a bound GPU drew while no output of any
    /// GPU has a display: on a PC whose screen is wired to another adapter,
    /// as a laptop with no display mux wires its panel to the integrated
    /// GPU. The CPU copies each frame's changed rows, at the panel's rate
    /// as its EDID prefers it, which the DCP model advertises and paces
    /// macOS by. Said once in the log and on the boot screen.
    pub fn copying_gpu_frames(self) -> Self {
        let ScanoutMode { width, height, .. } = self.mode;
        output::arguments(format_args!(
            "DISPLAY no GPU output has a display: macOS is drawn on the GPU and copied to the \
             firmware's framebuffer on the other display adapter at {width}x{height}, {} mHz, \
             which is slower than a display on the GPU; if the screen does not change, the \
             firmware may have turned that adapter off\n",
            self.refresh_millihertz
        ));
        crate::status::info(&stela_boot_core::gpu_status::shown_by_copy(
            super::gpu::drawing_name().unwrap_or("GPU"),
        ));
        super::ident::set(
            super::ident::Kind::Display,
            format_args!(
                "{width}x{height} at {} mHz, copied to the firmware's framebuffer",
                self.refresh_millihertz
            ),
        );
        self
    }
}

impl Scanout for GopScanout {
    fn mode(&self) -> ScanoutMode {
        self.mode
    }

    fn refresh_millihertz(&self) -> u32 {
        self.refresh_millihertz
    }

    fn physical_size_mm(&self) -> Option<(u32, u32)> {
        self.size_mm
    }

    fn monitor(&self) -> Option<MonitorId> {
        self.monitor
    }

    /// The guest's DCP retime: the firmware framebuffer keeps its size and
    /// only its pacing moves, but the mode set can leave the panel's backlight
    /// off, so re-apply the Linux PWM level.
    fn set_refresh(&mut self, millihertz: u32) -> Result<()> {
        self.refresh_millihertz = millihertz;
        if self.lit {
            #[cfg(feature = "nvk")]
            crate::engine::gpu::display::request_relight();
        }
        Ok(())
    }

    /// The guest's display power: the firmware panel stays powered, but its
    /// PWM may have been left off, so light it again.
    fn set_power(&mut self, on: bool) -> Result<()> {
        self.lit = on;
        #[cfg(feature = "nvk")]
        {
            if on {
                if crate::engine::gpu::display::has_drm_backlight() {
                    crate::engine::gpu::display::request_relight();
                    Ok(())
                } else {
                    // No BACKLIGHT_RAW device: the pump's relight would only
                    // report -ENODEV, so refuse the wake instead of accepting
                    // a request that does nothing.
                    crate::engine::gpu::display::cancel_relight();
                    Err(refuse!(
                        "the firmware framebuffer has no backlight to relight"
                    ))
                }
            } else {
                crate::engine::gpu::display::cancel_relight();
                Err(refuse!("the firmware framebuffer cannot be turned off"))
            }
        }
        // The firmware framebuffer has no power control: without a relight
        // backend a power-on does nothing, so report the refusal (as the
        // default sink does) instead of a success that changed no output.
        #[cfg(not(feature = "nvk"))]
        {
            let _ = on;
            Err(refuse!(
                "the firmware framebuffer cannot change its power state"
            ))
        }
    }

    fn present(&mut self, rows: &[u8]) -> Result<()> {
        // Stela: the GPU read-back's working image is the frame; the CPU's
        // frames composed from the guest's planes are stale on this device.
        // CPU rows still stage underneath: a pending read may never supply
        // this batch, and acknowledging it unstaged would lose the damage.
        // A completed GPU read replaces these rows in `flush` when its
        // offer is still current.
        let frame = self.mode.width as usize * 4 * self.mode.height as usize;
        if rows.len() < frame {
            return Err(refuse!("presented frame is smaller than the scanout mode"));
        }
        // Stela: the panel showed only the cursor while the guest presented
        // thousands of frames. Tell the first frames and one every ten
        // seconds whether the frame the guest hands over holds anything but
        // black, and where its first non-black pixel is, so a black panel
        // from an empty frame is told apart from one the copy lost.
        {
            static SEEN: AtomicU64 = AtomicU64::new(0);
            let n = SEEN.fetch_add(1, Ordering::Relaxed) + 1;
            if n <= 3 || n % 600 == 0 {
                let width = self.mode.width as usize;
                let mut sampled = 0u64;
                let mut nonblack = 0u64;
                let mut first = None;
                for (index, pixel) in rows.chunks_exact(4).enumerate().step_by(16) {
                    sampled += 1;
                    if pixel[0] | pixel[1] | pixel[2] != 0 {
                        nonblack += 1;
                        if first.is_none() {
                            first = Some((
                                index % width,
                                index / width,
                                [pixel[2], pixel[1], pixel[0], pixel[3]],
                            ));
                        }
                    }
                }
                if self.trace {
                    crate::output::arguments(format_args!(
                        "SCANOUT present n={n} sampled={sampled} nonblack={nonblack} \
                         first={first:?}\n"
                    ));
                } else {
                    // Aggregate counts only: an exact pixel needs an explicit
                    // diagnostic opt-in (`--display-trace`).
                    crate::output::arguments(format_args!(
                        "SCANOUT present n={n} sampled={sampled} nonblack={nonblack}\n"
                    ));
                }
            }
        }
        with_staged(|staged| match staged {
            Some(staged) => {
                staged.frame.store(rows);
                // The frame is the CPU's composition again: a later partial
                // composition replaces its bottom layer from the planes, and
                // a pending GPU read of an earlier offer must not stage over
                // it.
                #[cfg(feature = "nvk")]
                {
                    if self.read_back {
                        static CLEARS: AtomicU64 = AtomicU64::new(0);
                        let c = CLEARS.fetch_add(1, Ordering::Relaxed) + 1;
                        if c <= 40 {
                            crate::output::arguments(format_args!(
                                "SCANOUT READ CLEAR why=cpu_present bytes={}\n",
                                rows.len()
                            ));
                        }
                    }
                    self.read_back = false;
                    if let Some(gpu) = self.gpu.as_mut() {
                        gpu.supersede_offer();
                    }
                }
                PRESENTS.fetch_add(1, Ordering::Relaxed);
                Ok(())
            }
            None => Err(refuse!("the firmware framebuffer has no staged frame")),
        })
    }

    fn try_present_gpu(
        &mut self,
        layers: &[stela_soc::scanout::Layer],
        _damage: Option<Range<usize>>,
        physical: &dyn Fn(u64) -> Option<u64>,
    ) -> Result<stela_soc::scanout::GpuPresent> {
        // Stela: the CPU composes the displayed frame (stable, and the cursor
        // shows). The surface is noted here; the flush reads its working
        // image and presents what the guest's fragment functions wrote, which
        // is the frame the display's planes cannot give on this device.
        #[cfg(not(feature = "nvk"))]
        let _ = (layers, physical);
        #[cfg(feature = "nvk")]
        {
            // A layered offer can create the read state without starting a
            // read; the next offer, now eligible, must start one at once
            // rather than wait for the probe timer. Repeated offers of the
            // same eligibility leave the interval to the timer.
            let had_pending = self.gpu.as_ref().is_some_and(|gpu| gpu.pending().is_some());
            let start = self.gpu.as_ref().is_none_or(|gpu| gpu.pending().is_none());
            let screen = [self.mode.width, self.mode.height];
            match crate::engine::gpu::display::compose_framebuffer(
                &mut self.gpu,
                layers,
                physical,
                true,
                start,
                screen,
            ) {
                Ok(()) => {
                    // These rows, if any follow, are this offer's fallback.
                    self.offered = true;
                    // A transition started this interval's read: keep the
                    // probe timer from starting another before it elapses.
                    if !had_pending && self.gpu.as_ref().is_some_and(|gpu| gpu.pending().is_some())
                    {
                        self.next_probe = host::rdtsc().saturating_add(self.probe_every);
                    }
                }
                Err(reason) => {
                    static REFUSED: AtomicBool = AtomicBool::new(false);
                    if !REFUSED.swap(true, Ordering::Relaxed) {
                        crate::output::arguments(format_args!(
                            "GPU WORKING probe declined: {reason}\n"
                        ));
                    }
                }
            }
        }
        Ok(stela_soc::scanout::GpuPresent::Declined(
            "the CPU composes the display; the GPU read-back probes the working image",
        ))
    }

    /// Whether a GPU read waits for the CPU's copy, or the next working-image
    /// probe is due.
    fn queued(&self) -> bool {
        #[cfg(feature = "nvk")]
        let queued = self
            .gpu
            .as_ref()
            .is_some_and(|gpu| gpu.pending().is_some() || host::rdtsc() >= self.next_probe);
        #[cfg(not(feature = "nvk"))]
        let queued = false;
        queued
    }

    /// Decodes the rows of a completed read-back to the frame the screen
    /// takes. A read still running, or one whose device went, leaves the
    /// next presents to the CPU until it completes.
    fn flush(&mut self) -> Result<()> {
        #[cfg(not(feature = "nvk"))]
        return Ok(());
        #[cfg(feature = "nvk")]
        {
            let width = self.mode.width as usize;
            let height = self.mode.height as usize;
            let row_bytes = width * 4;
            let now = host::rdtsc();
            let due = now >= self.next_probe;
            if due {
                self.next_probe = now.saturating_add(self.probe_every);
            }
            let Some(gpu) = self.gpu.as_mut() else {
                return Ok(());
            };
            let Some((serial, bytes_per_row, surface_height, writer_width)) = gpu.pending() else {
                // Presents can be rare while the guest is busy; the vblank flush
                // reads the last surface on its own timer instead, and presents
                // what the guest rendered.
                if due && gpu.can_probe() {
                    if let Err(reason) = gpu.start_probe(true) {
                        static REFUSED: AtomicBool = AtomicBool::new(false);
                        if !REFUSED.swap(true, Ordering::Relaxed) {
                            crate::output::arguments(format_args!(
                                "GPU WORKING probe declined: {reason}\n"
                            ));
                        }
                    }
                }
                return Ok(());
            };
            static SEEN: AtomicU64 = AtomicU64::new(0);
            let n = SEEN.fetch_add(1, Ordering::Relaxed) + 1;
            let log = n <= 40 || n % 600 == 0;
            let trace = self.trace;
            match gpu.completed() {
                Some(Ok(true)) => {
                    let Some(read) = gpu.take() else {
                        return Ok(());
                    };
                    let present = read.present;
                    let bpr = bytes_per_row as usize;
                    let rows = (surface_height as usize).min(height);
                    // The working image's texel: half floats (eight bytes) or
                    // full floats (sixteen), as the image was made.
                    let texel = read.texel as usize;
                    let surface = read.surface;
                    let texture = read.texture;
                    let codes = read.codes;
                    let srgb = read.srgb && !codes;
                    gpu.note_completed(read.generation);
                    let diag = {
                        static COMPLETED: AtomicU64 = AtomicU64::new(0);
                        let completed = COMPLETED.fetch_add(1, Ordering::Relaxed) + 1;
                        if completed <= 160 || completed % 20 == 0 {
                            struct Stats {
                                sampled: u64,
                                rgb_nz: u64,
                                ch_nz: [u64; 4],
                                alpha_pos: u64,
                                decoded_rgb_nz: u64,
                                decoded_a_zero: u64,
                                max: [f32; 4],
                                first: Option<(usize, usize, [f32; 4], [u8; 4])>,
                                /// Decoded luminance summed per cell of a
                                /// 32 by 18 grid, and how many samples each
                                /// took: where on the surface content is.
                                grid: [[u32; 32]; 18],
                                grid_n: [[u32; 32]; 18],
                            }
                            let scanned = gpu.with_generation(read.generation, || {
                                let mut stats = Stats {
                                    sampled: 0,
                                    rgb_nz: 0,
                                    ch_nz: [0; 4],
                                    alpha_pos: 0,
                                    decoded_rgb_nz: 0,
                                    decoded_a_zero: 0,
                                    max: [0.0; 4],
                                    first: None,
                                    grid: [[0; 32]; 18],
                                    grid_n: [[0; 32]; 18],
                                };
                                read.read_back
                                    .write_out(|offset, run| -> Result<()> {
                                        if codes || texel != 16 {
                                            return Ok(());
                                        }
                                        for y in (0..rows).step_by(2) {
                                            let start = offset as usize + y * bpr;
                                            let Some(source) = run.get(start..start + bpr) else {
                                                return Ok(());
                                            };
                                            for x in (0..width).step_by(16) {
                                                let at = x * texel;
                                                if at + texel > source.len() {
                                                    break;
                                                }
                                                let mut raw = [0.0f32; 4];
                                                let mut bits = [0u32; 4];
                                                for c in 0..4 {
                                                    bits[c] = u32::from_le_bytes(
                                                        source[at + c * 4..at + c * 4 + 4]
                                                            .try_into()
                                                            .unwrap(),
                                                    );
                                                    raw[c] = f32::from_bits(bits[c]);
                                                    if raw[c].is_finite() && raw[c] > 0.0 {
                                                        stats.max[c] = stats.max[c].max(raw[c]);
                                                    }
                                                    if bits[c] != 0 {
                                                        stats.ch_nz[c] += 1;
                                                    }
                                                }
                                                stats.sampled += 1;
                                                if bits[0] != 0 || bits[1] != 0 || bits[2] != 0 {
                                                    stats.rgb_nz += 1;
                                                }
                                                if raw[3] > 0.0 {
                                                    stats.alpha_pos += 1;
                                                }
                                                let decoded = [
                                                    texel_channel(16, source, at, 2, srgb),
                                                    texel_channel(16, source, at, 1, srgb),
                                                    texel_channel(16, source, at, 0, srgb),
                                                    texel_channel(16, source, at, 3, srgb),
                                                ];
                                                if decoded[0] | decoded[1] | decoded[2] != 0 {
                                                    stats.decoded_rgb_nz += 1;
                                                }
                                                if width != 0 && rows != 0 {
                                                    let cx = x * 32 / width;
                                                    let cy = y * 18 / rows;
                                                    if cx < 32 && cy < 18 {
                                                        let luma = u32::from(
                                                            decoded[0]
                                                                .max(decoded[1])
                                                                .max(decoded[2]),
                                                        );
                                                        stats.grid[cy][cx] += luma;
                                                        stats.grid_n[cy][cx] += 1;
                                                    }
                                                }
                                                if decoded[3] == 0 {
                                                    stats.decoded_a_zero += 1;
                                                }
                                                if stats.first.is_none()
                                                    && (bits[0] | bits[1] | bits[2]) != 0
                                                {
                                                    stats.first = Some((x, y, raw, decoded));
                                                }
                                            }
                                        }
                                        Ok(())
                                    })
                                    .ok()?;
                                Some(stats)
                            });
                            scanned.flatten().map(|stats| {
                                // Exact samples name guest pixels: only
                                // when the display trace asks for them.
                                let first = match trace {
                                    true => alloc::format!(" first={:?}", stats.first),
                                    false => alloc::string::String::new(),
                                };
                                crate::output::arguments(format_args!(
                                    "SCANOUT READ n={n} serial={serial} surface={surface} texture={texture} \
                                     present={present} completed={completed} rows={rows} bpr={bpr} \
                                     sampled={} rawrgb={} raw_ch={:?} alpha_pos={} dec_rgb={} dec_a0={} \
                                     max={:.4?}{first}\n",
                                    stats.sampled,
                                    stats.rgb_nz,
                                    stats.ch_nz,
                                    stats.alpha_pos,
                                    stats.decoded_rgb_nz,
                                    stats.decoded_a_zero,
                                    stats.max,
                                ));
                                if stats.grid_n.iter().flatten().any(|&n| n != 0) {
                                    for row in 0..18 {
                                        let mut line = [b' '; 32];
                                        for cell in 0..32 {
                                            let n = stats.grid_n[row][cell];
                                            if n == 0 {
                                                continue;
                                            }
                                            let average = stats.grid[row][cell] / n;
                                            line[cell] = match average {
                                                0 => b' ',
                                                1..=7 => b'.',
                                                8..=31 => b':',
                                                32..=95 => b'+',
                                                _ => b'#',
                                            };
                                        }
                                        crate::output::arguments(format_args!(
                                            "SCANOUT GRID y{:02} {}\n",
                                            row,
                                            core::str::from_utf8(&line)
                                                .unwrap_or("?")
                                        ));
                                    }
                                }
                                stats
                            })
                        } else {
                            None
                        }
                    };
                    let _ = diag;
                    if !codes && bpr < width * texel {
                        gpu.release(read);
                        return Err(refuse!(
                            "the read surface's rows are narrower than the screen"
                        ));
                    }
                    if !present {
                        // A probe: count the working image's pixels without
                        // touching the frame the CPU composed.
                        let mut sampled = 0u64;
                        let mut nonblack = 0u64;
                        let mut first = None;
                        // The whole copy-out runs under the generation guard:
                        // the device that made this read cannot retire (and
                        // free its staging) mid-copy.
                        let decoded = gpu.with_generation(read.generation, || {
                        read.read_back.write_out(|offset, run| -> Result<()> {
                        for y in 0..rows {
                            let start = offset as usize + y * bpr;
                            let Some(source) = run.get(start..start + bpr) else {
                                return Err(refuse!(
                                    "the read-back holds fewer rows than the screen"
                                ));
                            };
                            if trace && n <= 8 && y < 2 {
                                for x in 0..4 {
                                    let at = x * texel;
                                    let raw = &source[at..at + texel];
                                    crate::output::arguments(format_args!(
                                        "GPU READ PIXEL n={n} surface={surface} texture={texture} x={x} y={y} \
                                         texel={texel} raw={raw:02x?}\n"
                                    ));
                                }
                            }
                            let colors = texel / 4 * 3;
                            for x in (0..width).step_by(16) {
                                let at = x * texel;
                                sampled += 1;
                                if source[at..at + colors].iter().any(|&byte| byte != 0) {
                                    nonblack += 1;
                                    if first.is_none() {
                                        first = Some((
                                            x,
                                            y,
                                            [
                                                texel_channel(texel, source, at, 2, srgb),
                                                texel_channel(texel, source, at, 1, srgb),
                                                texel_channel(texel, source, at, 0, srgb),
                                                255,
                                            ],
                                        ));
                                    }
                                }
                            }
                        }
                        Ok(())
                        })
                    });
                        let Some(decoded) = decoded else {
                            gpu.release(read);
                            return Ok(());
                        };
                        gpu.release(read);
                        decoded?;
                        if trace {
                            crate::output::arguments(format_args!(
                                "SCANOUT gpu read n={n} serial={serial} surface={surface} \
                             texture={texture} bpr={bpr} height={rows} sampled={sampled} \
                             nonblack={nonblack} first={first:?} probe=true\n"
                            ));
                        } else {
                            crate::output::arguments(format_args!(
                                "SCANOUT gpu read n={n} serial={serial} surface={surface} \
                             texture={texture} bpr={bpr} height={rows} sampled={sampled} \
                             nonblack={nonblack} probe=true\n"
                            ));
                        }
                        return Ok(());
                    }
                    // A later composition may have stopped offering this
                    // read's surface while it was pending, may offer it
                    // transformed under other layers, or may offer newer
                    // content under the same surface id: its rows are no
                    // longer the frame as-is, so release it unstaged (the CPU
                    // composition already staged stands).
                    let (cur_offer, offer_simple, offer_premult, offer_surfaces) = gpu.diag_offer();
                    let offers = gpu.offers(surface);
                    let reject = if !offers {
                        Some("offers")
                    } else if !offer_simple {
                        Some("simple_offer")
                    } else if !gpu.bottom_offered(surface) {
                        // The simple offer's frame is its bottom layer's: an
                        // overlay's rows would replace the composition.
                        Some("bottom")
                    } else if rows < height {
                        Some("rows")
                    } else if codes && (bpr < row_bytes || (writer_width as usize) < width) {
                        Some("codes_bpr")
                    } else if !codes && bpr < width.saturating_mul(read.texel as usize) {
                        Some("bpr")
                    } else if codes && !offer_premult {
                        Some("not_premultiplied")
                    } else {
                        None
                    };
                    if let Some(reason) = reject {
                        static DROPS: AtomicU64 = AtomicU64::new(0);
                        let drop = DROPS.fetch_add(1, Ordering::Relaxed) + 1;
                        if drop <= 60 || drop % 20 == 0 {
                            crate::output::arguments(format_args!(
                                "SCANOUT READ DROP n={n} serial={serial} surface={surface} texture={texture} \
                                 reason={reason} offers={offers} read_offer={} cur_offer={cur_offer} \
                                 simple={offer_simple} premult={offer_premult} surfaces={offer_surfaces} \
                                 rows={rows}/{height} bpr={bpr} width={width} texel={texel} codes={codes} \
                                 writer_width={writer_width}\n",
                                read.offer
                            ));
                        }
                        gpu.release(read);
                        return Ok(());
                    }
                    let mut sampled = 0u64;
                    let mut nonblack = 0u64;
                    let mut first = None;
                    // A straight-alpha layer's color is weighted by its alpha
                    // over black; a premultiplied layer already is.
                    let straight = !gpu.simple_premultiplied();
                    let decoded = gpu.with_generation(read.generation, || {
                        read.read_back.write_out(|offset, run| -> Result<()> {
                            with_staged(|staged| {
                                let Some(staged) = staged else {
                                    return Ok(());
                                };
                                staged
                                    .frame
                                    .fill(Some(0..rows), &mut |y, row| -> Result<()> {
                                        let start = offset as usize + y * bpr;
                                        let Some(source) = run.get(start..start + bpr) else {
                                            return Err(refuse!(
                                                "the read-back holds fewer rows than the screen"
                                            ));
                                        };
                                        if codes {
                                            // The device copy holds XR10 codes, four
                                            // bytes a pixel: decode them to BGRA.
                                            let n = source.len().min(row_bytes) & !3;
                                            row[..n].copy_from_slice(&source[..n]);
                                            stela_soc::scanout::xr10_row(&mut row[..n]);
                                        } else {
                                            for (x, pixel) in
                                                row[..row_bytes].chunks_exact_mut(4).enumerate()
                                            {
                                                let at = x * texel;
                                                let alpha =
                                                    texel_channel(texel, source, at, 3, srgb);
                                                let over_black = |channel: u8| {
                                                    if straight {
                                                        ((u16::from(channel) * u16::from(alpha)
                                                            + 127)
                                                            / 255)
                                                            as u8
                                                    } else {
                                                        channel
                                                    }
                                                };
                                                pixel[0] = over_black(texel_channel(
                                                    texel, source, at, 2, srgb,
                                                ));
                                                pixel[1] = over_black(texel_channel(
                                                    texel, source, at, 1, srgb,
                                                ));
                                                pixel[2] = over_black(texel_channel(
                                                    texel, source, at, 0, srgb,
                                                ));
                                                pixel[3] = 255;
                                            }
                                        }
                                        if log {
                                            for (x, pixel) in row[..row_bytes]
                                                .chunks_exact(4)
                                                .enumerate()
                                                .step_by(16)
                                            {
                                                sampled += 1;
                                                if pixel[0] | pixel[1] | pixel[2] != 0 {
                                                    nonblack += 1;
                                                    if first.is_none() {
                                                        first = Some((
                                                            x,
                                                            y,
                                                            [
                                                                pixel[2], pixel[1], pixel[0],
                                                                pixel[3],
                                                            ],
                                                        ));
                                                    }
                                                }
                                            }
                                        }
                                        Ok(())
                                    })
                            })
                        })
                    });
                    let Some(decoded) = decoded else {
                        gpu.release(read);
                        return Ok(());
                    };
                    gpu.release(read);
                    decoded?;
                    // The kept rows are the GPU's working image now: a later
                    // partial composition keeps them under its layers instead of
                    // rebuilding the desktop from the guest's older planes.
                    self.read_back = true;
                    {
                        static STAGES: AtomicU64 = AtomicU64::new(0);
                        let stage = STAGES.fetch_add(1, Ordering::Relaxed) + 1;
                        if stage <= 80 || stage % 20 == 0 {
                            crate::output::arguments(format_args!(
                                "SCANOUT READ STAGE n={n} serial={serial} surface={surface} texture={texture} \
                                 stage={stage} sampled={sampled} nonblack={nonblack} first={first:?}\n"
                            ));
                        }
                    }
                    if log {
                        if trace {
                            crate::output::arguments(format_args!(
                                "SCANOUT gpu read n={n} serial={serial} surface={surface} \
                             texture={texture} bpr={bpr} height={rows} sampled={sampled} \
                             nonblack={nonblack} first={first:?}\n"
                            ));
                        } else {
                            crate::output::arguments(format_args!(
                                "SCANOUT gpu read n={n} serial={serial} surface={surface} \
                             texture={texture} bpr={bpr} height={rows} sampled={sampled} \
                             nonblack={nonblack}\n"
                            ));
                        }
                    }
                    Ok(())
                }
                Some(Ok(false)) => {
                    // A read that stops completing must not block every later
                    // frame: `start_probe` ages it out and reissues past the
                    // bound, preserving this read's present/probe kind.
                    if let Some(present) = gpu.pending_present() {
                        let _ = gpu.start_probe(present);
                    }
                    if log {
                        crate::output::arguments(format_args!(
                            "SCANOUT gpu read n={n} serial={serial} pending\n"
                        ));
                    }
                    Ok(())
                }
                Some(Err(error)) => {
                    // The submission was refused: the staging holds nothing
                    // the GPU wrote, so the read is dropped, not decoded.
                    if log {
                        crate::output::arguments(format_args!(
                            "SCANOUT gpu read n={n} serial={serial} refused: {error:?}\n"
                        ));
                    }
                    gpu.cancel_start();
                    if let Some(read) = gpu.take() {
                        gpu.release(read);
                    }
                    Ok(())
                }
                None => {
                    if log {
                        crate::output::arguments(format_args!(
                            "SCANOUT gpu read n={n} serial={serial} device lost\n"
                        ));
                    }
                    gpu.cancel_start();
                    if let Some(read) = gpu.take() {
                        gpu.release(read);
                    }
                    Ok(())
                }
            }
        }
    }

    fn try_present_rows(
        &mut self,
        damage: Option<Range<usize>>,
        fill: &mut dyn FnMut(usize, &mut [u8]) -> Result<()>,
    ) -> Result<bool> {
        // Stela: the working image the GPU read-back presents is the frame;
        // the CPU's composition from the guest's planes is stale on this
        // device. CPU rows still stage underneath (see `present`): acking
        // a swap while a read is pending would drop its damage if the
        // read never supplies this batch.
        // Stela: the panel showed only the cursor while the guest presented
        // thousands of frames. The DCP hands its rows over here, not through
        // `present`: tell the first calls and one every ten seconds whether
        // the rows hold anything but black, and where their first non-black
        // pixel is, so an empty frame is told apart from one the copy lost.
        static SEEN: AtomicU64 = AtomicU64::new(0);
        let n = SEEN.fetch_add(1, Ordering::Relaxed) + 1;
        let log = n <= 3 || n % 600 == 0;
        let trace = self.trace;
        let mut sampled = 0u64;
        let mut nonblack = 0u64;
        let mut first = None;
        let mut wrapped = |y: usize, row: &mut [u8]| {
            fill(y, row)?;
            if log && trace && y < 2 {
                for (x, pixel) in row.chunks_exact(4).take(4).enumerate() {
                    crate::output::arguments(format_args!(
                        "SCANOUT PIXEL n={n} x={x} y={y} bgra={pixel:?}\n"
                    ));
                }
            }
            if log {
                for (x, pixel) in row.chunks_exact(4).enumerate().step_by(16) {
                    sampled += 1;
                    if pixel[0] | pixel[1] | pixel[2] != 0 {
                        nonblack += 1;
                        if first.is_none() {
                            first = Some((x, y, [pixel[2], pixel[1], pixel[0], pixel[3]]));
                        }
                    }
                }
            }
            Ok(())
        };
        // What the kept frame holds, not only the rows this call changed: a
        // cursor's damage is a few rows, and the window above them may be
        // what the panel lacks.
        let height = self.mode.height as usize;
        let width = self.mode.width as usize;
        let mut kept_sampled = 0u64;
        let mut kept_nonblack = 0u64;
        let mut kept_first = None;
        #[cfg(feature = "nvk")]
        let full = damage
            .as_ref()
            .map_or(true, |rows| rows.start == 0 && rows.end >= height);
        // `try_present_gpu` saw this frame's layers when they reached it; a
        // present that stages rows without that offer is a new frame, and
        // the old GPU offer must not overwrite it.
        #[cfg(feature = "nvk")]
        let offered = core::mem::replace(&mut self.offered, false);
        #[cfg(feature = "nvk")]
        let read_back_before = self.read_back;
        #[cfg(feature = "nvk")]
        let gpu_simple = self.gpu.as_ref().is_some_and(|gpu| gpu.simple_offer());
        #[cfg(feature = "nvk")]
        let keeps_read_back = read_back_before && offered && gpu_simple;
        let result = with_staged(|staged| match staged {
            Some(staged) => {
                PRESENTS.fetch_add(1, Ordering::Relaxed);
                let filled = staged.frame.fill(damage, &mut wrapped);
                #[cfg(feature = "nvk")]
                if filled.is_ok() && !offered {
                    // A frame staged in place with no GPU offer: its rows are
                    // the CPU's, and an older read must not replace them.
                    if let Some(gpu) = self.gpu.as_mut() {
                        gpu.supersede_offer();
                    }
                    if read_back_before {
                        static CLEARS: AtomicU64 = AtomicU64::new(0);
                        let c = CLEARS.fetch_add(1, Ordering::Relaxed) + 1;
                        if c <= 40 {
                            crate::output::arguments(format_args!(
                                "SCANOUT READ CLEAR n={n} why=no_offer full={full} \
                                 keeps={keeps_read_back}\n"
                            ));
                        }
                    }
                    self.read_back = false;
                }
                #[cfg(feature = "nvk")]
                if filled.is_ok() && offered && read_back_before && !keeps_read_back {
                    // The offer no longer keeps the read-back's bottom layer
                    // (or never was the simple full-frame offer): the kept
                    // frame is the CPU's composition, not a GPU read-back.
                    static CLEARS: AtomicU64 = AtomicU64::new(0);
                    let c = CLEARS.fetch_add(1, Ordering::Relaxed) + 1;
                    if c <= 40 {
                        crate::output::arguments(format_args!(
                            "SCANOUT READ CLEAR n={n} why={} full={full}\n",
                            if gpu_simple {
                                "full_planes"
                            } else {
                                "not_simple"
                            }
                        ));
                    }
                    self.read_back = false;
                }
                if log {
                    for y in (0..height).step_by(64) {
                        for (x, pixel) in
                            staged.frame.row(y).chunks_exact(4).enumerate().step_by(64)
                        {
                            kept_sampled += 1;
                            if pixel[0] | pixel[1] | pixel[2] != 0 {
                                kept_nonblack += 1;
                                if kept_first.is_none() {
                                    kept_first =
                                        Some((x, y, [pixel[2], pixel[1], pixel[0], pixel[3]]));
                                }
                            }
                        }
                    }
                }
                filled.map(|()| true)
            }
            None => Ok(false),
        });
        if log {
            if trace {
                crate::output::arguments(format_args!(
                    "SCANOUT present n={n} sampled={sampled} nonblack={nonblack} \
                     first={first:?} kept_sampled={kept_sampled} \
                     kept_nonblack={kept_nonblack} kept_first={kept_first:?} \
                     width={width} height={height}\n"
                ));
            } else {
                // Aggregate counts only: an exact pixel needs an explicit
                // diagnostic opt-in (`--display-trace`).
                crate::output::arguments(format_args!(
                    "SCANOUT present n={n} sampled={sampled} nonblack={nonblack} \
                     kept_sampled={kept_sampled} kept_nonblack={kept_nonblack} \
                     width={width} height={height}\n"
                ));
            }
        }
        result
    }

    fn keeps_read_back(&self) -> bool {
        #[cfg(feature = "nvk")]
        {
            self.read_back
                && self.offered
                && self.gpu.as_ref().is_some_and(|gpu| gpu.simple_offer())
        }
        #[cfg(not(feature = "nvk"))]
        {
            false
        }
    }
}

const BYTES_PER_PIXEL: u64 = 4;
/// The guest framebuffer is whole 16 KiB pages.
const PAGE: u64 = 0x4000;

/// The kernel's boot framebuffer for a `width` by `height` screen, ending at
/// `dram_end`. Nothing copies it to the screen: the kernel's boot console
/// and verbose text there reach the boot log through the debug UART, and
/// Stela's own console keeps the screen until the DCP presents macOS's
/// first frame ([`GopScanout`]).
pub fn boot_framebuffer(
    (width, height): (usize, usize),
    dram_end: u64,
) -> Option<boot_bundle::Framebuffer> {
    let (width, height) = (width as u64, height as u64);
    let row_bytes = width * BYTES_PER_PIXEL;
    let bytes = (row_bytes * height).next_multiple_of(PAGE);
    Some(boot_bundle::Framebuffer {
        guest_pa: dram_end.checked_sub(bytes)?,
        bytes,
        row_bytes,
        width,
        height,
        bits_per_pixel: BYTES_PER_PIXEL * 8,
    })
}

/// The scanout of a machine whose only screen was the firmware's on a GPU
/// that amdgpu claimed headless: the guest's DCP keeps one connected monitor
/// at the firmware's mode, and its frames go nowhere until amdgpu can display.
pub struct HeadlessScanout {
    mode: ScanoutMode,
}

impl HeadlessScanout {
    pub fn new(width: usize, height: usize) -> Self {
        Self {
            mode: ScanoutMode {
                width: width as u32,
                height: height as u32,
                format: ScanoutFormat::Bgra8888,
            },
        }
    }
}

impl Scanout for HeadlessScanout {
    fn mode(&self) -> ScanoutMode {
        self.mode
    }

    fn present(&mut self, _: &[u8]) -> Result<()> {
        Ok(())
    }
}
