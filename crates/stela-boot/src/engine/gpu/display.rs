//! The guest's display on a bound GPU's output.
//!
//! Binding a GPU ends the firmware's framebuffer on it, so Stela's console
//! moves to the output's front buffer at once, where the modeled DCP's frames
//! follow it. A GPU driving no display leaves the firmware's scanout alone.
//!
//! The DCP model presents under the board's device lock, on whichever PE
//! made the device access. A DRM request from a PE other than the boot CPU
//! waits for the boot CPU to run Linux, and the boot CPU may be waiting for
//! that lock, so a present only copies rows into a hidden buffer there and
//! queues its page flip. The flip is requested on the boot CPU: by its own
//! presents, or by the display's flush at the next vblank, which the home
//! machine's device deadline brings there.
//!
//! Hot-plug: once a second the same flush on the boot CPU reads the
//! connectors as the driver last detected them, which its hot-plug
//! interrupts keep current. A display taken at start is set again when it
//! returns after being unplugged, and shows on an output connected later
//! when that output has its size or a larger native mode to scale it into.
//! When the firmware's screen is gone and no
//! display was taken, the bound GPUs are looked on until one shows a display
//! in the guest's mode, and probed anew every [`PROBE_LOOKS`] looks, as
//! Linux's output polling and fbdev helper take a display that appears late.
use super::client;
use crate::console::{self, Framebuffer};
use crate::engine::host;
use crate::{Result, output};
use alloc::sync::Arc;
use alloc::{boxed::Box, format, string::String, vec::Vec};
use core::ops::Range;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use core::{cell::UnsafeCell, ffi::c_int, ffi::c_void, ptr::NonNull};
use stela_contracts::refuse;
use stela_drivers::gpu::metal::binding::ComposeFormat;
use stela_drivers::gpu::metal::error::Error;
use stela_drivers::gpu::metal::kms::{self, Display, Drm, Error as DisplayError, Watched};
use stela_soc::machine::{MonitorId, Scanout, ScanoutFormat, ScanoutMode};
use stela_soc::scanout::{GpuPresent, GpuStats, Layer};

mod composition;
pub(in crate::engine) use composition::set_hybrid as set_hybrid_scanout;

/// The GPU's read of the guest's rendered surface into memory it owns: the
/// service that started it, the device generation then, and the read the CPU
/// has yet to decode.
///
/// Haswell has no device addresses, so the compose kernel's raw-address
/// writes reach nothing. The guest's rendered surface, though, lives in a
/// working image the copy engine reaches: the display reads it with the same
/// GPU copy a managed texture's `getBytes` takes, which does not hang on this
/// device, then decodes it to BGRA and hands the rows to the firmware
/// framebuffer.
pub(in crate::engine) struct GpuScanout {
    service: &'static Arc<super::gate::Shared>,
    epoch: u64,
    pending: Option<DisplayRead>,
    /// The two-plane IOSurfaces the last frame's layers named, whose working
    /// images later probes read.
    surfaces: Vec<u32>,
    /// The surface whose working image the next probe reads, and the texture
    /// over it; both are tried in turn.
    next_surface: usize,
    next_texture: usize,
    /// TSC ticks before the first probe; zero starts at once. Set to hold
    /// probes back while a long shader compile runs.
    start_after: u64,
    /// Probes waited on the pending read without it completing. A read
    /// whose copy never signals (boots 241-253: completes stop after the
    /// first few, and every later present shows the zero planes) is given
    /// up after this many probes and reissued, instead of blocking every
    /// later working-image read for the rest of the boot.
    pending_age: u32,
}

/// A display read whose command buffer's completion makes its rows readable:
/// the read-back, the color plane's bytes per row, the surface's height, and
/// whether the rows are decoded into the screen or only logged.
pub(in crate::engine) struct DisplayRead {
    pub(in crate::engine) read_back: stela_drivers::gpu::metal::device::resources::ReadBack,
    pub(in crate::engine) bytes_per_row: u32,
    pub(in crate::engine) height: u32,
    /// The bytes of one texel of the working image.
    pub(in crate::engine) texel: u32,
    /// The surface and the texture over it that this read's image belongs to.
    pub(in crate::engine) surface: u32,
    pub(in crate::engine) texture: u32,
    /// The read is of the device copy's XR10 codes, not of a working image's
    /// texels.
    pub(in crate::engine) codes: bool,
    pub(in crate::engine) present: bool,
}

impl GpuScanout {
    /// The read still waiting for the CPU's decode: its command buffer's
    /// serial, the row's bytes and the surface's height.
    pub(in crate::engine) fn pending(&self) -> Option<(u64, u32, u32)> {
        self.pending
            .as_ref()
            .map(|read| (read.read_back.serial(), read.bytes_per_row, read.height))
    }

    /// Whether the pending read completed: `None` once the device that made
    /// it was lost or replaced.
    pub(in crate::engine) fn completed(&self) -> Option<bool> {
        self.pending.as_ref().and_then(|read| {
            self.service
                .display_read_back_complete(self.epoch, &read.read_back)
        })
    }

    /// Takes the completed read for the CPU to decode.
    pub(in crate::engine) fn take(&mut self) -> Option<DisplayRead> {
        self.pending.take()
    }

    /// Frees `read`'s staging memory once nothing reads it.
    pub(in crate::engine) fn release(&self, read: DisplayRead) {
        self.service
            .release_display_read_back(self.epoch, read.read_back);
    }

    /// Whether a probe can start now: none is pending and a two-plane
    /// surface is known.
    pub(in crate::engine) fn can_probe(&self) -> bool {
        self.pending.is_none() && !self.surfaces.is_empty()
    }

