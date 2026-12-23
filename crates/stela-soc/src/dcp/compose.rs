//! A present composed outside the devices' lock.
//!
//! Composing a swap reads its surfaces' rows (to find the changed ones, then
//! to compose them) and writes the host scanout: milliseconds a frame, which
//! held every PE's device access while the step ran under the devices' lock.
//! On a board shared between PEs ([`super::Coprocessor::defer_compose`]) the
//! step instead resolves every DART page the latched layers can reach, under
//! the lock and without a fault's effects ([`crate::dart::Dart::resolve`]),
//! and leaves the compose to the PE that released the lock ([`Compose::run`])
//! with the scanout and its kept rows. The next transfer takes them back and
//! finishes the present as one in place would have at the same vblank: the
//! swaps it showed complete, in order, after the frame is on the scanout.
//!
//! The surfaces stay mapped through the compose: the AP takes a swap's
//! surfaces back only after its completion (D594), which follows the
//! compose. A layer with any page that does not resolve, and a read the
//! resolved pages do not cover, are presented in place under the lock
//! instead, where a DART fault has its effects as before. Calls that drop
//! queued swaps (an abort, a link shutdown, a sleep) first wait for a
//! compose in flight to end, so they act on the swaps as they were after it.
use super::super::scanout::{self, Composed, GpuPresent, Layer, PixelFormat, Scanout};
use crate::Result;
use crate::handoff::Handoff;
use alloc::{boxed::Box, sync::Arc, vec::Vec};
use core::ops::Range;
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use stela_contracts::dma::{DmaError, Memory};

/// Stela: the last present's main layer, its I/O address resolved to a
/// physical one, and the first word read there. The GPU wrote the plane at
/// its own address and the panel stayed black: this says whether the CPU
/// composes from the same memory. Taken by the boot's report.
static RES_IOVA: AtomicU64 = AtomicU64::new(0);
static RES_PHYSICAL: AtomicU64 = AtomicU64::new(u64::MAX);
static RES_REACHED: AtomicU64 = AtomicU64::new(0);
static RES_VALID: AtomicU64 = AtomicU64::new(0);
static RES_SAMPLED: AtomicU64 = AtomicU64::new(0);
static RES_NONZERO: AtomicU64 = AtomicU64::new(0);
static RES_SURFACE: AtomicU64 = AtomicU64::new(0);
static RES_WIDTH: AtomicU64 = AtomicU64::new(0);
static RES_HEIGHT: AtomicU64 = AtomicU64::new(0);
static RES_STRIDE: AtomicU64 = AtomicU64::new(0);
static RES_WORDS: [AtomicU32; 4] = [const { AtomicU32::new(0) }; 4];
/// Odd while a present's record is being written, even once it is whole: a
/// reader that saw it change under it answers nothing rather than a mix of
/// two presents, which the atomics alone allow.
static RES_SEQ: AtomicU64 = AtomicU64::new(0);

/// Notes where the main layer's first word resolved and what it held, the
/// first words after it, the plane's geometry, and how many of a grid of its
/// color words were not zero, and the IOSurface ID the layer named.
#[allow(clippy::too_many_arguments)]
fn note_resolution(
    iova: u64,
    physical: Option<u64>,
    reached: bool,
    words: [u32; 4],
    width: u32,
    height: u32,
    stride: u32,
    sampled: u32,
    nonzero: u32,
    surface: u32,
) {
    RES_SEQ.fetch_add(1, Ordering::AcqRel);
    RES_IOVA.store(iova, Ordering::Relaxed);
    RES_PHYSICAL.store(physical.unwrap_or(u64::MAX), Ordering::Relaxed);
    for (word, at) in words.iter().zip(&RES_WORDS) {
        at.store(*word, Ordering::Relaxed);
    }
    RES_REACHED.store(u64::from(reached), Ordering::Relaxed);
    RES_WIDTH.store(u64::from(width), Ordering::Relaxed);
    RES_HEIGHT.store(u64::from(height), Ordering::Relaxed);
    RES_STRIDE.store(u64::from(stride), Ordering::Relaxed);
    RES_SAMPLED.store(u64::from(sampled), Ordering::Relaxed);
    RES_NONZERO.store(u64::from(nonzero), Ordering::Relaxed);
    RES_SURFACE.store(u64::from(surface), Ordering::Relaxed);
    RES_VALID.store(1, Ordering::Relaxed);
    RES_SEQ.fetch_add(1, Ordering::Release);
}

