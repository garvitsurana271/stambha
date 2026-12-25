//! The display's frames composed by its GPU.
//!
//! Where the display's GPU serves Metal, the boot CPU shares the display's
//! three scanout buffers with that service once, and each composed swap
//! the DCP model offers ([`Scanout::try_present_gpu`]) is committed as a
//! composition of its damaged rows into the hidden buffer, from its
//! layers' guest pages. The hidden buffer's flip waits for the
//! composition: the next present or a flush on the boot CPU queues it once
//! the service shows it complete. A newer frame before then is composed
//! over it, the GPU running both in order, so the older one is replaced,
//! never torn. With `--hold-swaps on` the DCP keeps the newer swaps queued
//! until the driver took that flip ([`Composition::accepts_present`]), for
//! [`SETTLE_MS`] from the commit at most. A frame the CPU draws waits for
//! the composition until that same deadline. One still running then is drawn
//! over: its rows, an older frame's, land after the CPU's, in a buffer that
//! may be on screen by then. Once it ends, every buffer is drawn whole again
//! when it is next the hidden one ([`Display::invalidate`]), so its rows
//! show for a frame or two at most, where they stayed until the guest drew
//! those rows again (dev64's Iris Xe, 2026-12-04: after a display wake,
//! under the lock screen's GPU load, its screen glitched in parts).
//!
//! A lost device takes the shared buffers with it: the CPU composes until
//! the service serves a reopened device, a new generation
//! ([`SharedService::generation`]), and the buffers are then shared with it
//! again. Before test 5 a loss left the CPU composing for the rest of the
//! boot: dev64's display composed every frame on the CPU for the 520 s after
//! WindowServer's restart, its cursor flickering.
//!
//! With `--hybrid-scanout on`, a display whose own GPU runs no Metal
//! service, as an integrated GPU's panel on a laptop without a display mux,
//! shares its buffers with the service of the GPU that draws instead, as
//! Linux's PRIME render offload: that GPU composes into the display GPU's
//! buffers, which amdgpu then makes in system memory
//! ([`stela_drivers::gpu::metal::kms::set_system_scanout`]), and the
//! display's GPU flips them on its vblank, where the CPU copied each frame.
//!
//! [`Scanout::try_present_gpu`]: stela_soc::machine::Scanout::try_present_gpu
//! [`SharedService::generation`]: stela_drivers::gpu::metal::service::SharedService::generation
use super::{
    super::{client, gate},
    Node,
};
use crate::{engine::host, output};
use alloc::{sync::Arc, vec::Vec};
use core::ops::Range;
use stela_boot_core::scanout_wait::{self, PendingComposition, SETTLE_MS};
use stela_contracts::gate::MemoryRange;
use stela_drivers::gpu::metal::{
    binding::ComposeFormat,
    device::display::{DisplayFrame, DisplayLayer, DisplayPlane},
    error::Error,
    kms::Display,
    service::DisplayTarget,
};
use stela_soc::scanout::{GpuPresent, GpuStats, Layer, PixelFormat};

/// Why the CPU composes while the device that shared the display's buffers
/// is lost and no reopened one replaced it.
const LOST: &str = "the display's GPU device was lost";

/// Whether a display without a Metal service of its own is composed by the
/// GPU that draws (`--hybrid-scanout on`).
static HYBRID: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

/// `--hybrid-scanout`, chosen before any display is taken: on, an amdgpu
/// display's buffers are made in system memory and a display whose GPU
/// serves no Metal is composed by the GPU that draws.
pub(in crate::engine) fn set_hybrid(on: bool) {
    HYBRID.store(on, core::sync::atomic::Ordering::Relaxed);
    stela_drivers::gpu::metal::kms::set_system_scanout(on);
}

/// Whether a new frame waits until the one composed before it flips
/// (`--hold-swaps on`).
static HOLD_SWAPS: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

/// `--hold-swaps`, chosen before any display is taken.
pub(in crate::engine) fn set_hold_swaps(on: bool) {
    HOLD_SWAPS.store(on, core::sync::atomic::Ordering::Relaxed);
}

/// The GPU's composition of the display's frames.
#[derive(Default)]
pub(super) struct Composition {
    /// The display's buffers shared with its GPU's service, once shared.
    shared: Option<Shared>,
    /// The frame composed into the hidden buffer, whose flip waits for its
    /// composition: its serial and the counter at its commit.
    pending: Option<PendingComposition>,
    /// The last frame seen complete. The display tells whether its flip
    /// still waits to be taken ([`Self::unflipped`]).
    composed: Option<PendingComposition>,
    /// The serial of the last composition the CPU drew over while it ran
    /// ([`Self::settle`]), until it ends and the buffers are drawn whole.
    overdrawn: Option<u64>,
    /// Why the GPU composes none of the display's frames.
    refused: Option<&'static str>,
    /// The generation of the service's device that was lost holding the
    /// shared buffers: they are not shared again until a reopened device
    /// replaces it.
    lost: Option<u64>,
    /// The first refusal's details were reported, and a composition that
    /// outlasted [`SETTLE_MS`].
    reported: bool,
    outlasted: bool,
    stats: GpuStats,
}