    /// Starts a read of the known surface's working image; `present` decodes
    /// it into the screen, else it is only logged.
    pub(in crate::engine) fn start_probe(
        &mut self,
        present: bool,
    ) -> core::result::Result<(), &'static str> {
        if self.pending.is_some() {
            self.pending_age += 1;
            if self.pending_age < 300 {
                return Ok(());
            }
            // The pending copy never signalled: release it and issue a
            // fresh read below instead of probing planes forever.
            self.pending_age = 0;
            if let Some(read) = self.pending.take() {
                let service = self.service.clone();
                let epoch = self.epoch;
                service.release_display_read_back(epoch, read.read_back);
            }
        }
        if host::rdtsc() < self.start_after {
            return Ok(());
        }
        if self.surfaces.is_empty() {
            return Err("no two-plane surface is known");
        }
        let mut last = None;
        // Try every surface and every texture over it in turn: WindowServer
        // may render into one while the last encode names another.
        for _ in 0..self.surfaces.len() {
            let at = self.next_surface % self.surfaces.len();
            self.next_surface = self.next_surface.wrapping_add(1);
            let surface = self.surfaces[at];
            let candidates: Vec<u32> = match self.service.display_image_info(surface) {
                Ok(Some(info)) => info
                    .surface_textures
                    .iter()
                    .filter(|texture| texture.working != 0)
                    .map(|texture| texture.id)
                    .collect(),
                _ => Vec::new(),
            };
            let chosen = if candidates.is_empty() {
                None
            } else {
                let at = self.next_texture % candidates.len();
                self.next_texture = self.next_texture.wrapping_add(1);
                Some(candidates[at])
            };
            let started = match chosen {
                Some(texture) => self.service.begin_display_read_back_of(0, surface, texture),
                None => self.service.begin_display_read_back(0, surface),
            };
            match started {
                Ok((read_back, bytes_per_row, height, texel, texture)) => {
                    self.pending = Some(DisplayRead {
                        read_back,
                        bytes_per_row,
                        height,
                        texel,
                        surface,
                        texture,
                        codes: false,
                        present,
                    });
                    self.pending_age = 0;
                    return Ok(());
                }
                Err(error) => {
                    // A busy service turn is transient (a compile holds
                    // the service) and the image is still there to read:
                    // retry the working image at the next present instead
                    // of settling for the device copy's codes, which the
                    // encode never fills on this device (boots 241-246:
                    // one busy refusal at the first present kept every
                    // later present on the zero planes).
                    if matches!(&error, Error::Unsupported(m) if m.contains("busy GPU service")) {
                        last = Some(error);
                        continue;
                    }
                    // The device copy holds the codes the encode wrote; on
                    // this GPU the guest planes the CPU can reach stay zero.
                    if let Ok((read_back, bytes_per_row, height)) =
                        self.service.begin_display_planes_read_back(0, surface)
                    {
                        self.pending = Some(DisplayRead {
                            read_back,
                            bytes_per_row,
                            height,
                            texel: 4,
                            surface,
                            texture: 0,
                            codes: true,
                            present,
                        });
                        self.pending_age = 0;
                        return Ok(());
                    }
                    last = Some(error);
                }
            }
        }
        if let Some(error) = last {
            static REFUSED: AtomicU32 = AtomicU32::new(0);
            if REFUSED.fetch_add(1, Ordering::Relaxed) == 0 {
                output::arguments(format_args!("GPU READ refused: {error:?}\n"));
            }
        }
        Err("the GPU refused the display read")
    }
}

/// Notes `layers`' bottom two-plane surface, and, when `start`, starts a read
/// of its working image into host-cached memory by the GPU's read-back path.
/// The read is asynchronous: the caller decodes its rows once
/// [`GpuScanout::completed`] shows it complete, and presents them only when
/// `present`, else logs them and leaves the CPU's frame on screen.
pub(in crate::engine) fn compose_framebuffer(
    state: &mut Option<GpuScanout>,
    layers: &[Layer],
    physical: &dyn Fn(u64) -> Option<u64>,
    present: bool,
    start: bool,
) -> core::result::Result<(), &'static str> {
    let layers = composition::display_layers(layers, physical, true)?;
    // Every two-plane surface the frame's layers name; the window and the
    // cursor may sit on different surfaces, and the display surface itself
    // can stay black while a window's holds the content.
    let mut surfaces: Vec<u32> = Vec::new();
    for layer in &layers {
        if matches!(layer.format, ComposeFormat::Xr10A8)
            && layer.surface != 0
            && !surfaces.contains(&layer.surface)
        {
            surfaces.push(layer.surface);
        }
    }
    let surface = *surfaces
        .first()
        .ok_or("the display frame has no two-plane surface")?;
    if state.is_none() {
        let service = super::gate::shared().first().ok_or("no GPU service")?;
        output::arguments(format_args!(
            "GPU READ read-back host-cached generation={} surface={surface} surfaces={surfaces:?}\n",
            service.generation()
        ));
        match service.display_image_info(surface) {
            Ok(Some(info)) => output::arguments(format_args!(
                "GPU READ surface={surface} texture={} views={} pixel_format={:?} working={:?} \
                 base_layer={} layers={} extent={}x{} textures={:?}\n",
                info.texture,
                info.attachment_views,
                info.pixel_format,
                info.working_format,
                info.base_layer,
                info.layers,
                info.extent[0],
                info.extent[1],
                info.surface_textures
            )),
            Ok(None) => output::arguments(format_args!(
                "GPU READ surface={surface} has no working image\n"
            )),
            Err(error) => output::arguments(format_args!(
                "GPU READ surface={surface} info refused: {error:?}\n"
            )),
        }
        *state = Some(GpuScanout {
            service,
            epoch: service.generation(),
            pending: None,
            surfaces: surfaces.clone(),
            next_surface: 0,
            next_texture: 0,
            start_after: 0,
            pending_age: 0,
        });
    }
    let gpu = state.as_mut().ok_or("the read buffer is not shared")?;
    gpu.surfaces = surfaces;
    match start {
        true => gpu.start_probe(present),
        false => Ok(()),
    }
}

/// A GPU's primary node, the DRM master.
struct Node(c_int);

// SAFETY: Linux's DRM ioctls honor their UAPI bounds. `client::map` retains
// each mapping for the boot, and different dumb objects have distinct backing.
unsafe impl Drm for Node {
    fn control(&mut self, request: u32, argument: *mut c_void) -> i64 {
        client::control(self.0, request, argument)
    }

    fn map(&mut self, offset: u64, bytes: usize) -> Option<NonNull<u8>> {
        client::map(self.0, offset, bytes)
    }