/// The main layer's resolution since the last call, or the empty string.
/// The layer's first pixel words are guest pixels: `trace` asks for them.
pub fn take_resolution_line(trace: bool) -> alloc::string::String {
    // A whole record: the writer's sequence is even, and unchanged from the
    // start of the read to its end.
    let before = loop {
        let before = RES_SEQ.load(Ordering::Acquire);
        if before & 1 == 0 {
            break before;
        }
        core::hint::spin_loop();
    };
    if RES_VALID.load(Ordering::Acquire) == 0 {
        return alloc::string::String::new();
    }
    let physical = RES_PHYSICAL.load(Ordering::Relaxed);
    let physical = if physical == u64::MAX {
        alloc::string::String::from("none")
    } else {
        alloc::format!("{physical:#x}")
    };
    let words = if trace {
        let words = RES_WORDS
            .each_ref()
            .map(|word| word.load(Ordering::Relaxed));
        alloc::format!(
            " words=[{:#010x},{:#010x},{:#010x},{:#010x}]",
            words[0],
            words[1],
            words[2],
            words[3]
        )
    } else {
        alloc::string::String::new()
    };
    let line = alloc::format!(
        "surface={} iova={:#x} physical={physical} reached={}{words} size={}x{} stride={} nonzero={}/{}",
        RES_SURFACE.load(Ordering::Relaxed),
        RES_IOVA.load(Ordering::Relaxed),
        RES_REACHED.load(Ordering::Relaxed) != 0,
        RES_WIDTH.load(Ordering::Relaxed),
        RES_HEIGHT.load(Ordering::Relaxed),
        RES_STRIDE.load(Ordering::Relaxed),
        RES_NONZERO.load(Ordering::Relaxed),
        RES_SAMPLED.load(Ordering::Relaxed),
    );
    if RES_SEQ.load(Ordering::Acquire) != before {
        // A present was written while this one was read: the record is the
        // newer one, read whole by the next call, not a mix now.
        return alloc::string::String::new();
    }
    RES_VALID.store(0, Ordering::Relaxed);
    line
}

/// The physical address of every page a present's layers can read, from
/// the DART of the display pipe, by I/O address.
pub(crate) struct Pages {
    page: u64,
    /// Each reachable span's first page's I/O address and every page's
    /// physical address, in order.
    spans: Vec<(u64, Vec<u64>)>,
}

impl Pages {
    /// The pages `layers` can read, each resolved by `resolve` (the I/O
    /// address of a page to its physical address); `None` when one does not
    /// resolve or an address overflows, which leaves the present in place.
    pub(crate) fn resolve(
        layers: &[Layer],
        page: u64,
        mut resolve: impl FnMut(u64) -> core::result::Result<u64, DmaError>,
    ) -> Option<Self> {
        if !page.is_power_of_two() {
            return None;
        }
        let mut spans = Vec::new();
        for layer in layers {
            for span in layer_spans(layer)? {
                if span.is_empty() {
                    continue;
                }
                let first = span.start & !(page - 1);
                let mut pages = Vec::new();
                let mut at = first;
                while at < span.end {
                    pages.push(resolve(at).ok()?);
                    at = at.checked_add(page)?;
                }
                spans.push((first, pages));
            }
        }
        Some(Self { page, spans })
    }

    /// The physical address of the page holding `iova`, if resolved.
    fn physical(&self, iova: u64) -> Option<u64> {
        self.spans.iter().find_map(|(first, pages)| {
            let index = iova.checked_sub(*first)? / self.page;
            pages
                .get(usize::try_from(index).ok()?)
                .map(|physical| physical + iova % self.page)
        })
    }

    /// Read `bytes` at `iova` from guest RAM `memory` through the resolved
    /// pages, a page at a time as a port does; false when a page is not
    /// among them or not RAM.
    fn read(&self, memory: &mut dyn Memory, iova: u64, bytes: &mut [u8]) -> Result<bool, Missed> {
        let mut done = 0;
        while done < bytes.len() {
            let Some(address) = iova.checked_add(done as u64) else {
                return Err(Missed);
            };
            let chunk = ((self.page - address % self.page) as usize).min(bytes.len() - done);
            let Some(physical) = self.physical(address) else {
                return Err(Missed);
            };
            if memory
                .read_progress(physical, &mut bytes[done..done + chunk])
                .is_err()
            {
                return Ok(false);
            }
            done += chunk;
        }
        Ok(true)
    }
}

/// A read past the resolved pages: the present is made again in place.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Missed;

/// The I/O address ranges `layer`'s source rows occupy in each of its
/// surface's planes: from its first row's first pixel to its last row's
/// last; `None` on overflow.
pub(crate) fn layer_spans(layer: &Layer) -> Option<Vec<Range<u64>>> {
    let source = layer.source;
    if source.width == 0 || source.height == 0 {
        return Some(Vec::new());
    }
    let span = |base: u64, stride: u32, size: u64| {
        let first = u64::from(source.y)
            .checked_mul(stride.into())?
            .checked_add(u64::from(source.x).checked_mul(size)?)?
            .checked_add(base)?;
        let last_row = u64::from(source.y) + u64::from(source.height) - 1;
        let end = last_row
            .checked_mul(stride.into())?
            .checked_add((u64::from(source.x) + u64::from(source.width)).checked_mul(size)?)?
            .checked_add(base)?;
        Some(first..end)
    };
    let surface = layer.surface;
    let mut spans = alloc::vec![span(surface.iova, surface.stride, 4)?];
    if let PixelFormat::Xr10A8 {
        alpha,
        alpha_stride,
    } = surface.format
    {
        spans.push(span(alpha, alpha_stride, 1)?);
    }
    Some(spans)
}

