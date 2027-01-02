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
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use core::{cell::UnsafeCell, ffi::c_int, ffi::c_void, ptr::NonNull};
use stela_boot_core::display_choice;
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
    pending: Option<DisplayRead>,
    /// The two-plane IOSurfaces the last frame's layers named, whose working
    /// images later probes read.
    surfaces: Vec<u32>,
    /// The surface whose working image the next probe reads, and each
    /// surface's texture cursor over it: surfaces and (per surface) textures
    /// are tried in turn, independently, so every working texture of every
    /// known surface is probed in rotation.
    next_surface: usize,
    next_textures: Vec<(u32, usize)>,
    /// Surfaces offered recently, including those no longer in the latest
    /// frame: WindowServer triple-buffers its layers and rotates their
    /// surfaces every frame, so a read started under one offer completes
    /// after the offer has moved to the next buffer. Keeping a bounded
    /// history lets that completed frame still stage instead of being
    /// dropped every time.
    recent_surfaces: Vec<u32>,
    /// The bottom layer's surfaces of recent compositions, bounded like
    /// [`Self::recent_surfaces`]: a read of one still holds the frame's base,
    /// where an overlay's does not.
    recent_bottoms: Vec<u32>,
    /// The last composition was one untransformed full-frame layer: only
    /// then may a read-back's rows replace the composed frame as-is.
    simple_offer: bool,
    /// That layer was premultiplied: only then may a color-only packed read
    /// stand for it, since a straight-alpha layer's zero alpha must show
    /// black and the codes carry none.
    simple_premultiplied: bool,
    /// Identity of the current offer (surfaces, simplicity and alpha mode),
    /// counted when
    /// it changes: a read captures the counter at its start and stages
    /// only while it is still current, so continuous swaps of the same
    /// surface keep GPU presentation eligible while a changed offer
    /// invalidates the read.
    offer_counter: u64,
    offer_key: (Vec<u32>, bool, bool),
    /// Stalled reads released while still outstanding on `stalled_generation`:
    /// their staging buffers stay allocated until the device frees them,
    /// so reissues are capped per generation ([`Self::start_probe`]).
    stalled: (u64, u32),
    /// TSC ticks before the first probe; zero starts at once. Set to hold
    /// probes back while a long shader compile runs.
    start_after: u64,
    /// Probes waited on the pending read without it completing. A read
    /// whose copy never signals (boots 241-253: completes stop after the
    /// first few, and every later present shows the zero planes) is given
    /// up after this many probes and reissued, instead of blocking every
    /// later working-image read for the rest of the boot.
    pending_age: u32,
    /// A newly eligible offer arrived while the pending slot was occupied:
    /// start its read as soon as the slot frees, rather than wait for the
    /// probe timer. Cleared when a later offer supersedes it.
    start_wanted: bool,
}