    fn unmap(&mut self, pixels: NonNull<u8>, _: usize) {
        client::unmap(pixels);
    }

    fn immediate(&self) -> bool {
        on_boot_cpu()
    }
}

fn on_boot_cpu() -> bool {
    host::processor() == super::BOOT_CPU.load(Ordering::Relaxed)
}

/// How often the scanout reads its GPUs' connectors as the driver last
/// detected them ([`kms::detected`]).
const LOOK_SECONDS: u64 = 1;
/// Every this many looks, GPUs with no display taken have their connectors
/// probed anew, as Linux's output polling does every 10 s for connectors
/// whose hot-plug it is not told of.
const PROBE_LOOKS: u32 = 10;

/// The host scanout the modeled DCP presents to: a bound GPU's display, or,
/// when none was taken, the bound GPUs' open nodes, looked on until one
/// shows a display in the guest's mode. Looks run on the boot CPU only,
/// where a DRM request completes at once.
struct KmsScanout {
    /// The guest's mode, fixed when the DCP was placed.
    mode: ScanoutMode,
    refresh_millihertz: u32,
    size_mm: Option<(u32, u32)>,
    /// The identity of the monitor the guest's display was made for: the
    /// taken output's, or the firmware screen's while one is awaited.
    monitor: Option<MonitorId>,
    /// The GPU showing the display, and the display.
    display: Option<(String, Display<Node>)>,
    /// Without a display: the GPUs' open nodes to look on.
    waiting: Vec<(String, c_int)>,
    /// A frame was presented: a display taken later shows the guest's
    /// frames rather than Stela's console.
    presented: bool,
    /// A display was taken after a frame was presented and has shown none
    /// yet: the DCP model presents the frame on screen again, whole
    /// ([`Scanout::wants_frame`]), as macOS draws nothing new on a still
    /// screen until input.
    blank: bool,
    /// The counter at which the next look is due, and the looks so far.
    next_look: u64,
    looks: u32,
    tsc_hz: u64,
    /// A refused look was reported.
    reported: bool,
    /// The counter at the display's last vertical blank as the last look
    /// read it, when it could ([`Display::last_vblank_ns`]).
    vblank_tsc: Option<u64>,
    /// The display's frames its GPU composes.
    composition: composition::Composition,
    /// The outputs' power as the guest's display sleep and the lid's
    /// request ask ([`Self::follow_lid`]).
    panel: stela_boot_core::lid_panel::PanelPower,
    /// Last brightness level applied to the Linux `BACKLIGHT_RAW` device,
    /// so rapid keypresses step smoothly even during a DPCD AUX ramp.
    last_backlight: Option<u32>,
}

impl Scanout for KmsScanout {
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

    fn present(&mut self, rows: &[u8]) -> Result<()> {
        self.presented = true;
        let Some((name, display)) = &mut self.display else {
            // Shown nowhere: a display taken later asks every row of the
            // next frame, its buffers holding none.
            self.look();
            return Ok(());
        };
        self.composition.settle(name, display, self.tsc_hz);
        console::release();
        let presented = display.present(rows);
        self.blank &= presented.is_err();
        finish_present(display, presented)
    }

    /// Without a display a frame is taken whole and shown nowhere, its rows
    /// unasked, as in [`Self::present`].
    fn try_present_rows(
        &mut self,
        damage: Option<Range<usize>>,
        fill: &mut dyn FnMut(usize, &mut [u8]) -> Result<()>,
    ) -> Result<bool> {
        self.presented = true;
        let Some((name, display)) = &mut self.display else {
            self.look();
            return Ok(true);
        };
        self.composition.settle(name, display, self.tsc_hz);
        let prepared = display.prepare_rows(damage, fill)?;
        console::release();
        let presented = prepared.present();
        self.blank &= presented.is_err();
        finish_present(display, presented)?;
        Ok(true)
    }

    /// The display's GPU composes the frame into the hidden buffer, which
    /// flips once the composition completed ([`composition`]).
    fn try_present_gpu(
        &mut self,
        layers: &[Layer],
        damage: Option<Range<usize>>,
        physical: &dyn Fn(u64) -> Option<u64>,
    ) -> Result<GpuPresent> {
        let Some((name, display)) = &mut self.display else {
            return Ok(GpuPresent::Declined(
                "no GPU display shows the guest's frames",
            ));
        };
        let offered = self
            .composition
            .offer(name, display, layers, damage, physical, self.tsc_hz);
        if offered == GpuPresent::Taken {
            self.presented = true;
            self.blank = false;
            console::release();
        }
        Ok(offered)
    }

    fn take_gpu_stats(&mut self) -> GpuStats {
        self.composition.take_stats()
    }

    fn refresh_rates(&self) -> Vec<u32> {
        match &self.display {
            Some((_, display)) => display.refresh_rates(),
            None => alloc::vec![self.refresh_millihertz],
        }
    }

    /// Where a request must wait, the next flush on the boot CPU sets the
    /// mode; the vblanks take the new period at once.
    fn set_refresh(&mut self, millihertz: u32) -> Result<()> {
        let lit = self.panel.lit();
        let Some((_, display)) = &mut self.display else {
            // No GPU output runs the guest's mode: the firmware copy path
            // does. Accept the refresh and ask the pump to restore the
            // panel's backlight, rather than refusing every mode set.
            self.refresh_millihertz = millihertz;
            if lit {
                request_relight();
            }
            return Ok(());
        };
        display.set_refresh(millihertz).map_err(|error| {
            refuse!(
                "the GPU's display refused {millihertz} mHz: {error}",
                error = format!("{error:?}")
            )
        })?;
        if lit {
            // The mode set can leave the panel's outputs and PWM off; the
            // guest asked the display on, so light it again.
            if let Err(error) = display.set_power(true) {
                output::arguments(format_args!(
                    "GPU display refused to turn its outputs on after a mode set: {error:?}\n"
                ));
            }
            request_relight();
        }
        self.refresh_millihertz = millihertz;
        // The blank read before runs on the old period.
        self.vblank_tsc = None;
        Ok(())
    }