struct Shared {
    service: &'static Arc<gate::Shared>,
    target: DisplayTarget,
    /// Each shared buffer's framebuffer and bytes per row.
    buffers: [(u32, u32); 3],
}

impl Composition {
    /// Composes `layers` into `display`'s hidden buffer on the GPU of
    /// `name`, or declines, which leaves the CPU to compose them.
    pub(super) fn offer(
        &mut self,
        name: &str,
        display: &mut Display<Node>,
        layers: &[Layer],
        damage: Option<Range<usize>>,
        physical: &dyn Fn(u64) -> Option<u64>,
        tsc_hz: u64,
    ) -> GpuPresent {
        if let Some(reason) = self.refused {
            return GpuPresent::Declined(reason);
        }
        let frame_layers = match display_layers(layers, physical) {
            Ok(frame_layers) => frame_layers,
            Err(reason) => return GpuPresent::Declined(reason),
        };
        if let Err(reason) = self.share(name, display) {
            return GpuPresent::Declined(reason);
        }
        // The frame before goes to the screen once composed; one still
        // being composed is composed over.
        let replaced = match self.composed() {
            Some(true) => {
                if self.ended(display, tsc_hz) {
                    // A refused flip is dropped: this frame replaces its
                    // frame in the same buffer.
                    let _ = display.present_drawn();
                }
                false
            }
            Some(false) => true,
            None => {
                // Its device was lost: its buffers are shared again with
                // the device that replaces it.
                self.forget_lost();
                return GpuPresent::Declined(LOST);
            }
        };
        self.redraw_overdrawn(display);
        self.drop_unflipped(display);
        let Some(shared) = &self.shared else {
            return GpuPresent::Declined("the display's buffers are not shared");
        };
        let (framebuffer, rows) = display.draw_rows(damage);
        let Some(index) = shared
            .buffers
            .iter()
            .position(|&(buffer, _)| buffer == framebuffer)
        else {
            return GpuPresent::Declined("the display's hidden buffer was not shared");
        };
        let frame = DisplayFrame {
            pitch: shared.buffers[index].1,
            width: display.size().0,
            rows: rows.start as u32..rows.end as u32,
            layers: frame_layers,
        };
        match shared
            .service
            .compose_display(&shared.target, index, &frame)
        {
            Ok((serial, copied)) => {
                let frame = PendingComposition::new(serial, host::rdtsc(), tsc_hz);
                if let Some(previous) = self.pending.replace(frame) {
                    self.note(
                        previous.committed,
                        tsc_hz,
                        display.refresh_millihertz(),
                        replaced,
                    );
                }
                self.stats.copied = self
                    .stats
                    .copied
                    .saturating_add(u32::try_from(copied).unwrap_or(u32::MAX));
                GpuPresent::Taken
            }
            Err(Error::DeviceLost) => {
                self.forget_lost();
                GpuPresent::Declined(LOST)
            }
            Err(Error::Unsupported(_)) => {
                GpuPresent::Declined("the GPU service was busy past its wait bound")
            }
            Err(error) => {
                self.report(name, "refused a display composition", error);
                GpuPresent::Declined("the display's GPU refused a composition")
            }
        }
    }

    /// Whether a composition waits for its flip.
    pub(super) fn pending(&self) -> bool {
        self.pending.is_some()
    }

    /// Whether the DCP may present another frame ([`scanout_wait::admits`]):
    /// always without `--hold-swaps on`, else once `display`'s driver took
    /// the last composed frame's flip. A stalled composition leaves the CPU
    /// fallback reachable.
    pub(super) fn accepts_present(&self, display: &Display<Node>) -> bool {
        let hold = HOLD_SWAPS.load(core::sync::atomic::Ordering::Relaxed);
        scanout_wait::admits(hold, self.pending, self.unflipped(display), host::rdtsc())
    }

    /// Queues the flip of the hidden buffer's composed frame once its
    /// composition completed, for the display's own flush, which follows, to
    /// ask for: asking here too repeated each request the display engine had
    /// just refused as busy. On the boot CPU, the display's buffers are
    /// shared first, so presents on any processor may compose.
    pub(super) fn flush(&mut self, name: &str, display: &mut Display<Node>, tsc_hz: u64) {
        if self.refused.is_none() {
            let _ = self.share(name, display);
        }
        match self.composed() {
            Some(true) => {
                if self.ended(display, tsc_hz) {
                    display.queue_drawn();
                }
            }
            Some(false) => {}
            None => self.forget_lost(),
        }
        self.redraw_overdrawn(display);
    }