/// What a compose hands back: the scanout and its kept rows, what the
/// present came to, and whether a read missed the resolved pages.
pub(crate) struct Composition {
    pub sink: Box<dyn Scanout>,
    pub composed: Composed,
    pub result: Result<()>,
    pub missed: bool,
    /// Why the sink left the frame to the CPU, when it did.
    pub declined: Option<&'static str>,
}

/// A present's compose, run outside the devices' lock ([`Self::run`]).
pub struct Compose {
    sink: Box<dyn Scanout>,
    composed: Composed,
    layers: Vec<Layer>,
    damage: Option<Range<usize>>,
    pages: Pages,
    done: Arc<Handoff<Composition>>,
}

impl Compose {
    pub(crate) fn new(
        sink: Box<dyn Scanout>,
        composed: Composed,
        layers: Vec<Layer>,
        damage: Option<Range<usize>>,
        pages: Pages,
    ) -> (Self, Arc<Handoff<Composition>>) {
        let done = Handoff::new();
        (
            Self {
                sink,
                composed,
                layers,
                damage,
                pages,
                done: Arc::clone(&done),
            },
            done,
        )
    }

    /// Compose the present onto the scanout, reading guest RAM `memory`.
    pub fn run(self, memory: &mut dyn Memory) {
        let Self {
            mut sink,
            mut composed,
            layers,
            damage,
            pages,
            done,
        } = self;
        // Stela: the main layer's first word as the CPU sees it, against the
        // address the GPU wrote, before the compose takes the pages.
        if let Some(layer) = layers.first() {
            let iova = layer.surface.iova;
            let physical = pages.physical(iova);
            let mut words = [0u32; 4];
            let mut reached = false;
            for (index, word) in words.iter_mut().enumerate() {
                let mut pixel = [0u8; 4];
                let ok = matches!(
                    pages.read(memory, iova + index as u64 * 4, &mut pixel),
                    Ok(true)
                );
                if index == 0 {
                    reached = ok;
                }
                if ok {
                    *word = u32::from_le_bytes(pixel);
                }
            }
            let mut sampled = 0u32;
            let mut nonzero = 0u32;
            let stride = u64::from(layer.surface.stride);
            let width = u64::from(layer.surface.width);
            let height = u64::from(layer.surface.height);
            for gy in 0..16u64 {
                for gx in 0..16u64 {
                    // A diagnostic only: a cropped or bypassed surface may
                    // make the whole-surface arithmetic overflow, and the
                    // scanout must still return. Skip such a sample.
                    let sample = (|| {
                        let row = gy.checked_mul(height)? / 16;
                        let column = gx.checked_mul(width)? / 16;
                        iova.checked_add(row.checked_mul(stride)?)?
                            .checked_add(column.checked_mul(4)?)
                    })();
                    let Some(at) = sample else {
                        continue;
                    };
                    let mut pixel = [0u8; 4];
                    if matches!(pages.read(memory, at, &mut pixel), Ok(true)) {
                        sampled += 1;
                        if u32::from_le_bytes(pixel) != 0 {
                            nonzero += 1;
                        }
                    }
                }
            }
            note_resolution(
                iova,
                physical,
                reached,
                words,
                layer.surface.width,
                layer.surface.height,
                layer.surface.stride,
                sampled,
                nonzero,
                layer.id,
            );
        }
        let mut missed = false;
        let read = |iova: u64, bytes: &mut [u8]| match pages.read(memory, iova, bytes) {
            Ok(reached) => reached,
            Err(Missed) => {
                missed = true;
                false
            }
        };
        // The GPU composes the frame where the sink can; the CPU otherwise.
        let physical = |iova: u64| pages.physical(iova);
        let offered = sink.try_present_gpu(&layers, damage.clone(), &physical);
        let (result, declined) = match offered {
            Ok(GpuPresent::Taken) => {
                composed.forget();
                (Ok(()), None)
            }
            Ok(GpuPresent::Declined(reason)) => (
                scanout::present(sink.as_mut(), &layers, damage, read, &mut composed),
                Some(reason),
            ),
            Err(error) => (Err(error), None),
        };
        done.put(Composition {
            sink,
            composed,
            result,
            missed,
            declined,
        });
    }
}