    /// The display's vertical blanks run on from the one the last look
    /// read; the model takes the age past whole periods.
    fn vblank_age_ns(&self) -> Option<u64> {
        let tsc = self.vblank_tsc?;
        let elapsed = host::rdtsc().saturating_sub(tsc);
        u64::try_from(u128::from(elapsed) * 1_000_000_000 / u128::from(self.tsc_hz.max(1))).ok()
    }

    fn queued(&self) -> bool {
        let looking = self.display.is_some() || !self.waiting.is_empty();
        let lid = self.display.is_some() && crate::engine::lid::dark() != self.panel.request();
        let brightness = BRIGHTNESS_EVENT.load(Ordering::Acquire) != 0;
        lid || brightness
            || (looking && host::rdtsc() >= self.next_look)
            || self
                .display
                .as_ref()
                .is_some_and(|(_, display)| display.queued())
            || self.composition.pending()
    }

    fn flush(&mut self) -> Result<()> {
        if let Some((name, display)) = &mut self.display {
            self.composition.flush(name, display, self.tsc_hz);
            let flushed = display.flush();
            finish_present(display, flushed)?;
        }
        self.follow_lid();
        self.follow_brightness();
        self.look();
        Ok(())
    }

    /// Display sleep turns the outputs off, and a wake lights them again;
    /// where a request must wait, the next flush on the boot CPU does it.
    /// With no display taken nothing of this scanout is lit.
    fn wants_frame(&self) -> bool {
        self.blank
    }

    /// A display the lid darkened stays dark through a wake
    /// ([`Self::follow_lid`]).
    fn set_power(&mut self, on: bool) -> Result<()> {
        // A sleeping display may have passed no flush since the lid moved.
        self.follow_lid();
        let lit = self.panel.guest(on);
        let Some((_, display)) = &mut self.display else {
            return Ok(());
        };
        display.set_power(lit).map_err(|error| {
            refuse!(
                "the GPU's display refused to turn its outputs {state}: {error}",
                state = if lit { "on" } else { "off" },
                error = format!("{error:?}")
            )
        })?;
        if lit {
            request_relight();
        }
        Ok(())
    }
}

/// Whether every output showing `display` is a built-in panel.
fn panels_only(display: &Display<Node>) -> bool {
    display.ports().all(|port| port.panel())
}

impl KmsScanout {
    /// Follow a move of the lid's request ([`crate::engine::lid`],
    /// `--lid method`) on the display taken, as the guest's display
    /// sleep's power is applied ([`stela_boot_core::lid_panel::PanelPower`]):
    /// a request for dark darkens a display shown on built-in panels alone,
    /// and its end lights the display again unless the guest's display
    /// sleeps. A display taken later follows the request at its first
    /// flush.
    fn follow_lid(&mut self) {
        use stela_boot_core::lid_panel::LidPower;
        let Some((name, display)) = &mut self.display else {
            return;
        };
        let dark = crate::engine::lid::dark();
        let Some(power) = self.panel.lid(dark, panels_only(display)) else {
            return;
        };
        let (lit, what) = match power {
            LidPower::Off => (false, "built-in panel off"),
            LidPower::On => (true, "built-in panel on"),
            LidPower::StaysOff => {
                output::arguments(format_args!(
                    "GPU {name}: lid: built-in panel stays off while the guest's display sleeps\n"
                ));
                return;
            }
            LidPower::KeptLit => {
                output::arguments(format_args!(
                    "GPU {name}: lid: the display shows on an external monitor too, so it stays \
                     as the guest's display sleep has it\n"
                ));
                return;
            }
        };
        match display.set_power(lit) {
            Ok(()) => {
                if lit {
                    request_relight();
                }
                output::arguments(format_args!("GPU {name}: lid: {what}\n"));
            }
            Err(error) => output::arguments(format_args!(
                "GPU {name}: lid: the display refused to turn its outputs {}: {error:?}\n",
                if lit { "on" } else { "off" }
            )),
        }
    }
    /// Apply a pending brightness-key notification from [`crate::engine::aml`]
    /// to the GPU's native Linux `BACKLIGHT_RAW` device (e.g. `amdgpu_bl0` on
    /// eDP OLED panels), outside ACPI's lock on the boot CPU. Only up, down
    /// and cycle step it, never to 0 ([`stela_boot_core::panel_backlight::step`]).
    fn follow_brightness(&mut self) {
        use stela_boot_core::panel_backlight;
        let event = BRIGHTNESS_EVENT.swap(0, Ordering::AcqRel);
        let what = match event {
            panel_backlight::NOTIFY_INC => "up",
            panel_backlight::NOTIFY_DEC => "down",
            panel_backlight::NOTIFY_CYCLE => "cycled",
            // None pending, or ZERO, OFF or another, which leave the panel
            // as it is; the boot log named each source once.
            _ => return,
        };
        let (hw_current, max) = match client::backlight_info() {
            Ok((current, max)) if max > 0 => (current, max),
            Ok(_) => return,
            Err(error) => {
                output::arguments(format_args!(
                    "GPU panel backlight: brightness {what} query refused ({error})\n"
                ));
                return;
            }
        };
        let from = self.last_backlight.unwrap_or(hw_current).min(max);
        let Some(to) = panel_backlight::step(from, max, event) else {
            return;
        };
        match client::backlight_set(to) {
            Ok(()) => {
                self.last_backlight = Some(to);
                output::arguments(format_args!(
                    "GPU panel backlight: brightness {what} {from} -> {to} of {max}\n"
                ));
            }
            Err(error) => output::arguments(format_args!(
                "GPU panel backlight: brightness {what} {from} -> {to} of {max} refused \
                 ({error})\n"
            )),
        }
    }

    fn new(
        mode: ScanoutMode,
        refresh_millihertz: u32,
        size_mm: Option<(u32, u32)>,
        monitor: Option<MonitorId>,
        tsc_hz: u64,
    ) -> Self {
        Self {
            mode,
            refresh_millihertz,
            size_mm,
            monitor,
            display: None,
            waiting: Vec::new(),
            presented: false,
            blank: false,
            next_look: host::rdtsc().saturating_add(tsc_hz.saturating_mul(LOOK_SECONDS)),
            looks: 0,
            tsc_hz,
            reported: false,
            vblank_tsc: None,
            composition: composition::Composition::default(),
            panel: stela_boot_core::lid_panel::PanelPower::new(),
            last_backlight: None,
        }
    }