    /// Before the CPU draws into the hidden buffer: waits for the
    /// composition there, for [`SETTLE_MS`] at most, and forgets it, as
    /// the CPU's frame replaces it. One still running is drawn over: once
    /// it ends, every buffer is drawn whole again ([`Self::redraw_overdrawn`]).
    pub(super) fn settle(&mut self, name: &str, display: &mut Display<Node>, tsc_hz: u64) {
        self.redraw_overdrawn(display);
        self.drop_unflipped(display);
        let Some(frame) = self.pending else {
            return;
        };
        while self.composed() == Some(false) {
            if !frame.waiting(host::rdtsc()) {
                if !core::mem::replace(&mut self.outlasted, true) {
                    output::arguments(format_args!(
                        "GPU {name}: a display composition outlasted {SETTLE_MS} ms; the CPU \
                         draws over it, and every scanout buffer is drawn whole again once it \
                         ends (each counted as gpu_overdrawn in DCP PACING)\n"
                    ));
                }
                self.overdrawn = Some(frame.serial);
                self.stats.overdrawn = self.stats.overdrawn.saturating_add(1);
                break;
            }
            core::hint::spin_loop();
        }
        self.pending = None;
        self.note(frame.committed, tsc_hz, display.refresh_millihertz(), true);
    }

    /// Once the last composition the CPU drew over has ended, or its
    /// device was lost, the rows it wrote late are no frame's: every
    /// buffer is drawn whole the next time it is the hidden one. The
    /// display's queue runs compositions in order, so a later one into
    /// that buffer can only follow it.
    fn redraw_overdrawn(&mut self, display: &mut Display<Node>) {
        let Some(serial) = self.overdrawn else {
            return;
        };
        let ended = self.shared.as_ref().is_none_or(|shared| {
            shared.service.display_composed(&shared.target, serial) != Some(false)
        });
        if ended {
            self.overdrawn = None;
            display.invalidate();
        }
    }

    /// The composed frame whose flip the driver has not taken: still busy
    /// with the flip before, or not asked, as another processor than the
    /// boot CPU saw the composition complete.
    fn unflipped(&self, display: &Display<Node>) -> Option<PendingComposition> {
        self.composed.filter(|_| display.frame_queued())
    }

    /// Before another frame is drawn into the hidden buffer: a composed one
    /// still waiting there for its flip is counted, as it is never shown.
    fn drop_unflipped(&mut self, display: &Display<Node>) {
        let dropped = self.unflipped(display).is_some();
        self.stats.unflipped = self.stats.unflipped.saturating_add(dropped.into());
        self.composed = None;
    }

    pub(super) fn take_stats(&mut self) -> GpuStats {
        core::mem::take(&mut self.stats)
    }

    /// Whether the pending composition completed: true with none, `None`
    /// once its device was lost or replaced.
    fn composed(&self) -> Option<bool> {
        let Some(frame) = self.pending else {
            return Some(true);
        };
        let shared = self.shared.as_ref()?;
        shared
            .service
            .display_composed(&shared.target, frame.serial)
    }

    /// The pending composition completed, if there was one: it is counted,
    /// and its flip is the caller's to queue.
    fn ended(&mut self, display: &Display<Node>, tsc_hz: u64) -> bool {
        let Some(frame) = self.pending.take() else {
            return false;
        };
        self.note(frame.committed, tsc_hz, display.refresh_millihertz(), false);
        self.composed = Some(frame);
        true
    }

    fn note(&mut self, committed: u64, tsc_hz: u64, millihertz: u32, replaced: bool) {
        let ticks = host::rdtsc().saturating_sub(committed);
        let ns = u64::try_from(u128::from(ticks) * 1_000_000_000 / u128::from(tsc_hz.max(1)))
            .unwrap_or(u64::MAX);
        self.stats.ended(ns, replaced, millihertz);
    }