/// The GPU service that made a display read, kept apart from [`GpuScanout`]
/// so a processor decoding the read outside the devices' lock can hold the
/// generation guard without the readback state's lock.
#[derive(Clone, Copy)]
pub(in crate::engine) struct GenerationService(&'static Arc<super::gate::Shared>);

impl GenerationService {
    /// Runs `body` under the generation reader guard of the device that made
    /// the read: its staging memory cannot be freed by a replacement while
    /// the guard is held. `None` once that generation ended.
    pub(in crate::engine) fn with_generation<T>(
        &self,
        generation: u64,
        body: impl FnOnce() -> T,
    ) -> Option<T> {
        self.0.with_generation(generation, body)
    }

    /// Frees `read_back`'s staging memory once nothing reads it.
    pub(in crate::engine) fn release(
        &self,
        generation: u64,
        read_back: stela_drivers::gpu::metal::device::resources::ReadBack,
    ) {
        self.0.release_display_read_back(generation, read_back);
    }
}

/// A display read whose command buffer's completion makes its rows readable:
/// the read-back, the color plane's bytes per row, the surface's height, and
/// whether the rows are decoded into the screen or only logged.
pub(in crate::engine) struct DisplayRead {
    pub(in crate::engine) read_back: stela_drivers::gpu::metal::device::resources::ReadBack,
    pub(in crate::engine) bytes_per_row: u32,
    pub(in crate::engine) height: u32,
    /// The writer's logical width, which a packed (codes) row's pitch can
    /// pad past; zero for a working image, whose texel pitch covers it.
    pub(in crate::engine) width: u32,
    /// The bytes of one texel of the working image.
    pub(in crate::engine) texel: u32,
    /// The writer stores sRGB-encoded display levels: the working image's
    /// linear values need the sRGB encode before display.
    pub(in crate::engine) srgb: bool,
    /// The surface and the texture over it that this read's image belongs to.
    pub(in crate::engine) surface: u32,
    pub(in crate::engine) texture: u32,
    /// The read is of the device copy's XR10 codes, not of a working image's
    /// texels.
    pub(in crate::engine) codes: bool,
    pub(in crate::engine) present: bool,
    /// The service generation of the device that made this read, captured
    /// in the turn that started it: completion and release name it, so a
    /// replacement device's reads are checked against their own device.
    pub(in crate::engine) generation: u64,
    /// The offer counter at the read's start: staging is allowed only
    /// while it is still the current offer (same surface, same content
    /// epoch), never for a newer swap reusing the surface id.
    pub(in crate::engine) offer: u64,
}

impl GpuScanout {
    /// The read still waiting for the CPU's decode: its command buffer's
    /// serial, the row's bytes, the surface's height and the writer's logical
    /// width.
    pub(in crate::engine) fn pending(&self) -> Option<(u64, u32, u32, u32)> {
        self.pending.as_ref().map(|read| {
            (
                read.read_back.serial(),
                read.bytes_per_row,
                read.height,
                read.width,
            )
        })
    }

    /// Whether the pending read completed: `None` once the device that made
    /// it was lost or replaced, and the error of a submission the driver
    /// refused, whose staging holds nothing the GPU wrote.
    pub(in crate::engine) fn completed(&self) -> Option<core::result::Result<bool, Error>> {
        self.pending.as_ref().and_then(|read| {
            self.service
                .display_read_back_complete(read.generation, &read.read_back)
        })
    }

    /// Takes the completed read for the CPU to decode. The slot is free
    /// again: a start the pending read held back begins now.
    pub(in crate::engine) fn take(&mut self) -> Option<DisplayRead> {
        let read = self.pending.take();
        if read.is_some() {
            self.consume_start();
        }
        read
    }

    /// The service that made this scanout's reads, for decoding outside the
    /// readback state's lock.
    pub(in crate::engine) fn generation_service(&self) -> GenerationService {
        GenerationService(self.service)
    }

    /// Starts the eligible offer that waited for the pending slot, once.
    pub(in crate::engine) fn consume_start(&mut self) {
        if !self.start_wanted || self.pending.is_some() {
            return;
        }
        // One request is consumed by one attempt: a start it cannot make
        // (no surface, or a device that just went) leaves the probe timer
        // to the next read, so a stale request cannot bypass that pacing.
        self.start_wanted = false;
        let _ = self.start_probe(true);
    }

    /// Drops a start the pending read held back: its offer is gone or the
    /// device that made the read was lost.
    pub(in crate::engine) fn cancel_start(&mut self) {
        self.start_wanted = false;
    }

    /// Whether the pending read, if any, presents its rows when it completes.
    pub(in crate::engine) fn pending_present(&self) -> Option<bool> {
        self.pending.as_ref().map(|read| read.present)
    }

    /// Returns one stalled-read slot for `generation`: a completed read
    /// proves the device is retiring staging again, while reads released
    /// after expiry stay charged until completions like this one.
    pub(in crate::engine) fn note_completed(&mut self, generation: u64) {
        if self.stalled.0 == generation {
            self.stalled.1 = self.stalled.1.saturating_sub(1);
        }
    }

    /// Frees `read`'s staging memory once nothing reads it.
    pub(in crate::engine) fn release(&self, read: DisplayRead) {
        self.service
            .release_display_read_back(read.generation, read.read_back);
    }

    /// Whether a probe can start now: none is pending and a two-plane
    /// surface is known.
    pub(in crate::engine) fn can_probe(&self) -> bool {
        self.pending.is_none() && !self.surfaces.is_empty()
    }

    /// Whether `surface` is among those the last composition offered, or a
    /// recent one from the same triple-buffered rotation: a read of a
    /// surface no longer offered must not be staged.
    pub(in crate::engine) fn offers(&self, surface: u32) -> bool {
        self.surfaces.contains(&surface) || self.recent_surfaces.contains(&surface)
    }

    /// Notes the surfaces of a composition in the bounded recent history.
    fn remember_surfaces(&mut self) {
        for index in 0..self.surfaces.len() {
            let surface = self.surfaces[index];
            if !self.recent_surfaces.contains(&surface) {
                self.recent_surfaces.push(surface);
                if self.recent_surfaces.len() > 16 {
                    self.recent_surfaces.remove(0);
                }
            }
        }
        // The bottom layer's, which a presenting read may come from even
        // after the offer rotated to the next buffer.
        if let Some(&bottom) = self.surfaces.first()
            && !self.recent_bottoms.contains(&bottom)
        {
            self.recent_bottoms.push(bottom);
            if self.recent_bottoms.len() > 16 {
                self.recent_bottoms.remove(0);
            }
        }
    }

    /// Whether the last composition was a single untransformed layer, so
    /// a read-back's rows may replace the composed frame as-is.
    pub(in crate::engine) fn simple_offer(&self) -> bool {
        self.simple_offer
    }

    /// Whether `surface` was the bottom layer of a recent composition: a
    /// presenting read of it still holds the frame's base, where an
    /// overlay's does not.
    pub(in crate::engine) fn bottom_offered(&self, surface: u32) -> bool {
        self.recent_bottoms.contains(&surface)
    }

    /// Whether the simple offer's layer was premultiplied: a color-only
    /// packed read may stand for such a layer alone.
    pub(in crate::engine) fn simple_premultiplied(&self) -> bool {
        self.simple_premultiplied
    }

    /// A CPU frame is staging rows now: a pending read of an earlier offer
    /// must not stage over it. The offer identity advances as a
    /// surface-less frame would, so the read completes and is released
    /// unstaged; the staged CPU rows stay.
    pub(in crate::engine) fn supersede_offer(&mut self) {
        self.surfaces.clear();
        self.recent_surfaces.clear();
        self.simple_offer = false;
        self.simple_premultiplied = false;
        self.start_wanted = false;
        let key = (
            self.surfaces.clone(),
            self.simple_offer,
            self.simple_premultiplied,
        );
        if self.offer_key != key {
            self.offer_key = key;
            self.offer_counter = self.offer_counter.wrapping_add(1);
        }
    }

    /// Temporary diagnostic: current offer state for logging.
    pub(in crate::engine) fn diag_offer(&self) -> (u64, bool, bool, usize) {
        (
            self.offer_counter,
            self.simple_offer,
            self.simple_premultiplied,
            self.surfaces.len(),
        )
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
            // fresh read below instead of probing planes forever. The
            // released copy's staging buffer stays allocated while the
            // copy is outstanding, so reissues are capped: past the cap,
            // keep waiting on the current read instead of allocating more.
            self.pending_age = 0;
            // The cap is per device generation: a replacement device holds
            // none of the old generation's staging buffers.
            let generation = self.pending.as_ref().map_or(0, |read| read.generation);
            if self.stalled.0 != generation {
                self.stalled = (generation, 0);
            }
            if self.stalled.1 >= 4 {
                return Ok(());
            }
            self.stalled.1 += 1;
            if let Some(read) = self.pending.take() {
                let service = self.service.clone();
                let epoch = read.generation;
                service.release_display_read_back(epoch, read.read_back);
            }
        }
        if host::rdtsc() < self.start_after {
            return Ok(());
        }
        // A presenting read copies the whole working image, and only a
        // simple offer can replace the frame: skip it for a cropped or
        // multi-layer composition rather than copying rows `flush` discards.
        // A diagnostic read (present=false) still inspects any offer.
        if present && !self.simple_offer {
            static SKIP: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
            let skip = SKIP.fetch_add(1, core::sync::atomic::Ordering::Relaxed) + 1;
            if skip <= 20 {
                output::arguments(format_args!(
                    "GPU READ SKIP n={skip} present=true simple_offer=false surfaces={:?}\n",
                    self.surfaces
                ));
            }
            return Ok(());
        }
        if self.surfaces.is_empty() {
            return Err("no two-plane surface is known");
        }
        self.next_textures
            .retain(|(surface, _)| self.surfaces.contains(surface));
        let mut last = None;
        // A presenting read of a simple offer comes only from the bottom
        // layer's surface: an overlay's full-size working image would
        // replace the composed frame. Diagnostic reads rotate over all of
        // them.
        let only = present && self.simple_offer;
        let count = match only {
            true => 1,
            false => self.surfaces.len(),
        };
        // Try every surface and every texture over it in turn: WindowServer
        // may render into one while the last encode names another.
        for _ in 0..count {
            let at = match only {
                true => 0,
                false => {
                    let at = self.next_surface % self.surfaces.len();
                    self.next_surface = self.next_surface.wrapping_add(1);
                    at
                }
            };
            let surface = self.surfaces[at];
            // A presenting probe takes the surface's current writer through
            // the default (writer-checked) path; the by-ID rotation is for
            // diagnostic probes that only report, never present an older
            // texture's frame over the current writer's.
            let candidates: Vec<u32> = if present {
                Vec::new()
            } else {
                match self.service.display_image_info(surface) {
                    Ok(Some(info)) => info
                        .surface_textures
                        .iter()
                        .filter(|texture| texture.working != 0)
                        .map(|texture| texture.id)
                        .collect(),
                    _ => Vec::new(),
                }
            };
            let chosen = if candidates.is_empty() {
                None
            } else {
                // This surface's own cursor: a global one would advance in
                // lockstep with the surface rotation and only ever pair a
                // surface with the same texture index.
                let entry = self
                    .next_textures
                    .iter_mut()
                    .find(|(known, _)| *known == surface);
                let cursor = entry.as_ref().map_or(0, |(_, cursor)| *cursor);
                match entry {
                    Some(entry) => entry.1 = cursor.wrapping_add(1),
                    None => self.next_textures.push((surface, cursor.wrapping_add(1))),
                }
                Some(candidates[cursor % candidates.len()])
            };
            let started = match chosen {
                Some(texture) => self.service.begin_display_read_back_of(0, surface, texture),
                None => self.service.begin_display_read_back(0, surface),
            };
            match started {
                Ok((generation, (read_back, bytes_per_row, height, texel, texture, srgb))) => {
                    if self.pending.is_some() {
                        static STALL: core::sync::atomic::AtomicU64 =
                            core::sync::atomic::AtomicU64::new(0);
                        let n = STALL.fetch_add(1, core::sync::atomic::Ordering::Relaxed) + 1;
                        if n <= 20 {
                            output::arguments(format_args!(
                                "GPU READ STALL n={n} age={} release={} generation={} surface={} texture={}\n",
                                self.pending_age,
                                self.stalled.1,
                                self.stalled.0,
                                self.pending.as_ref().map_or(0, |read| read.surface),
                                self.pending.as_ref().map_or(0, |read| read.texture),
                            ));
                        }
                    }
                    self.pending = Some(DisplayRead {
                        read_back,
                        bytes_per_row,
                        height,
                        // A working image's texel pitch covers its width;
                        // the packed-row width check does not use this.
                        width: 0,
                        texel,
                        srgb,
                        surface,
                        texture,
                        codes: false,
                        present,
                        generation,
                        offer: self.offer_counter,
                    });
                    {
                        static STARTED: core::sync::atomic::AtomicU64 =
                            core::sync::atomic::AtomicU64::new(0);
                        let n = STARTED.fetch_add(1, core::sync::atomic::Ordering::Relaxed) + 1;
                        if n <= 80 || n % 20 == 0 {
                            output::arguments(format_args!(
                                "GPU READ START n={n} surface={surface} texture={texture} present={present} \
                                 offer={} bpr={bytes_per_row} height={height} texel={texel}\n",
                                self.offer_counter
                            ));
                        }
                    }
                    // This turn drained the spent read-backs it freed:
                    // their staging capacity is returned.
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
                    // A presenting packed read carries no alpha, so it can
                    // stand only for a premultiplied single layer: do not
                    // copy it for a straight-alpha offer the decoder discards.
                    if !(present && !self.simple_premultiplied)
                        && let Ok((generation, (read_back, bytes_per_row, height, width))) =
                            self.service.begin_display_planes_read_back(0, surface)
                    {
                        self.pending = Some(DisplayRead {
                            read_back,
                            bytes_per_row,
                            height,
                            width,
                            texel: 4,
                            srgb: false,
                            surface,
                            texture: 0,
                            codes: true,
                            present,
                            generation,
                            offer: self.offer_counter,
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
    screen: [u32; 2],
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
    let Some(&surface) = surfaces.first() else {
        // The frame offers no two-plane surface any longer (a BGRA frame,
        // or none at all): a pending read of an older one must not present
        // over the CPU's newer composition, and the probe timer must not
        // reissue reads of it. The read itself stays for its completion and
        // cleanup.
        if let Some(gpu) = state.as_mut() {
            gpu.surfaces.clear();
            gpu.recent_surfaces.clear();
            gpu.recent_bottoms.clear();
            gpu.simple_offer = false;
            gpu.simple_premultiplied = false;
            let key = (
                gpu.surfaces.clone(),
                gpu.simple_offer,
                gpu.simple_premultiplied,
            );
            if gpu.offer_key != key {
                gpu.offer_key = key;
                gpu.offer_counter = gpu.offer_counter.wrapping_add(1);
            }
        }
        return Err("the display frame has no two-plane surface");
    };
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
            pending: None,
            surfaces: surfaces.clone(),
            next_surface: 0,
            next_textures: Vec::new(),
            recent_surfaces: Vec::new(),
            recent_bottoms: Vec::new(),
            simple_offer: false,
            simple_premultiplied: false,
            offer_counter: 0,
            offer_key: (Vec::new(), false, false),
            stalled: (0, 0),
            start_after: 0,
            pending_age: 0,
            start_wanted: false,
        });
    }
    let gpu = state.as_mut().ok_or("the read buffer is not shared")?;
    gpu.surfaces = surfaces;
    gpu.remember_surfaces();
    // A read-back's rows replace the composed frame as-is when the bottom
    // layer is one untransformed two-plane layer covering the scanout: a crop
    // or a smaller source rectangle would write the working image outside
    // it. Overlays above it, such as the cursor, are composed over the kept
    // read-back rows by the CPU fallback.
    let [screen_width, screen_height] = screen;
    let was_simple = gpu.simple_offer;
    let main = layers.first();
    let main_full = main.is_some_and(|layer| {
        matches!(layer.format, ComposeFormat::Xr10A8)
            && layer.surface != 0
            && layer.source == layer.destination
            && layer.source[0] == 0
            && layer.source[1] == 0
            && layer.source[2] >= screen_width
            && layer.source[3] >= screen_height
    });
    gpu.simple_offer = main_full;
    gpu.simple_premultiplied = main_full && main.is_some_and(|layer| layer.premultiplied);
    let key = (
        gpu.surfaces.clone(),
        gpu.simple_offer,
        gpu.simple_premultiplied,
    );
    if gpu.offer_key != key {
        gpu.offer_key = key;
        gpu.offer_counter = gpu.offer_counter.wrapping_add(1);
        static OFFERS: AtomicU64 = AtomicU64::new(0);
        let n = OFFERS.fetch_add(1, Ordering::Relaxed) + 1;
        if n <= 80 || n % 20 == 0 {
            output::arguments(format_args!(
                "GPU OFFER n={n} surfaces={:?} simple={} premult={} counter={} was_simple={} start={} pending={}\n",
                gpu.surfaces,
                gpu.simple_offer,
                gpu.simple_premultiplied,
                gpu.offer_counter,
                was_simple,
                start,
                gpu.pending.is_some(),
            ));
        }
    }
    // Only the transition into an offer a presenting read can use starts
    // at once; later offers of the same eligibility leave the interval to
    // the probe timer, so a fast swap stream does not submit one
    // full-image copy per offer. A transition while the pending slot is
    // occupied keeps one start request for when it frees.
    let eligible = present && gpu.simple_offer;
    if !eligible {
        gpu.start_wanted = false;
    } else if !was_simple {
        if start {
            // One attempt now; a start it cannot make (paced or refused) is
            // the probe timer's to retry, so no stale request outlives it.
            gpu.start_wanted = false;
            gpu.start_probe(present)?;
        } else {
            gpu.start_wanted = true;
        }
    }
    Ok(())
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
    /// A retime was requested off the boot CPU, so its mode set applies
    /// only at a later flush there: the backlight restore queues then,
    /// not at the request ([`Scanout::set_refresh`]).
    retime_pending: bool,
    tsc_hz: u64,
    /// A refused look was reported.
    reported: bool,
    /// The counter at the display's last vertical blank as the last look
    /// that read it did, when it could ([`Display::last_vblank_ns`]).
    vblank_tsc: Option<u64>,
    /// A frame was presented since the last look, and the last look found
    /// none: the blank is read only for a screen that changes, as Linux
    /// turns the vblank interrupt on for the read, which takes the display
    /// engine out of its idle states and a panel out of self refresh.
    drawn: bool,
    still: bool,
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
        self.note_frame();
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
        self.note_frame();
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
            self.note_frame();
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
            } else {
                cancel_relight();
            }
            return Ok(());
        };
        display.set_refresh(millihertz).map_err(|error| {
            refuse!(
                "the GPU's display refused {millihertz} mHz: {error}",
                error = format!("{error:?}")
            )
        })?;
        if lit && on_boot_cpu() {
            // The mode set can leave the panel's outputs and PWM off; the
            // guest asked the display on, so light it again.
            if let Err(error) = display.set_power(true) {
                output::arguments(format_args!(
                    "GPU display refused to turn its outputs on after a mode set: {error:?}\n"
                ));
            }
            request_relight();
        } else if lit {
            // Off the boot CPU the mode set waits for a later flush there:
            // queue the restore only once that flush applies it, or the
            // pump could consume it first and the mode set's PWM loss
            // would never be relit.
            self.retime_pending = true;
        } else {
            cancel_relight();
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
            // A boot-CPU flush consumes the deferred retime/wake whether
            // applying it succeeds or is refused: never leave its
            // notification for an unrelated later flush.
            let deferred_applied = self.retime_pending && on_boot_cpu();
            if deferred_applied {
                self.retime_pending = false;
            }
            let flushed = display.flush();
            // The wrapper recorded the requested rate before the mode set
            // applied. Reconcile with the display's actual rate if it was
            // refused; a page-flip failure after a successful set keeps it.
            if deferred_applied {
                let actual = display.refresh_millihertz();
                if actual != self.refresh_millihertz {
                    self.refresh_millihertz = actual;
                }
            }
            let presented = finish_present(display, flushed);
            // The mode set applied above even if the flip failed: relight
            // for it regardless, then report the flip's failure.
            if deferred_applied && self.panel.lit() {
                request_relight();
            }
            presented?;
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
            // A wake with no display still needs the panel lit: a refresh
            // may have a restore in flight that this wake's power-off
            // canceled, and a new restore keeps the panel on.
            if lit {
                request_relight();
            } else {
                cancel_relight();
            }
            return Ok(());
        };
        // A display turning dark cancels any queued restore even if the
        // driver refuses the power-off.
        if !lit {
            cancel_relight();
        }
        display.set_power(lit).map_err(|error| {
            refuse!(
                "the GPU's display refused to turn its outputs {state}: {error}",
                state = if lit { "on" } else { "off" },
                error = format!("{error:?}")
            )
        })?;
        if lit && on_boot_cpu() {
            request_relight();
        } else if lit {
            // The power-on applies only at a later boot-CPU flush, which
            // may itself mode-set and blank the PWM: queue the restore
            // for that flush (as a deferred retime does), not now.
            self.retime_pending = true;
        }
        Ok(())
    }
}

/// Whether every output showing `display` is a built-in panel.
fn panels_only(display: &Display<Node>) -> bool {
    display.ports().all(|port| port.panel())
}

impl KmsScanout {
    /// The guest presented a frame. The first after a still screen has the
    /// next flush look at once: the blank read before the stillness has
    /// drifted from the monitor's.
    fn note_frame(&mut self) {
        self.presented = true;
        self.drawn = true;
        if core::mem::take(&mut self.still) {
            self.next_look = host::rdtsc();
        }
    }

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
                if !self.panel.lit() {
                    cancel_relight();
                }
                output::arguments(format_args!(
                    "GPU {name}: lid: built-in panel stays off while the guest's display sleeps\n"
                ));
                return;
            }
            LidPower::KeptLit => {
                if !self.panel.lit() {
                    cancel_relight();
                }
                output::arguments(format_args!(
                    "GPU {name}: lid: the display shows on an external monitor too, so it stays \
                     as the guest's display sleep has it\n"
                ));
                return;
            }
        };
        // A display turning dark cancels any queued restore even if the
        // driver refuses the power-off.
        if !lit {
            cancel_relight();
        }
        match display.set_power(lit) {
            Ok(()) => {
                let boot = on_boot_cpu();
                if lit && boot {
                    request_relight();
                }
                output::arguments(format_args!("GPU {name}: lid: {what}\n"));
                if lit && !boot {
                    // The power-on applies only at a later boot-CPU flush,
                    // which may itself mode-set and blank the PWM: queue the
                    // restore for that flush (as a deferred retime does),
                    // not now.
                    self.retime_pending = true;
                }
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
                SELECTED_BRIGHTNESS.store(to, Ordering::Release);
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
            retime_pending: false,
            tsc_hz,
            reported: false,
            vblank_tsc: None,
            drawn: false,
            still: false,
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
                self.still = !core::mem::take(&mut self.drawn);
                if !self.still {
                    // Linux's clock and the counter read together date the
                    // blank on the counter.
                    self.vblank_tsc = display.last_vblank_ns().and_then(|blank| {
                        let (tsc, now) = (host::rdtsc(), client::now_ns());
                        let age = u128::from(now.checked_sub(blank)?);
                        let ticks = age * u128::from(self.tsc_hz) / 1_000_000_000;
                        Some(tsc.saturating_sub(u64::try_from(ticks).ok()?))
                    });
                }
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
                    // Preserve the refresh rate accepted before this display
                    // existed: apply it now, or expose the display's actual
                    // rate instead of pacing the guest at a refused one.
                    if let Err(error) = display.set_refresh(self.refresh_millihertz) {
                        output::arguments(format_args!(
                            "GPU {name}: display refused the accepted {} mHz: {error:?}\n",
                            self.refresh_millihertz
                        ));
                        self.refresh_millihertz = display.refresh_millihertz();
                    }
                    // The guest may have asked its display on before this
                    // scanout took one; apply the live lid request with this
                    // display's ports before reading the panel, so a panel
                    // attaching under a closed lid does not queue a restore.
                    let _ = self
                        .panel
                        .lid(crate::engine::lid::dark(), panels_only(&display));
                    let lit = self.panel.lit();
                    // A display turning dark cancels any queued restore even
                    // if the driver refuses the power-off.
                    if !lit {
                        cancel_relight();
                    }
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

/// Re-apply the Linux `BACKLIGHT_RAW` device's selected level after a display
/// mode or power change. A KMS mode set can leave the panel's PWM off even
/// though the connector still shows the picture; before any brightness key
/// the boot's maximum stands, as before.
pub(crate) fn relight_panel(cancels: u64, request: u64) {
    // Route the power request through the guest/client operation, as the
    // brightness already is: its handler runs in a Linux task, where
    // stela_linux_current() is valid. Calling the host driver directly from
    // the GPU pump hits stela_linux_current()'s ud2.
    match client::backlight_info() {
        Ok((_, max)) => {
            // A display-off that arrived while the query waited must stop
            // this request: the panel is meant to be dark.
            if relight_cancelled(cancels) {
                return;
            }
            if let Err(error) = client::backlight_power(true) {
                output::arguments(format_args!(
                    "GPU panel backlight: power on refused ({error})\n"
                ));
                // The power-on did not run: do not restore a level as though
                // it had. A withdrawn call stays pending; a permanent refusal
                // (no raw backlight) waits for a later request.
                if relight_temporary(error) {
                    relight_retry(cancels, request);
                }
                return;
            }
            // Display-off may land during the power-on itself: undo the
            // power-on rather than leave a panel lit that the guest turned
            // off, and do not restore its level.
            if relight_cancelled(cancels) {
                undo_relight_power_on(cancels);
                return;
            }
            // This wake powered the panel on: a canceled predecessor's
            // power-on no longer needs undoing, even if restoring the level
            // below fails.
            RELIGHT_UNDO.store(false, Ordering::Release);
            // Read the selection as late as possible: a brightness key that
            // succeeded during the power-on must keep its newer level
            // instead of the one this relight started with.
            let selected = SELECTED_BRIGHTNESS.load(Ordering::Acquire);
            let level = if selected == 0 {
                max
            } else {
                selected.min(max)
            };
            // Display-off may also land after the power-on: do not restore
            // a level for a panel the guest turned off, and undo this
            // restore's power-on just as the check above does.
            if relight_cancelled(cancels) {
                undo_relight_power_on(cancels);
                return;
            }
            match client::backlight_set(level) {
                Ok(()) => {
                    if relight_cancelled(cancels) {
                        undo_relight_power_on(cancels);
                        return;
                    }
                    output::arguments(format_args!(
                        "GPU panel backlight: re-applied {level} of {max}\n"
                    ))
                }
                Err(error) => {
                    output::arguments(format_args!(
                        "GPU panel backlight: re-apply of {level} refused ({error})\n"
                    ));
                    if relight_cancelled(cancels) {
                        undo_relight_power_on(cancels);
                        return;
                    }
                    if relight_temporary(error) {
                        relight_retry(cancels, request);
                    }
                }
            }
        }
        Err(error) => {
            output::arguments(format_args!(
                "GPU panel backlight: query refused ({error})\n"
            ));
            // A posted query can be withdrawn or time out; that is not a
            // permanent refusal. Keep the restore pending with its own
            // generation unless a display-off or a newer request replaced it.
            // `-ENODEV` means no raw backlight: a later request may retry, but
            // this one must not keep the pump asking.
            if relight_temporary(error) {
                relight_retry(cancels, request);
            }
        }
    }
}

/// Undoes this restore's power-on after a display-off canceled it, unless a
/// newer wake is already pending: that wake wants the panel lit, and its
/// pump runs after this restore returns, so it must not be left dark. The
/// obligation to undo this power-on is kept, though, until that newer wake
/// actually applies: if it is canceled first, the pump performs the
/// compensation ([`RELIGHT_UNDO`]).
fn undo_relight_power_on(generation: u64) {
    let current = RELIGHT.load(Ordering::Acquire);
    if current & RELIGHT_PENDING != 0 && current & !RELIGHT_PENDING != generation {
        RELIGHT_UNDO.store(true, Ordering::Release);
        // A pump is needed to compensate if that wake never applies; the
        // obligation alone keeps the environment ready, and this wake makes
        // sure one runs rather than waiting for unrelated GPU work.
        if let Some(gpu) = super::installed() {
            use stela_drivers::platform::work::service::Idle;
            let _ = gpu.events.notify();
        }
        return;
    }
    if let Err(error) = client::backlight_power(false) {
        output::arguments(format_args!(
            "GPU panel backlight: power off refused ({error})\n"
        ));
        // A withdrawn or timed-out call did not run: the panel may still be
        // lit, so keep the obligation for the pump to retry.
        if relight_temporary(error) {
            RELIGHT_UNDO.store(true, Ordering::Release);
            if let Some(gpu) = super::installed() {
                use stela_drivers::platform::work::service::Idle;
                let _ = gpu.events.notify();
            }
        }
    } else {
        // The panel is off: any earlier canceled power-on is undone too.
        RELIGHT_UNDO.store(false, Ordering::Release);
        UNDO_RETRY_AT.store(0, Ordering::Release);
    }
}

/// Re-arms the pending bit with `generation` if display-off has not advanced
/// it, so a temporary backlight failure keeps the restore, and sets a short
/// delay for this request so the pump does not repeat the query immediately.
/// A fresh wake supersedes the failed request: its own identity is not
/// delayed by this attempt's failure.
fn relight_retry(generation: u64, request: u64) {
    if RELIGHT_REQUEST.load(Ordering::Acquire) != request {
        return;
    }
    let mut current = RELIGHT.load(Ordering::Acquire);
    loop {
        if current & !RELIGHT_PENDING != generation {
            return;
        }
        let next = current | RELIGHT_PENDING;
        if RELIGHT
            .compare_exchange_weak(current, next, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            // A fresh request that arrived during the CAS owns the retry
            // metadata now: do not overwrite its delay with this attempt's.
            if RELIGHT_REQUEST.load(Ordering::Acquire) != request {
                return;
            }
            let delay = output::counter_hz() / 4;
            RELIGHT_RETRY_AT.store(host::rdtsc().saturating_add(delay), Ordering::Release);
            RELIGHT_RETRY_REQUEST.store(request, Ordering::Release);
            return;
        }
        current = RELIGHT.load(Ordering::Acquire);
    }
}

static RELIGHT: AtomicU64 = AtomicU64::new(0);
const RELIGHT_PENDING: u64 = 1;
const RELIGHT_GENERATION: u64 = 2;

/// A canceled relight's power-on that a newer, still-pending wake superseded:
/// the panel is lit, but that wake may itself be canceled before it applies.
/// The pump then powers the panel off ([`apply_relight`]); a wake that
/// applies retires the obligation without turning the panel off.
static RELIGHT_UNDO: AtomicBool = AtomicBool::new(false);

/// Whether the guest's latest display request wants the panel lit: a wake
/// sets it and a display-off clears it. Compensation for a canceled relight
/// runs only while it is clear, so a wake that failed while the guest still
/// wants the panel on cannot power it off.
static DISPLAY_ON: AtomicBool = AtomicBool::new(false);

/// The identity of the newest relight request: routing a fresh wake must
/// clear an older failure's retry delay, and publish the deadline with the
/// identity it belongs to so an old retry cannot delay the new wake.
static RELIGHT_REQUEST: AtomicU64 = AtomicU64::new(0);

/// The earliest tick a temporary relight retry may run, and the request
/// identity whose failed attempt set it.
static RELIGHT_RETRY_AT: AtomicU64 = AtomicU64::new(0);
static RELIGHT_RETRY_REQUEST: AtomicU64 = AtomicU64::new(0);

/// The earliest tick the compensation for a canceled relight may be tried
/// again, after a temporary power-off failure kept its obligation.
static UNDO_RETRY_AT: AtomicU64 = AtomicU64::new(0);

/// Whether the compensation waits for its retry deadline.
fn undo_delayed() -> bool {
    host::rdtsc() < UNDO_RETRY_AT.load(Ordering::Acquire)
}

/// The tick before which the current request waits, if a temporary failure
/// of that request set a retry delay. A stale deadline of an earlier
/// request is ignored.
fn relight_delay() -> Option<u64> {
    let retry = RELIGHT_RETRY_REQUEST.load(Ordering::Acquire);
    if retry == 0 || retry != RELIGHT_REQUEST.load(Ordering::Acquire) {
        return None;
    }
    let deadline = RELIGHT_RETRY_AT.load(Ordering::Acquire);
    if host::rdtsc() >= deadline {
        return None;
    }
    // A fresh wake during these reads replaces the request identity; its
    // deadline must not be read from an older retry.
    (RELIGHT_RETRY_REQUEST.load(Ordering::Acquire) == retry
        && RELIGHT_REQUEST.load(Ordering::Acquire) == retry)
        .then_some(deadline)
}

const EAGAIN: i64 = -11;
const ETIME: i64 = -62;
const ETIMEDOUT: i64 = -110;

/// Whether a backlight call failed temporarily (withdrawn or timed out)
/// rather than permanently (`-ENODEV`: no raw backlight exists).
fn relight_temporary(error: i64) -> bool {
    matches!(error, EAGAIN | ETIME | ETIMEDOUT)
}

/// Whether display-off has advanced the generation since `generation` was
/// claimed: an in-flight relight then stops before powering the panel.
fn relight_cancelled(generation: u64) -> bool {
    RELIGHT.load(Ordering::Acquire) & !RELIGHT_PENDING != generation
}

/// The level [`follow_brightness`](KmsScanout::follow_brightness) last set,
/// or 0 before any key changes it: a relight restores it, else the maximum.
static SELECTED_BRIGHTNESS: AtomicU32 = AtomicU32::new(0);

/// Request a backlight re-apply from a DCP call. The `BACKLIGHT_RAW`
/// operation waits for the GPU service's turn, which a guest's display call
/// must not: the request is applied on the next GPU pump.
pub(crate) fn request_relight() {
    // A new request runs at once, superseding any retry delay: its own
    // identity makes an older failed attempt's deadline stale.
    RELIGHT_REQUEST.fetch_add(1, Ordering::AcqRel);
    RELIGHT_RETRY_AT.store(0, Ordering::Release);
    DISPLAY_ON.store(true, Ordering::Release);
    RELIGHT.fetch_or(RELIGHT_PENDING, Ordering::AcqRel);
    // Publish through the GPU events path, so the request counts as ready
    // work (`ready_since`) and wakes a core (`call_idle_core` in `notify`)
    // instead of waiting for unrelated GPU work to pump. The request
    // itself stays asynchronous for this caller.
    if let Some(gpu) = super::installed() {
        use stela_drivers::platform::work::service::Idle;
        let _ = gpu.events.notify();
    }
}

/// Cancel a queued relight: the display is off, and the request must not
/// power the panel back on. Clearing the pending bit and advancing the
/// generation happen in one transition, so a wake published afterwards
/// keeps its own generation and remains runnable.
pub(crate) fn cancel_relight() {
    DISPLAY_ON.store(false, Ordering::Release);
    let mut current = RELIGHT.load(Ordering::Acquire);
    loop {
        let next = (current & !RELIGHT_PENDING).wrapping_add(RELIGHT_GENERATION);
        match RELIGHT.compare_exchange_weak(current, next, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => break,
            Err(observed) => current = observed,
        }
    }
    // A power-on a canceled predecessor left lit for this wake must still be
    // undone now that this wake will not apply: wake a pump for it.
    if RELIGHT_UNDO.load(Ordering::Acquire)
        && let Some(gpu) = super::installed()
    {
        use stela_drivers::platform::work::service::Idle;
        let _ = gpu.events.notify();
    }
}

/// Apply a requested backlight re-apply on the GPU pump.
pub(crate) fn apply_relight() {
    // A temporary failure waits for its bounded delay before another query.
    // Only a pending restore waits on that delay: a canceled restore's stale
    // deadline must not suppress the compensation below, which waits on its
    // own retry (`UNDO_RETRY_AT`).
    if RELIGHT.load(Ordering::Acquire) & RELIGHT_PENDING != 0 && relight_delay().is_some() {
        return;
    }
    // Claim the pending bit together with its generation. A wake published
    // concurrently is either claimed with its own generation or left
    // pending for the next pump; it is never consumed with an old one.
    let mut current = RELIGHT.load(Ordering::Acquire);
    loop {
        if current & RELIGHT_PENDING == 0 {
            // A canceled predecessor's power-on awaited a wake that was
            // itself canceled: compensate now, before no pump runs again.
            // Only an off request asks for that: a wake that failed while
            // the guest still wants the panel lit leaves it on and keeps the
            // obligation for the next display-off.
            if !DISPLAY_ON.load(Ordering::Acquire)
                && RELIGHT_UNDO.load(Ordering::Acquire)
                && !undo_delayed()
            {
                match client::backlight_power(false) {
                    Ok(()) => {
                        RELIGHT_UNDO.store(false, Ordering::Release);
                        UNDO_RETRY_AT.store(0, Ordering::Release);
                    }
                    Err(error) => {
                        output::arguments(format_args!(
                            "GPU panel backlight: compensation power off refused ({error})\n"
                        ));
                        // The obligation stays until the call succeeds;
                        // a temporary failure waits before it is retried,
                        // a permanent one drops it.
                        if relight_temporary(error) {
                            let delay = output::counter_hz() / 4;
                            let at = host::rdtsc().saturating_add(delay);
                            UNDO_RETRY_AT.store(at, Ordering::Release);
                        } else {
                            RELIGHT_UNDO.store(false, Ordering::Release);
                        }
                    }
                }
            }
            return;
        }
        let generation = current & !RELIGHT_PENDING;
        match RELIGHT.compare_exchange_weak(
            current,
            generation,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => {
                let request = RELIGHT_REQUEST.load(Ordering::Acquire);
                relight_panel(generation, request);
                return;
            }
            Err(observed) => current = observed,
        }
    }
}

/// Whether a backlight re-apply waits for the pump ([`request_relight`]).
/// The request alone keeps the environment ready, so one posted while a
/// pump was inside its event consumption is still applied. A pending
/// compensation for a canceled relight ([`RELIGHT_UNDO`]) keeps it ready too.
pub(crate) fn relight_pending() -> bool {
    let pending = RELIGHT.load(Ordering::Acquire) & RELIGHT_PENDING != 0;
    // An obligation is work only while the display is off, and not while
    // its retry waits; with the panel wanted on it is retired by the next
    // successful wake.
    let undo = RELIGHT_UNDO.load(Ordering::Acquire)
        && !DISPLAY_ON.load(Ordering::Acquire)
        && !undo_delayed();
    // A pending restore's retry delay gates it; a canceled restore's stale
    // delay must not hide the compensation obligation.
    let waiting = pending && relight_delay().is_some();
    (pending || undo) && !waiting
}

/// The retry deadline to wake the pump for, while a relight stays pending
/// on a temporary failure's bounded delay, or a compensation waits on one.
pub(crate) fn relight_wake_at() -> Option<u64> {
    let pending = RELIGHT.load(Ordering::Acquire) & RELIGHT_PENDING != 0;
    let undo = RELIGHT_UNDO.load(Ordering::Acquire) && !DISPLAY_ON.load(Ordering::Acquire);
    let relight = pending.then(relight_delay).flatten();
    // A compensation waiting on its retry needs the wake too: its deadline
    // is the earliest when both kinds of work wait.
    let undo = undo
        .then(|| UNDO_RETRY_AT.load(Ordering::Acquire))
        .filter(|&at| at != 0);
    match (relight, undo) {
        (Some(relight), Some(undo)) => Some(relight.min(undo)),
        (relight, undo) => relight.or(undo),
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
    for (port, (width, height), refresh) in display.slowed() {
        output::arguments(format_args!(
            "GPU {name}: {port} listed no mode though its EDID was read, as the driver took none \
             of its timings: it runs its EDID's {width}x{height} slowed to {refresh} mHz, a pixel \
             clock the panel does not list\n"
        ));
    }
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

/// Whether the display was sized for an integrated GPU that draws it
/// ([`take_from`]), so [`resize_for`] has nothing to change.
static SIZED_INTEGRATED: AtomicBool = AtomicBool::new(false);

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

/// What became of `--display-size`'s `asked` size: the picture runs `shown`,
/// scaled into the panel's native mode where `scaled` says so.
fn asked_size(asked: (u32, u32), shown: (u32, u32), scaled: Option<kms::Scaled>) -> String {
    let (width, height) = asked;
    match (shown == asked, scaled) {
        (true, Some(scaled)) => format!(
            "--display-size {width}x{height}: no output lists that size, so the panel runs its \
             native {}x{} mode and its scaler fills it with the {width}x{height} picture macOS \
             draws, its full-screen buffers {}% of the native size's",
            scaled.native.0,
            scaled.native.1,
            (u64::from(width) * u64::from(height) * 100)
                / (u64::from(scaled.native.0) * u64::from(scaled.native.1)).max(1)
        ),
        (true, None) => format!("--display-size {width}x{height}: an output runs a mode of it"),
        (false, _) => format!(
            "--display-size {width}x{height}: no output lists it or can scale to it (only a size \
             smaller than the panel, on an output with a scaler), so it runs {}x{}",
            shown.0, shown.1
        ),
    }
}

/// The panel area past which an integrated GPU's picture is named as large
/// ([`large_panel`]): 2560x1600's.
const LARGE_PANEL_PIXELS: u64 = 2560 * 1600;
/// The integrated GPU's share of RAM under which a large panel is named: a
/// 16 GB Meteor Lake laptop's 3120x2080 panel ran its 3616 MiB bound full
/// of WindowServer's buffers in 15 minutes.
const LARGE_PANEL_SHARE: u64 = 4 << 30;

/// The line for a picture of `shown` pixels kept at the panel's size where
/// an integrated GPU draws with `share` bytes of RAM, if the panel is large:
/// the size stays (macOS is told only the panel's own mode), and the line
/// names `--display-size` at half each way, which draws a quarter of the
/// pixels, scaled to the panel.
fn large_panel(name: &str, shown: (u32, u32), share: u64) -> Option<String> {
    let (width, height) = shown;
    let pixels = u64::from(width) * u64::from(height);
    if share == 0 || share >= LARGE_PANEL_SHARE || pixels <= LARGE_PANEL_PIXELS {
        return None;
    }
    // A full-screen RGBA16F target, as macOS's Liquid Glass blurs.
    let buffer = pixels * 8 >> 20;
    Some(format!(
        "GPU {name}: the {width}x{height} panel keeps its native size, as macOS is told no \
         other; its integrated GPU works in {}M of RAM, and each full-screen RGBA16F buffer \
         takes {buffer}M: `--display-size {}x{}` in stela.cfg has macOS draw a quarter of the \
         pixels, scaled to the panel",
        share >> 20,
        width / 2,
        height / 2
    ))
}

/// Moves the display to the first bound GPU with an output, the GPUs that
/// draw first and then those that only show (`claim_all`'s order), in the
/// monitor's own mode that macOS can be told of, else in the mode of
/// `wanted` pixels, the firmware's, if it has it: the guest's mode is not
/// set yet and follows the display taken. The GPU that showed the firmware's
/// picture, or the one GPU bound when that is unknown, has a display known
/// or likely to exist, so it is awaited within [`RETURN_SECONDS`], once.
/// What stops one GPU is reported with what its connectors detected, and
/// its node is kept for the scanout's looks.
pub(in crate::engine) fn take(wanted: (usize, usize), firmware: Shown<'_>, size: super::Sizing) {
    take_from(0, wanted, firmware, size);
}

/// [`take`] over the bound GPUs from index `first` on, the GPUs a fallback
/// started, where no display was taken before.
///
/// The size is `--display-size`'s where it names one; else, on a PC with
/// little RAM whose GPU that draws is integrated, a smaller one the display
/// shows (`display_choice::choose`).
pub(in crate::engine) fn take_from(
    first: usize,
    wanted: (usize, usize),
    firmware: Shown<'_>,
    sizing: super::Sizing,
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
        // A disabled display side (the Haswell panel workaround) can never
        // detect a connector: do not wait for one to return.
        let excluded = late_display_disabled(name);
        let patience = match awaited {
            true if !excluded => RETURN_SECONDS.saturating_mul(gpu.tsc_hz),
            _ => 0,
        };
        // The GPU that is to draw this display's frames, in the order
        // `gate::open_from` tries them: the ones before `first` opened no
        // Metal device. Where it is integrated, macOS's buffers take the
        // PC's RAM.
        let chosen = super::gate::metal_choice(bound, Some(index));
        let drawing = chosen
            .serve
            .iter()
            .chain(&chosen.display_only)
            .copied()
            .find(|&drawing| drawing >= first);
        let integrated =
            drawing.is_some_and(|drawing| super::gate::integrated(drawing, &bound[drawing]));
        let pause = || {
            let step = host::rdtsc();
            while host::rdtsc().wrapping_sub(step) < gpu.tsc_hz / 1000 * RETURN_STEP_MILLIS {
                core::hint::spin_loop();
            }
        };
        // `absent`: an output the firmware lit still detected no display
        // when the wait for it ended.
        let (result, absent, choice) = loop {
            let patient = host::rdtsc().wrapping_sub(began) < patience;
            // The monitor the firmware showed on gives the picture its
            // size, its rates and its name: while it is not detected again
            // another monitor of this GPU does not give them in its place.
            let absent = patience != 0 && kms::returning(&mut Node(fd)) == Ok(true);
            if absent && patient {
                pause();
                continue;
            }
            let choice = display_choice::choose(sizing.setting, sizing.ram, integrated, || {
                screens_of(kms::screens(&mut Node(fd)))
            });
            match take_as(name, fd, wanted, choice) {
                Err(DisplayError::NoOutput) if patient => pause(),
                result => break (result, absent, choice),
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
                report_taken(name, index, &mut display, choice, sizing.ram, drawing);
                TAKEN_INDEX.store(index, Ordering::Relaxed);
                SIZED_INTEGRATED.store(integrated, Ordering::Relaxed);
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
                if excluded {
                    // This GPU's display side is disabled (the Haswell
                    // panel workaround): no late connector can appear, so
                    // its node is closed rather than awaited, and another
                    // GPU's node stays eligible.
                    output::arguments(format_args!("GPU {name}: display disabled, not awaited\n"));
                    client::close_descriptor(fd);
                    continue;
                }
                waiting.push((name.clone(), fd));
            }
        }
    }
}

/// The displays [`kms::screens`] read, as the choice of a size sees them;
/// none where the driver refused the read, and no size is chosen.
fn screens_of(read: Result<Vec<kms::Screen>, DisplayError>) -> Vec<display_choice::Screen> {
    read.unwrap_or_default()
        .into_iter()
        .map(|screen| display_choice::Screen {
            native: screen.native,
            sizes: screen.sizes,
            scales: screen.scales,
            follows: screen.follows,
        })
        .collect()
}

/// Take the display of the GPU `name`, whose node is `fd`, in `choice`'s
/// size, else as [`kms::Wanted::Native`] of the firmware's `wanted` pixels.
/// A size never costs the picture: where the driver refuses it, the display
/// is taken as if none had been given, and so it is where one chosen on its
/// own gave way to another size.
fn take_as(
    name: &str,
    fd: c_int,
    wanted: (u32, u32),
    choice: display_choice::Choice,
) -> Result<Display<Node>, DisplayError> {
    let take = |wanted: kms::Wanted| {
        Display::take_fitting(Node(fd), wanted, &stela_soc::dcp::modes::advertisable)
    };
    if let Some(size) = choice.size() {
        let asked = matches!(choice, display_choice::Choice::Asked(_));
        match take(kms::Wanted::Size(size)) {
            Ok(display) if asked || display.size() == size => return Ok(display),
            // Its outputs off and its buffers given back; no console draws
            // on them yet.
            Ok(display) => {
                let Node(_) = display.release();
            }
            Err(DisplayError::NoOutput) => return Err(DisplayError::NoOutput),
            Err(error) => output::arguments(format_args!(
                "GPU {name}: the display refused {}x{}: {error:?}; it is taken in its own size\n",
                size.0, size.1
            )),
        }
    }
    take(kms::Wanted::Native(wanted))
}

/// The lines for the `display` the bound GPU `name` at `index` took in
/// `choice`'s size, whose frames the GPU `drawing` draws.
fn report_taken(
    name: &str,
    index: usize,
    display: &mut Display<Node>,
    choice: display_choice::Choice,
    ram: display_choice::Ram,
    drawing: Option<usize>,
) {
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
    if let display_choice::Choice::Asked(asked) = choice {
        output::arguments(format_args!(
            "GPU {name}: {}\n",
            asked_size(asked, (width, height), display.scaled_first())
        ));
    }
    if let Some(line) = display_choice::describe(choice, ram, (width, height)) {
        output::arguments(format_args!("GPU {name}: {line}\n"));
    }
    if let display_choice::Choice::Kept(_) = choice
        && let Some(hint) = large_panel(name, (width, height), crate::native_memory::gpu_share())
    {
        output::arguments(format_args!("{hint}\n"));
    }
    if choice.size().is_none() && !display.preferred_listed() {
        output::arguments(format_args!(
            "GPU {name}: the output lists no preferred mode (its EDID marks none, or Linux left \
             out the monitor's own mode as past the link's clock), so it runs its first listed \
             mode, as Linux does\n"
        ));
    }
    report_ports(name, display);
    // A GPU that serves no Metal device shows what another draws: the
    // display is wired to it (a laptop's panel on its integrated GPU), and
    // each frame is copied into its buffer.
    if let Some(drawing) = drawing.filter(|&drawing| drawing != index)
        && let Some(gpu) = super::installed()
    {
        output::arguments(format_args!(
            "GPU {name}: the connected display is on this GPU, so it shows the frames GPU {} \
             draws, each copied into its buffer and flipped on its own vblank\n",
            gpu.start.bound[drawing].name
        ));
    }
    report_outputs(name, display);
    report_listings(name, display);
}

/// Take the display again in a smaller size where it was sized for a GPU
/// with memory of its own that then opened no Metal device, and the
/// integrated GPU at `drawing` draws in its place, on a PC with little RAM
/// (`display_choice::choose`). The guest's mode is not set yet and follows
/// the display. Nothing changes where no smaller size is chosen; where the
/// smaller take fails, the display is taken in its own size again.
pub(super) fn resize_for(drawing: usize, wanted: (usize, usize), sizing: super::Sizing) {
    let (Some(gpu), Some(index)) = (super::installed(), taken_index()) else {
        return;
    };
    if SIZED_INTEGRATED.load(Ordering::Relaxed)
        || !super::gate::integrated(drawing, &gpu.start.bound[drawing])
    {
        return;
    }
    // SAFETY: the one boot CPU, after `take` and before `scanout`.
    let (taken, waiting) = unsafe { &mut *TAKEN.0.get() };
    let Some((_, display)) = taken.as_mut() else {
        return;
    };
    let choice = display_choice::choose(sizing.setting, sizing.ram, true, || {
        screens_of(display.screens())
    });
    let display_choice::Choice::Lowered { size, .. } = choice else {
        return;
    };
    if display.size() == size {
        return;
    }
    // The release unmaps the buffer the console draws on.
    if !crate::console::forget_screen() {
        output::arguments(format_args!(
            "GPU display: the console was busy, so the display keeps its size though the GPU {} \
             draws in this PC's RAM\n",
            gpu.start.bound[drawing].name
        ));
        return;
    }
    let Some((name, display)) = taken.take() else {
        return;
    };
    output::arguments(format_args!(
        "GPU {name}: the integrated GPU {} draws in place of one with memory of its own, so the \
         display is taken again in a smaller size\n",
        gpu.start.bound[drawing].name
    ));
    let Node(fd) = display.release();
    match take_as(&name, fd, (wanted.0 as u32, wanted.1 as u32), choice) {
        Ok(mut display) => {
            report_taken(
                &name,
                index,
                &mut display,
                choice,
                sizing.ram,
                Some(drawing),
            );
            SIZED_INTEGRATED.store(true, Ordering::Relaxed);
            crate::status::take_screen(Some(screen(&display)));
            *taken = Some((name, display));
        }
        Err(error) => {
            output::arguments(format_args!(
                "GPU {name}: no display when taken again: {error:?}; it is looked for once a \
                 second\n"
            ));
            TAKEN_INDEX.store(usize::MAX, Ordering::Relaxed);
            waiting.push((name, fd));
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

/// The PCI address of a bound GPU whose display side is disabled (the
/// Haswell panel workaround): its node is left out of the awaiting list,
/// while another GPU's node with no display yet stays eligible.
static LATE_DISPLAY_OFF: AtomicU64 = AtomicU64::new(0);

/// FNV-1a of an address string: `bound[].name` and the adapter's address
/// render alike.
fn name_hash(name: &str) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for byte in name.bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash.max(1)
}

/// Record that `address`'s display side is disabled: no late connector will
/// appear on it.
pub(in crate::engine) fn disable_late_display(address: impl core::fmt::Display) {
    LATE_DISPLAY_OFF.store(name_hash(&alloc::format!("{address}")), Ordering::Release);
}

fn late_display_disabled(name: &str) -> bool {
    let off = LATE_DISPLAY_OFF.load(Ordering::Acquire);
    off != 0 && off == name_hash(name)
}

/// With no display taken and the firmware's `screen` gone, or with no
/// firmware screen at all ([`guest_screen::DEFAULT`]), a scanout in the
/// guest's mode that shows the first display a bound GPU detects later in
/// it. None when no GPU's node is open, or when no waiting GPU may still
/// attach one.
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