    /// When a look is due and this is the boot CPU: watch the display's
    /// connector, else look for a display on the waiting GPUs.
    fn look(&mut self) {
        let now = host::rdtsc();
        if now < self.next_look || !on_boot_cpu() {
            return;
        }
        self.next_look = now.saturating_add(self.tsc_hz.saturating_mul(LOOK_SECONDS));
        self.looks = self.looks.wrapping_add(1);
        match &mut self.display {
            Some((name, display)) => {
                // Linux's clock and the counter read together date the
                // blank on the counter.
                self.vblank_tsc = display.last_vblank_ns().and_then(|blank| {
                    let (tsc, now) = (host::rdtsc(), client::now_ns());
                    let age = u128::from(now.checked_sub(blank)?);
                    let ticks = age * u128::from(self.tsc_hz) / 1_000_000_000;
                    Some(tsc.saturating_sub(u64::try_from(ticks).ok()?))
                });
                // A monitor connected under a closed lid, as a dock's: the
                // display lights, so this look shows the picture there.
                if self.panel.lid_dark() && display.external_waiting() {
                    use stela_boot_core::lid_panel::LidPower;
                    match self.panel.external() {
                        Some(LidPower::On) => match display.set_power(true) {
                            Ok(()) => output::arguments(format_args!(
                                "GPU {name}: lid: an external monitor connected, so the display \
                                 lights to show on it\n"
                            )),
                            Err(error) => output::arguments(format_args!(
                                "GPU {name}: lid: an external monitor connected, but the display \
                                 refused to light: {error:?}\n"
                            )),
                        },
                        Some(_) => output::arguments(format_args!(
                            "GPU {name}: lid: an external monitor connected; the display lights \
                             at the guest's wake\n"
                        )),
                        None => {}
                    }
                }
                let watched = display.watch();
                report_watched(name, display, watched);
                crate::engine::lid::shown_externally(!panels_only(display));
                report_listings(name, display);
                if let Some(error) = watched.error
                    && !core::mem::replace(&mut self.reported, true)
                {
                    output::arguments(format_args!(
                        "GPU {name}: display request refused: {error:?}; the other outputs \
                         are still read and set\n"
                    ));
                }
            }
            None => self.attach(self.looks.is_multiple_of(PROBE_LOOKS)),
        }
    }

    /// Take the first waiting GPU's display in the guest's mode, reading
    /// each GPU's connectors as last detected unless `probe`.
    fn attach(&mut self, probe: bool) {
        let wanted = (self.mode.width, self.mode.height);
        let mut index = 0;
        while let Some((name, fd)) = self.waiting.get(index) {
            let fd = *fd;
            if !probe && kms::detected(&mut Node(fd)) != Ok(true) {
                index += 1;
                continue;
            }
            match Display::take_fitting(
                Node(fd),
                kms::Wanted::Size(wanted),
                &stela_soc::dcp::modes::advertisable,
            ) {
                Ok(mut display) if display.size() == wanted => {
                    output::arguments(format_args!("GPU {name}: display detected after start\n"));
                    report_ports(name, &display);
                    report_outputs(name, &display);
                    report_listings(name, &mut display);
                    let screen = screen(&display);
                    match self.presented {
                        // The guest's frame on screen shows here at once,
                        // presented again, and a stop's reason.
                        true => console::parked_on(screen),
                        false => crate::status::take_screen(Some(screen)),
                    }
                    self.blank = self.presented;
                    // The guest may have asked its display on before this
                    // scanout took one; a display taken now starts as the
                    // panel power says, and its mode set may have left the
                    // backlight off.
                    let lit = self.panel.lit();
                    if let Err(error) = display.set_power(lit) {
                        output::arguments(format_args!(
                            "GPU {name}: display refused to turn its outputs {}: {error:?}\n",
                            if lit { "on" } else { "off" }
                        ));
                    } else if lit {
                        request_relight();
                    }
                    let (name, _) = self.waiting.swap_remove(index);
                    for (_, fd) in self.waiting.drain(..) {
                        client::close_descriptor(fd);
                    }
                    self.display = Some((name, display));
                    self.reported = false;
                    return;
                }
                Ok(mut display) => {
                    // No output runs the guest's size itself, which the
                    // output that gives the picture's timing must; the
                    // outputs are turned off, their buffers and the node
                    // given back, and the GPU is looked on no more.
                    let (width, height) = display.size();
                    output::arguments(format_args!(
                        "GPU {name}: display detected after start has no {}x{} mode, \
                         which macOS draws, only {width}x{height}: not shown\n",
                        wanted.0, wanted.1
                    ));
                    report_listings(name, &mut display);
                    let Node(fd) = display.release();
                    client::close_descriptor(fd);
                    self.waiting.swap_remove(index);
                }
                Err(DisplayError::NoOutput) => index += 1,
                Err(error) => {
                    if !core::mem::replace(&mut self.reported, true) {
                        output::arguments(format_args!(
                            "GPU {name}: display look refused: {error:?}\n"
                        ));
                    }
                    index += 1;
                }
            }
        }
    }
}

/// What a look read of `display`'s connectors, one line for each change.
fn report_watched(name: &str, display: &Display<Node>, watched: Watched) {
    let lines = [
        (watched.lost, "display disconnected"),
        (watched.restored, "display connected again"),
        (watched.joined, "display added on a new output"),
        (
            watched.scaled,
            "added or returned output has no mode of the display's size: picture scaled into \
             its native mode",
        ),
        (
            watched.unshown,
            "connected output still has no free mode or controller in the display's size: \
             left dark",
        ),
        (
            watched.modeless,
            "display connected again has no mode of the display's size: left dark",
        ),
        (
            watched.smaller,
            "dark output's native mode is smaller than the display's size, and the picture is \
             only scaled up",
        ),
        (
            watched.refused,
            "display connected again refused its mode: left dark",
        ),
    ];
    for (count, what) in lines {
        if count != 0 {
            output::arguments(format_args!(
                "GPU {name}: {what} ({count}); {} outputs run it\n",
                display.outputs()
            ));
        }
    }
}