    /// Shares `display`'s buffers with the service of its GPU `name`, on
    /// the boot CPU, where a DRM request completes at once.
    fn share(&mut self, name: &str, display: &mut Display<Node>) -> Result<(), &'static str> {
        if self.shared.is_some() {
            return Ok(());
        }
        let (service, drawer) = match gate::service_of(name) {
            Some(service) => (service, None),
            None if HYBRID.load(core::sync::atomic::Ordering::Relaxed) => {
                let (drawer, service) = gate::drawing_service(name).ok_or(
                    "no Metal service runs on the display's GPU or on another to lend it frames",
                )?;
                (service, Some(drawer))
            }
            None => return Err("no Metal service runs on the display's GPU"),
        };
        // The lost device's generation still serves: no reopened device to
        // share with yet.
        let generation = service.generation();
        if self.lost == Some(generation) {
            return Err(LOST);
        }
        let buffers = match display.share_buffers() {
            None => return Err("the display's buffers are shared from the boot CPU first"),
            Some(Err(error)) => {
                self.report(name, "shares no scanout buffer", error);
                return Err(self.refuse("the display's driver shares no scanout buffer"));
            }
            Some(Ok(buffers)) => buffers,
        };
        let descriptors: Vec<_> = buffers
            .iter()
            .map(|buffer| (buffer.fd, buffer.bytes as u64))
            .collect();
        match service.share_scanouts(&descriptors) {
            Ok(target) => {
                let again = self.lost.take().is_some();
                self.shared = Some(Shared {
                    service,
                    target,
                    buffers: buffers.map(|buffer| (buffer.framebuffer, buffer.pitch as u32)),
                });
                match drawer {
                    None if again => output::arguments(format_args!(
                        "GPU {name}: composes the display's frames into its shared scanout \
                         buffers again, on the device that replaced the lost one\n"
                    )),
                    None => output::arguments(format_args!(
                        "GPU {name}: composes the display's frames into its shared scanout buffers\n"
                    )),
                    Some(drawer) => output::arguments(format_args!(
                        "GPU {name}: GPU {drawer} composes the display's frames into its shared \
                         scanout buffers (--hybrid-scanout on), which it flips on its vblank\n"
                    )),
                }
                Ok(())
            }
            Err(Error::DeviceLost) => {
                // A lost device took none of the descriptors. Its reopened
                // successor takes the buffers, exported anew.
                for (fd, _) in descriptors {
                    client::close_descriptor(fd);
                }
                self.lost = Some(generation);
                Err(LOST)
            }
            Err(error) => {
                // The descriptors stay open: the driver may have taken some.
                self.report(name, "imports no scanout buffer", error);
                Err(self.refuse("the display's GPU imports no scanout buffer"))
            }
        }
    }

    /// The shared buffers' device was lost or replaced: the CPU composes
    /// until a device of another generation shares them again.
    fn forget_lost(&mut self) {
        self.pending = None;
        if let Some(shared) = self.shared.take() {
            self.lost = Some(shared.target.epoch());
        }
    }

    fn refuse(&mut self, reason: &'static str) -> &'static str {
        self.refused = Some(reason);
        reason
    }

    fn report(&mut self, name: &str, what: &str, error: impl core::fmt::Debug) {
        if !core::mem::replace(&mut self.reported, true) {
            output::arguments(format_args!(
                "GPU {name}: the display's GPU {what}: {error:?}\n"
            ));
        }
    }
}

/// `layers` as the compose kernel reads them: their planes' guest pages
/// by `physical`, or why the kernel cannot read them.
fn display_layers(
    layers: &[Layer],
    physical: &dyn Fn(u64) -> Option<u64>,
) -> Result<Vec<DisplayLayer>, &'static str> {
    if layers.len() > 4 {
        return Err("the GPU composes four layers at most");
    }
    let rect = |rect: stela_soc::scanout::Rect| [rect.x, rect.y, rect.width, rect.height];
    layers
        .iter()
        .map(|layer| {
            let mut planes = layer
                .planes(physical)
                .ok_or("a layer's pages did not resolve")?
                .into_iter()
                .map(|plane| DisplayPlane {
                    ranges: plane
                        .runs
                        .into_iter()
                        .map(|(address, bytes)| MemoryRange { address, bytes })
                        .collect(),
                    origin: plane.origin,
                });
            let color = planes.next().ok_or("a layer has its colour plane")?;
            let surface = layer.surface;
            let (format, alpha_stride) = match surface.format {
                PixelFormat::Bgra8888 => (ComposeFormat::Bgra8, 0),
                PixelFormat::Rgba8888 => (ComposeFormat::Rgba8, 0),
                PixelFormat::Argb2101010 => (ComposeFormat::Argb2101010, 0),
                PixelFormat::Xr10A8 { alpha_stride, .. } => (ComposeFormat::Xr10A8, alpha_stride),
                // The kernel reads extended-range codes with an alpha plane.
                PixelFormat::Xr10 => {
                    return Err("the GPU composes no opaque extended-range layer");
                }
            };
            Ok(DisplayLayer {
                color,
                alpha: planes.next(),
                stride: surface.stride,
                alpha_stride,
                format,
                premultiplied: layer.premultiplied,
                source: rect(layer.source),
                destination: rect(layer.destination),
                surface: layer.id,
            })
        })
        .collect()
}