/// Each connector the take or the last look read, one line for each: every
/// mode it lists, the one it runs and why each other was passed over, so a
/// size or a rate macOS was not offered is told from one the monitor's
/// output never listed. A take names every connected output once; a look
/// names an output when it shows the picture or is given up on.
fn report_listings(name: &str, display: &mut Display<Node>) {
    for listing in display.listings() {
        output::arguments(format_args!("GPU {name}: output {listing}\n"));
    }
}

/// Whether a display taken shows on a laptop's built-in panel, whose
/// backlight is set apart from the picture ([`panel_shown`]).
static PANEL: AtomicBool = AtomicBool::new(false);
/// Whether the GPU's Linux driver registered a `BACKLIGHT_RAW` device (e.g.
/// `amdgpu_bl0`), which brightness keys then drive directly instead of `_BCM`.
static DRM_BACKLIGHT: AtomicBool = AtomicBool::new(false);
/// Pending ACPI brightness-key notification (`NOTIFY_INC`/`NOTIFY_DEC`/etc.)
/// relayed lock-free from [`crate::engine::aml`] to [`KmsScanout::flush`].
static BRIGHTNESS_EVENT: AtomicU32 = AtomicU32::new(0);

/// Whether a GPU's display shows on a built-in panel (eDP, LVDS or DSI).
pub(in crate::engine) fn panel_shown() -> bool {
    PANEL.load(Ordering::Relaxed)
}

/// Record whether the GPU registered a native Linux `BACKLIGHT_RAW` device.
pub(super) fn set_drm_backlight(present: bool) {
    DRM_BACKLIGHT.store(present, Ordering::Release);
}

/// Whether brightness keys should drive the GPU's Linux `BACKLIGHT_RAW` device.
pub(in crate::engine) fn has_drm_backlight() -> bool {
    DRM_BACKLIGHT.load(Ordering::Acquire)
}

/// Queue a brightness-key notification for [`KmsScanout::flush`].
pub(in crate::engine) fn request_brightness(event: u32) {
    BRIGHTNESS_EVENT.store(event, Ordering::Release);
}

/// Re-apply the Linux `BACKLIGHT_RAW` device's full level after a display
/// mode or power change. A KMS mode set can leave the panel's PWM off even
/// though the connector still shows the picture; the boot set it to its
/// maximum, and the guest's `setBrightnessCorrection(1.0)` asks for that too.
pub(crate) fn relight_panel() {
    // Route the power request through the guest/client operation, as the
    // brightness already is: its handler runs in a Linux task, where
    // stela_linux_current() is valid. Calling the host driver directly from
    // the GPU pump hits stela_linux_current()'s ud2.
    match client::backlight_info() {
        Ok((_, max)) => {
            let _ = client::backlight_power(true);
            match client::backlight_set(max) {
                Ok(()) => output::arguments(format_args!(
                    "GPU panel backlight: re-applied {max} of {max}\n"
                )),
                Err(error) => output::arguments(format_args!(
                    "GPU panel backlight: re-apply of {max} refused ({error})\n"
                )),
            }
        }
        Err(error) => output::arguments(format_args!(
            "GPU panel backlight: query refused ({error})\n"
        )),
    }
}

static RELIGHT: AtomicBool = AtomicBool::new(false);

/// Request a backlight re-apply from a DCP call. The `BACKLIGHT_RAW`
/// operation waits for the GPU service's turn, which a guest's display call
/// must not: the request is applied on the next GPU pump.
pub(crate) fn request_relight() {
    RELIGHT.store(true, Ordering::Release);
}

/// Apply a requested backlight re-apply on the GPU pump.
pub(crate) fn apply_relight() {
    if RELIGHT.swap(false, Ordering::AcqRel) {
        relight_panel();
    }
}

/// The connectors `display` shows on, the one that paces it first, which
/// tells a laptop panel on this GPU (eDP) from an external monitor.
fn report_ports(name: &str, display: &Display<Node>) {
    let mut ports = String::new();
    for port in display.ports() {
        if !ports.is_empty() {
            ports.push_str(", ");
        }
        let _ = core::fmt::write(&mut ports, format_args!("{port}"));
        if port.panel() {
            PANEL.store(true, Ordering::Relaxed);
            ports.push_str(" (built-in panel)");
        }
    }
    output::arguments(format_args!("GPU {name}: display shows on {ports}\n"));
}

/// How many outputs show `display` and how many connected ones cannot,
/// when that is more than the one output, then each output that scales the
/// picture and why others stay dark.
fn report_outputs(name: &str, display: &Display<Node>) {
    let (shown, unshown) = (display.outputs(), display.unshown());
    if shown <= 1 && unshown == 0 {
        return;
    }
    let (width, height) = display.size();
    output::arguments(format_args!(
        "GPU {name}: display on {shown} outputs, {unshown} connected without a free \
         {width}x{height} mode or controller\n"
    ));
    for kms::Scaled { native, picture } in display.scaled() {
        output::arguments(format_args!(
            "GPU {name}: an output has no {width}x{height} mode: it runs {}x{} and the picture \
             fills {}x{} of it\n",
            native.0, native.1, picture.0, picture.1
        ));
    }
    let smaller = display.smaller();
    if smaller != 0 {
        output::arguments(format_args!(
            "GPU {name}: {smaller} dark outputs have a native mode smaller than \
             {width}x{height}; the picture is only scaled up\n"
        ));
    }
    if let Some(error) = display.refused() {
        output::arguments(format_args!(
            "GPU {name}: scaling an output was refused: {error:?}; it stays dark\n"
        ));
    }
}

fn finish_present(display: &Display<Node>, presented: Result<(), DisplayError>) -> Result<()> {
    // A stop's reason shows on the buffer that does.
    console::parked_on(screen(display));
    presented.map_err(|error| {
        refuse!(
            "the GPU's display refused a frame: {error}",
            error = format!("{error:?}")
        )
    })
}

/// `display`'s front buffer as a screen.
fn screen(display: &Display<Node>) -> Framebuffer {
    let (width, height) = display.size();
    let (pixels, pitch) = display.front();
    Framebuffer::linear(
        pixels.as_ptr() as usize,
        width as usize,
        height as usize,
        pitch / size_of::<u32>(),
    )
}

/// What [`take`] left, until the board's DCP takes it: the display taken,
/// else the nodes of the GPUs that had none.
struct Taken(UnsafeCell<Displays>);

/// The display a GPU took with that GPU's name, and the named nodes of the
/// GPUs still without one.
type Displays = (Option<(String, Display<Node>)>, Vec<(String, c_int)>);

// SAFETY: only the boot CPU's start reaches it, once each way.
unsafe impl Sync for Taken {}

static TAKEN: Taken = Taken(UnsafeCell::new((None, Vec::new())));
/// The bound GPU whose output [`take`] took, or `usize::MAX`.
static TAKEN_INDEX: AtomicUsize = AtomicUsize::new(usize::MAX);

/// The bound GPU, by its index, whose output took the connected display.
pub(super) fn taken_index() -> Option<usize> {
    let index = TAKEN_INDEX.load(Ordering::Relaxed);
    (index != usize::MAX).then_some(index)
}

/// Which GPU showed the firmware's picture.
#[derive(Clone, Copy)]
pub(in crate::engine) enum Shown<'a> {
    /// The firmware left no screen.
    Nothing,
    /// A screen whose PCI function was not found.
    Unknown,
    /// This function's.
    By(&'a str),
}

/// How long the GPU that showed the firmware's picture may take to detect
/// its display again. The GPU's reset ends the signal, and a monitor that
/// then searches its inputs drops hot-plug detect for some seconds; Linux
/// takes such a display when its hot-plug event arrives. A display later
/// still is taken by the scanout's looks. The same time is given to an
/// output the firmware lit while another output of the GPU already detects
/// its monitor ([`kms::returning`]): the guest's size and rates are set
/// once, by the take, and are the firmware-lit monitor's when it returns
/// in this time.
const RETURN_SECONDS: u64 = 8;
/// The pause between two detections in that time.
const RETURN_STEP_MILLIS: u64 = 100;

/// Moves the display to the first bound GPU with an output, the GPUs that
/// draw first and then those that only show (`claim_all`'s order), in the
/// monitor's own mode that macOS can be told of, else in the mode of
/// `wanted` pixels, the firmware's, if it has it: the guest's mode is not
/// set yet and follows the display taken. The GPU that showed the firmware's
/// picture, or the one GPU bound when that is unknown, has a display known
/// or likely to exist, so it is awaited within [`RETURN_SECONDS`], once.
/// What stops one GPU is reported with what its connectors detected, and
/// its node is kept for the scanout's looks.
pub(in crate::engine) fn take(
    wanted: (usize, usize),
    firmware: Shown<'_>,
    size: Option<(u32, u32)>,
) {
    take_from(0, wanted, firmware, size);
}

/// [`take`] over the bound GPUs from index `first` on, the GPUs a fallback
/// started, where no display was taken before.
pub(in crate::engine) fn take_from(
    first: usize,
    wanted: (usize, usize),
    firmware: Shown<'_>,
    size: Option<(u32, u32)>,
) {
    let Some(gpu) = super::installed() else {
        return;
    };
    let wanted = (wanted.0 as u32, wanted.1 as u32);
    let bound = &gpu.start.bound;
    // SAFETY: the one boot CPU, before any reader.
    let (taken, waiting) = unsafe { &mut *TAKEN.0.get() };
    if taken.is_some() {
        return;
    }
    for (index, bound_gpu) in bound.iter().enumerate().skip(first) {
        let name = &bound_gpu.name;
        let Some(fd) = client::minor(index).and_then(client::open_node) else {
            continue;
        };
        let began = host::rdtsc();
        let awaited = match firmware {
            Shown::By(function) => function == name.as_str(),
            // Not one below a bridge that forwards none of the screen.
            Shown::Unknown => bound.len() == 1 && bound_gpu.shows_screen,
            Shown::Nothing => false,
        };
        let patience = match awaited {
            true => RETURN_SECONDS.saturating_mul(gpu.tsc_hz),
            false => 0,
        };
        let pause = || {
            let step = host::rdtsc();
            while host::rdtsc().wrapping_sub(step) < gpu.tsc_hz / 1000 * RETURN_STEP_MILLIS {
                core::hint::spin_loop();
            }
        };
        // `absent`: an output the firmware lit still detected no display
        // when the wait for it ended.
        let (result, absent) = loop {
            let patient = host::rdtsc().wrapping_sub(began) < patience;
            // The monitor the firmware showed on gives the picture its
            // size, its rates and its name: while it is not detected again
            // another monitor of this GPU does not give them in its place.
            let absent = patience != 0 && kms::returning(&mut Node(fd)) == Ok(true);
            if absent && patient {
                pause();
                continue;
            }
            match Display::take_fitting(
                Node(fd),
                match size {
                    Some(size) => kms::Wanted::Size(size),
                    None => kms::Wanted::Native(wanted),
                },
                &stela_soc::dcp::modes::advertisable,
            ) {
                Err(DisplayError::NoOutput) if patient => pause(),
                result => break (result, absent),
            }
        };
        let waited_ms = host::rdtsc().wrapping_sub(began) / (gpu.tsc_hz / 1000).max(1);
        match result {
            Ok(mut display) => {
                if absent {
                    output::arguments(format_args!(
                        "GPU {name}: an output the firmware lit detected no display in \
                         {waited_ms} ms, so another output gives the picture its size\n"
                    ));
                } else if waited_ms >= RETURN_STEP_MILLIS {
                    output::arguments(format_args!(
                        "GPU {name}: display detected after {waited_ms} ms\n"
                    ));
                }
                let (width, height) = display.size();
                output::arguments(format_args!(
                    "GPU {name}: display runs {width}x{height} at {} mHz\n",
                    display.refresh_millihertz()
                ));
                crate::engine::ident::set(
                    crate::engine::ident::Kind::Display,
                    format_args!(
                        "{width}x{height} at {} mHz on an output of GPU {name}",
                        display.refresh_millihertz()
                    ),
                );
                if size.is_none() && !display.preferred_listed() {
                    output::arguments(format_args!(
                        "GPU {name}: the output lists no preferred mode (its EDID marks none, or \
                         Linux left out the monitor's own mode as past the link's clock), so it \
                         runs its first listed mode, as Linux does\n"
                    ));
                }
                report_ports(name, &display);
                // A GPU that serves no Metal device shows what another
                // draws: the display is wired to it (a laptop's panel on its
                // integrated GPU), and each frame is copied into its buffer.
                let chosen = super::gate::metal_choice(bound, Some(index));
                if !chosen.serve.contains(&index)
                    && let Some(&drawing) = chosen.serve.first()
                {
                    output::arguments(format_args!(
                        "GPU {name}: the connected display is on this GPU, so it shows the \
                         frames GPU {} draws, each copied into its buffer and flipped on its \
                         own vblank\n",
                        bound[drawing].name
                    ));
                }
                TAKEN_INDEX.store(index, Ordering::Relaxed);
                report_outputs(name, &display);
                report_listings(name, &mut display);
                crate::status::take_screen(Some(screen(&display)));
                for (_, fd) in waiting.drain(..) {
                    client::close_descriptor(fd);
                }
                *taken = Some((name.clone(), display));
                return;
            }
            Err(error) => {
                output::arguments(format_args!(
                    "GPU {name}: no display after {waited_ms} ms: {error:?}\n"
                ));
                match kms::survey(&mut Node(fd)) {
                    Ok(seen) => {
                        for seen in seen {
                            output::arguments(format_args!("GPU {name}: output {seen}\n"));
                        }
                    }
                    Err(error) => output::arguments(format_args!(
                        "GPU {name}: outputs unreadable: {error:?}\n"
                    )),
                }
                waiting.push((name.clone(), fd));
            }
        }
    }
}

/// The mode of the display [`take`] took, before the board's DCP takes it.
pub(in crate::engine) fn taken_size() -> Option<(usize, usize)> {
    // SAFETY: the one boot CPU, after `take` and before `scanout`.
    let taken = unsafe { &(*TAKEN.0.get()).0 };
    taken.as_ref().map(|(_, display)| {
        let (width, height) = display.size();
        (width as usize, height as usize)
    })
}

/// Give up the display [`take`] took and the nodes it kept, as amdgpu's
/// reset of their GPU left them: the reset unmapped the display's buffers
/// and holds the display's lock until it ends. Nothing is released, as a
/// release calls the driver that waits for that end, and the console stops
/// drawing on the unmapped buffer, which a draw would fault on.
pub(in crate::engine) fn abandon() {
    // SAFETY: the one boot CPU, after `take`.
    let (taken, waiting) = unsafe { &mut *TAKEN.0.get() };
    let had = taken.is_some();
    if let Some(display) = taken.take() {
        core::mem::forget(display);
    }
    let nodes = waiting.len();
    core::mem::forget(core::mem::take(waiting));
    if had && !crate::console::forget_screen() {
        output::arguments(format_args!(
            "GPU display: the console was busy as its screen was given up\n"
        ));
    }
    output::arguments(format_args!(
        "GPU display given up after the GPU's reset: display={had} nodes={nodes}\n"
    ));
}

/// The scanout of the display [`take`] took, in its own mode, for the
/// board's DCP.
pub(in crate::engine) fn scanout() -> Option<Box<dyn Scanout>> {
    let gpu = super::installed()?;
    // SAFETY: the one boot CPU, after `take`.
    let (name, display) = unsafe { (*TAKEN.0.get()).0.take() }?;
    let (width, height) = display.size();
    let mut scanout = KmsScanout::new(
        ScanoutMode {
            width,
            height,
            format: ScanoutFormat::Bgra8888,
        },
        display.refresh_millihertz(),
        display.size_mm(),
        display.edid().and_then(MonitorId::from_edid),
        gpu.tsc_hz,
    );
    scanout.display = Some((name, display));
    Some(Box::new(scanout))
}

/// Whether a GPU is bound, so it draws macOS's frames, while [`scanout`]
/// found no display taken: only the firmware's screen, on an adapter no
/// bound GPU's start ended, can show them, each frame copied.
pub(in crate::engine) fn drawn_without_display() -> bool {
    super::installed().is_some_and(|gpu| !gpu.start.bound.is_empty())
}

/// With no display taken and the firmware's `screen` gone, or with no
/// firmware screen at all ([`guest_screen::DEFAULT`]), a scanout in the
/// guest's mode that shows the first display a bound GPU detects later in
/// it. None when no GPU's node is open.
///
/// [`guest_screen::DEFAULT`]: stela_boot_core::guest_screen::DEFAULT
pub(in crate::engine) fn awaited(screen: Option<Framebuffer>) -> Option<Box<dyn Scanout>> {
    let gpu = super::installed()?;
    // SAFETY: the one boot CPU, after `take`.
    let waiting = core::mem::take(unsafe { &mut (*TAKEN.0.get()).1 });
    if waiting.is_empty() {
        return None;
    }
    use stela_boot_core::guest_screen;
    let ((width, height), refresh, size_mm, monitor) = match screen {
        Some(screen) => (
            screen.resolution(),
            screen.refresh_millihertz(),
            screen.size_mm(),
            screen.monitor(),
        ),
        None => (
            guest_screen::DEFAULT,
            guest_screen::DEFAULT_REFRESH_MILLIHERTZ,
            None,
            None,
        ),
    };
    let mut scanout = KmsScanout::new(
        ScanoutMode {
            width: width as u32,
            height: height as u32,
            format: ScanoutFormat::Bgra8888,
        },
        refresh,
        size_mm,
        monitor,
        gpu.tsc_hz,
    );
    scanout.waiting = waiting;
    output::arguments(format_args!(
        "DISPLAY no GPU display yet: looking for one in {width}x{height} once a second\n"
    ));
    // No GPU output shows a display, so the retired GOP frame is still the
    // only panel. Keep Stela's text there for the guest's console.
    crate::console::reclaim_after_retirement();
    Some(Box::new(scanout))
}
