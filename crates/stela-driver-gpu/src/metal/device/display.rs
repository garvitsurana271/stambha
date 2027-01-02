//! Display frames the GPU composes.
//!
//! The display coprocessor model blends a swap's layers into the frame the
//! host's display shows. Where the display's driver shares its scanout
//! buffers as dma-bufs, the device imports them once, and each frame's
//! layers are imported from the guest RAM the display's IOMMU maps for
//! them: the compose kernel writes the frame's damaged rows into a shared
//! buffer, and the CPU only flips it once the command buffer completes.
//! The guest RAM imports are the device's own, so freeing them retires no
//! guest token, and a later frame over the same pages takes the kept
//! binding back. A two-plane extended-range layer the device rendered
//! itself, whose planes it keeps a device copy of, is composed from the
//! copy instead: a WindowServer framebuffer's rows then never cross the bus
//! twice.
use super::resources::{ReadBack, Strides};
use super::{Device, TextureId, pins::Scope};
use crate::metal::{
    binding::{ComposeArguments, ComposeFormat, ComposeLayer},
    command_buffer::{BufferRef, blit::Region},
    error::{Error, Result, ensure},
    pixel_format::PixelFormat,
    resource::TextureDescriptor,
    shader::Compiler,
    vulkan::{
        BufferCreate, BufferUsage, MemoryProperties,
        backend::{Backend, Object},
        object::{Buffer, BufferInfo, Image, Memory, MemoryRequest},
    },
};
use alloc::{format, string::String, vec::Vec};
use core::ops::Range;
use stela_contracts::gate::MemoryRange;

/// The Metal queue of the device's display compositions, which no guest
/// queue's held work delays.
const DISPLAY_QUEUE: u64 = u64::MAX - 1;

/// Temporary diagnostic read-backs of the intermediate display chain.
enum ProbeKind {
    Half { width: u64 },
    SurfaceRow { width: u64 },
    Dirty { tiles_x: u32, tiles_y: u32 },
    Bgra8Row { width: u64 },
    Bgra8Stats { width: u64, height: u64 },
}

struct ProbeRead {
    key: String,
    read: ReadBack,
    kind: ProbeKind,
}

#[derive(Default)]
pub(super) struct Diagnostics {
    bgr: Option<TextureId>,
    bgr_id: u32,
    reads: Vec<ProbeRead>,
    last: Vec<(String, String)>,
}

impl Diagnostics {
    pub(super) fn set_bgr(&mut self, id: TextureId) {
        if self.bgr.is_none() {
            self.bgr = Some(id);
            self.bgr_id = id.0;
        }
    }
}

/// The usage of the buffers the compose kernel addresses.
const ADDRESSED: BufferUsage =
    BufferUsage::STORAGE_BUFFER.union(BufferUsage::SHADER_DEVICE_ADDRESS);

/// A display's scanout buffer the device imported, which compositions
/// write.
#[derive(Debug)]
pub struct ScanoutBuffer {
    memory: Memory,
    buffer: Buffer,
    address: u64,
    bytes: u64,
    /// A buffer in the device's own memory that the compose kernel writes,
    /// which the copy engine then moves into the imported buffer. A shader's
    /// raw stores reach the device's memory but not every imported dma-buf,
    /// while the copy engine reaches both. The bytes are the allocation's,
    /// charged to the device and released with it.
    native: Option<(Memory, Buffer, u64)>,
}

impl ScanoutBuffer {
    pub fn bytes(&self) -> u64 {
        self.bytes
    }
}

/// Why a scanout import failed, and whether the driver already owns the
/// descriptor: the import succeeded before a later step failed, so a caller
/// closing `descriptors.skip(consumed)` must count this one as taken.
#[derive(Debug)]
pub struct ImportFailure {
    pub error: Error,
    pub taken: bool,
}

/// A plane of a display layer in guest RAM: its pages in the order the
/// display's IOMMU maps them, and the offset from their first byte to the
/// plane's first pixel, negative when the layer's rows start past the
/// pages' first.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DisplayPlane {
    pub ranges: Vec<MemoryRange>,
    pub origin: i64,
}

/// A layer of a display frame: its color plane and, for
/// [`ComposeFormat::Xr10A8`], its alpha plane, their bytes per row, and its
/// source and destination rectangles as `[x, y, width, height]`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DisplayLayer {
    pub color: DisplayPlane,
    pub alpha: Option<DisplayPlane>,
    pub stride: u32,
    pub alpha_stride: u32,
    pub format: ComposeFormat,
    pub premultiplied: bool,
    pub source: [u32; 4],
    pub destination: [u32; 4],
    /// The layer's IOSurface ID, zero where none is known. A two-plane
    /// layer the device rendered is composed from its planes' device copy
    /// ([`PlaneCopy`](crate::metal::pass::PlaneCopy)), which holds what they
    /// do, rather than from the guest RAM of `color` and `alpha`.
    pub surface: u32,
}

/// A frame's rows to compose into a scanout buffer of `width` BGRX pixels
/// a row, `pitch` bytes apart: black, then each layer bottom first.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DisplayFrame {
    pub pitch: u32,
    pub width: u32,
    pub rows: Range<u32>,
    pub layers: Vec<DisplayLayer>,
}

/// A plane's pages imported for one composition.
#[derive(Clone, Copy)]
struct Imported {
    memory: Memory,
    buffer: Buffer,
}

/// One texture over an IOSurface, for the display probe: how many
/// attachment views the passes made, how many tested color copies and
/// working images it keeps, and its format and extent.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SurfaceTexture {
    pub id: u32,
    pub views: u32,
    pub colors: u32,
    pub working: u32,
    pub pixel_format: crate::metal::pixel_format::PixelFormat,
    pub extent: [u32; 2],
}

/// What an IOSurface's working image holds, for the display's probe: the
/// texture over the surface, the formats the surface and the image use, and
/// the image's rendered array layers and extent.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DisplayImageInfo {
    pub texture: u32,
    pub attachment_views: u32,
    pub surface_textures: Vec<SurfaceTexture>,
    pub pixel_format: crate::metal::pixel_format::PixelFormat,
    pub working_format: Option<crate::metal::vulkan::Format>,
    pub base_layer: u32,
    pub layers: u32,
    pub extent: [u32; 2],
}

impl<B: Backend, C: Compiler> Device<B, C> {
    /// Takes the count of display layers composed from a device copy of
    /// their planes since the last call.
    pub fn take_display_copies(&mut self) -> u64 {
        core::mem::take(&mut self.display_copies)
    }

    /// Imports the dma-buf `fd` of `bytes`, a display's scanout buffer.
    /// The driver owns `fd` once this succeeds, and after an error once the
    /// memory was imported but no buffer could be placed on it: the failure
    /// says whether it took the descriptor ([`ImportFailure::taken`]).
    pub fn import_scanout(
        &mut self,
        fd: i32,
        bytes: u64,
    ) -> core::result::Result<ScanoutBuffer, ImportFailure> {
        let pre = |error| ImportFailure {
            error,
            taken: false,
        };
        let taken = |error| ImportFailure { error, taken: true };
        self.ensure_admission().map_err(pre)?;
        // The compose kernel writes a buffer of the device's own memory, and
        // the copy engine moves those rows into the imported buffer. Without
        // the memory to spare, compositions write the import directly, which
        // some drivers drop. Try that allocation before importing: once the
        // import succeeds the driver owns `fd`, so no later failure may
        // hand it back to a caller that closes it.
        let info = BufferInfo {
            size: bytes,
            usage: ADDRESSED | BufferUsage::TRANSFER_SRC | BufferUsage::TRANSFER_DST,
            flags: BufferCreate::EMPTY,
        };
        let request = MemoryRequest {
            device_address: true,
            required: MemoryProperties::DEVICE_LOCAL,
            preferred: MemoryProperties::EMPTY,
            mapped: false,
        };
        let native_allocation = match self.make_buffer(&info, request) {
            Ok(allocation) => {
                self.allocated += allocation.allocated;
                Some(allocation)
            }
            // The staging buffer is optional: any failure but the device's
            // loss falls back to composing into the import directly, even
            // when direct import would work. A lost device refuses the
            // import itself.
            Err(error) if !matches!(error, Error::DeviceLost) => {
                // The fallback consumes this attempt's refusal: it must not
                // ride along to a later operation's refusal line.
                self.clear_allocation_refusal();
                None
            }
            Err(error) => return Err(pre(error)),
        };
        let memory = match self.backend.import_dma_buf(fd, bytes) {
            Ok(memory) => memory,
            Err(error) => {
                if let Some(allocation) = native_allocation {
                    self.release_for(Scope::DEVICE, |device| {
                        device.defer(Object::Buffer(allocation.buffer));
                        device.release_memory(allocation.memory, allocation.allocated);
                    });
                }
                return Err(pre(error));
            }
        };
        self.book_memory(memory, bytes, || format!("scanout buffer of {bytes} bytes"));
        let (buffer, imported_address) = match self.addressed(memory, bytes) {
            Ok(addressed) => addressed,
            Err(error) => {
                if let Some(allocation) = native_allocation {
                    self.release_for(Scope::DEVICE, |device| {
                        device.defer(Object::Buffer(allocation.buffer));
                        device.release_memory(allocation.memory, allocation.allocated);
                    });
                }
                return Err(taken(error));
            }
        };
        let (address, native) = match native_allocation {
            Some(allocation) => (
                allocation.address,
                Some((allocation.memory, allocation.buffer, allocation.allocated)),
            ),
            None => (imported_address, None),
        };
        Ok(ScanoutBuffer {
            memory,
            buffer,
            address,
            bytes,
            native,
        })
    }

    /// Frees `scanout` once no composition writes it.
    pub fn release_scanout(&mut self, scanout: ScanoutBuffer) {
        let ScanoutBuffer {
            memory,
            buffer,
            native,
            ..
        } = scanout;
        if let Some((native_memory, native_buffer, native_bytes)) = native {
            self.release_for(Scope::DEVICE, |device| {
                device.defer(Object::Buffer(native_buffer));
                device.release_memory(native_memory, native_bytes);
            });
        }
        self.release_imported(Imported { memory, buffer });
    }

    /// Commits the composition of `frame` into `scanout`, answering the
    /// command buffer whose completion makes its rows the display's.
    pub fn compose_display(
        &mut self,
        scanout: &ScanoutBuffer,
        frame: &DisplayFrame,
    ) -> Result<u64> {
        self.ensure_admission()?;
        let rows = frame.rows.end.saturating_sub(frame.rows.start);
        let last = u64::from(frame.rows.end.max(1) - 1) * u64::from(frame.pitch);
        ensure(
            u64::from(frame.width) * 4 <= u64::from(frame.pitch)
                && (rows == 0 || last + u64::from(frame.width) * 4 <= scanout.bytes),
            "a display frame's rows lie in its scanout buffer",
        )?;
        ensure(
            frame.layers.len() <= ComposeArguments::MAX_LAYERS as usize,
            "a display frame has at most four layers",
        )?;
        let count = frame
            .width
            .checked_mul(rows)
            .ok_or(Error::Unsupported("display frames of 4 Gi pixels"))?;
        let mut imported = Vec::new();
        let made = self.compose_layers(scanout, frame, count, &mut imported);
        for plane in imported {
            self.release_imported(plane);
        }
        made
    }

    /// Copies the two-plane surface of `frame`'s bottom layer into
    /// `scanout` with the copy engine, which a GPU without device addresses
    /// reaches, and answers the command buffer's serial, the color plane's
    /// bytes per row and the surface's height. The CPU decodes the copy.
    pub fn gather_display(
        &mut self,
        scanout: &ScanoutBuffer,
        frame: &DisplayFrame,
    ) -> Result<(u64, u32, u32)> {
        self.ensure_admission()?;
        let layer = frame
            .layers
            .first()
            .filter(|layer| matches!(layer.format, ComposeFormat::Xr10A8) && layer.surface != 0)
            .ok_or(Error::Unsupported(
                "the display's bottom layer is not a two-plane surface",
            ))?;
        let (source, color_offset, bytes_per_row, height, _width, texture) = self
            .display_copy(layer.surface)
            .ok_or(Error::Unsupported("the surface keeps no device copy"))?;
        let color_bytes = u64::from(bytes_per_row) * u64::from(height);
        ensure(
            color_bytes <= scanout.bytes,
            "the surface's color plane fits the scanout buffer",
        )?;
        let destination = BufferRef {
            buffer: scanout.buffer,
            offset: 0,
            address: scanout.address,
            length: scanout.bytes,
        };
        let mut commands = self.new_command_buffer();
        let recorded = commands
            .begin_blit()
            .and_then(|()| commands.copy_buffer(source, color_offset, destination, 0, color_bytes))
            .and_then(|()| commands.end_encoding(&mut self.resolver()));
        match recorded {
            Ok(()) => {
                let serial = self.commit_on(0, DISPLAY_QUEUE, commands)?;
                // Pin the source texture for this key-0 copy only now that
                // the copy is committed: its connection-scoped release must
                // wait for it. A failed prepare submitted nothing.
                self.add_readers(super::resources::Readers::Texture, texture);
                Ok((serial, bytes_per_row as u32, height))
            }
            Err(error) => {
                self.discard(commands);
                Err(error)
            }
        }
    }

    /// IOSurface `surface`'s working-image layers: the texture over it, the
    /// first rendered layer, how many layers the passes rendered, the image's
    /// extent, and the surface's and image's formats. The layer after the
    /// rendered ones mirrors the encoded planes.
    pub fn display_image_info(&self, surface: u32) -> Option<DisplayImageInfo> {
        self.display_image(surface).map(
            |(
                texture,
                attachment_views,
                working_format,
                _,
                descriptor,
                base_layer,
                layers,
                extent,
            )| {
                DisplayImageInfo {
                    texture,
                    attachment_views,
                    surface_textures: self.surface_textures(surface),
                    pixel_format: descriptor.pixel_format,
                    working_format,
                    base_layer: base_layer as u32,
                    layers,
                    extent,
                }
            },
        )
    }

    /// Starts the read of the working image of `frame`'s bottom two-plane
    /// surface, as its passes rendered it, into host-cached memory by a GPU
    /// copy that connection `key` commits on its read-back queue. The read is
    /// the same one `getBytes` takes for a texture, which does not hang on a
    /// device without buffer device addresses, and the CPU converts its
    /// texels to BGRA once it completes. Answers the read, the row's bytes,
    /// the image's height, the bytes of one of its texels, its texture and
    /// whether the writer stores sRGB-encoded display levels (the working
    /// image holds linear values, which the decode encodes like the plane).
    pub fn begin_display_read_back(
        &mut self,
        key: u64,
        surface: u32,
    ) -> Result<(ReadBack, u32, u32, u32, u32, bool)> {
        let (texture, _, working_format, image, descriptor, _base_layer, layers, extent) = self
            .display_image(surface)
            .ok_or(Error::Unsupported("the surface keeps no working image"))?;
        let srgb = descriptor.pixel_format.describe().srgb;
        self.begin_working_read_back(
            key,
            texture,
            working_format,
            srgb,
            image,
            descriptor,
            layers,
            extent,
        )
    }

    /// [`Self::begin_display_read_back`] for texture `texture` over the
    /// surface, whether or not the last encode named it.
    pub fn begin_display_read_back_of(
        &mut self,
        key: u64,
        surface: u32,
        texture: u32,
    ) -> Result<(ReadBack, u32, u32, u32, u32, bool)> {
        let (texture, _, working_format, image, descriptor, _base_layer, layers, extent) = self
            .display_image_of(surface, texture)
            .ok_or(Error::Unsupported("the texture keeps no working image"))?;
        let srgb = descriptor.pixel_format.describe().srgb;
        self.begin_working_read_back(
            key,
            texture,
            working_format,
            srgb,
            image,
            descriptor,
            layers,
            extent,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn begin_working_read_back(
        &mut self,
        key: u64,
        texture: u32,
        working_format: Option<crate::metal::vulkan::Format>,
        srgb: bool,
        image: Image,
        mut descriptor: TextureDescriptor,
        layers: u32,
        extent: [u32; 2],
    ) -> Result<(ReadBack, u32, u32, u32, u32, bool)> {
        self.ensure_admission()?;
        let [width, height] = extent;
        // The working image holds its texels in the format it was made with,
        // in `layers + 2` array layers.
        let (pixel_format, texel) = match working_format {
            Some(crate::metal::vulkan::Format::R32G32B32A32Sfloat) => {
                (PixelFormat::Rgba32Float, 16u64)
            }
            _ => (PixelFormat::Rgba16Float, 8u64),
        };
        descriptor.pixel_format = pixel_format;
        descriptor.array_length = u64::from(layers) + 2;
        let bytes_per_row = u64::from(width) * texel;
        // The working image is zero-based, whatever array layer the source
        // view was named through: its passes rendered layer 0 first, and the
        // layer after them mirrors the planes. Reading at the view's base
        // would take that mirror or another layer, not the rendered pixels.
        let region = Region {
            slice: 0,
            level: 0,
            origin: [0, 0, 0],
            size: [u64::from(width), u64::from(height), 1],
        };
        let strides = Strides {
            bytes_per_row,
            bytes_per_image: 0,
        };
        let length = usize::try_from(bytes_per_row * u64::from(height))
            .map_err(|_| Error::Unsupported("a working image larger than the address space"))?;
        let read_back =
            self.begin_image_read_back(key, image, &descriptor, &region, strides, length)?;
        // Register this read's reader only now that its copy is committed:
        // the copy runs under key 0, which the texture's connection-scoped
        // release would not otherwise see, so that release must wait for
        // it. A failed start submitted nothing and pins nothing.
        self.add_readers(super::resources::Readers::Texture, texture);
        Ok((
            read_back,
            bytes_per_row as u32,
            height,
            texel as u32,
            texture,
            srgb,
        ))
    }

    /// Starts the read of the device copy of `surface`'s color plane — the
    /// codes its encode wrote, which the host cannot reach through the guest
    /// planes on a GPU without device addresses — into host-cached memory.
    /// Answers the read, the codes' bytes per row, the plane's height and the
    /// writer's logical width.
    pub fn begin_display_planes_read_back(
        &mut self,
        key: u64,
        surface: u32,
    ) -> Result<(ReadBack, u32, u32, u32)> {
        self.ensure_admission()?;
        let (source, offset, bytes_per_row, height, width, texture) = self
            .display_copy(surface)
            .ok_or(Error::Unsupported("the surface keeps no device copy"))?;
        let read = self.begin_buffer_read_back(key, source, offset, bytes_per_row, height)?;
        // The copy is committed: its connection-scoped release must wait
        // for it.
        self.add_readers(super::resources::Readers::Texture, texture);
        Ok((read, bytes_per_row, height, width))
    }

    fn half_pixel(row: &[u8], x: usize) -> Option<(u16, u16, u16, u16)> {
        let at = x.checked_mul(8)?;
        let bytes = row.get(at..at + 8)?;
        Some((
            u16::from_le_bytes([bytes[0], bytes[1]]),
            u16::from_le_bytes([bytes[2], bytes[3]]),
            u16::from_le_bytes([bytes[4], bytes[5]]),
            u16::from_le_bytes([bytes[6], bytes[7]]),
        ))
    }

    fn f32_pixel(row: &[u8], x: usize) -> Option<[u32; 4]> {
        let at = x.checked_mul(16)?;
        let bytes = row.get(at..at + 16)?;
        Some(core::array::from_fn(|channel| {
            let at = channel * 4;
            u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]])
        }))
    }

    fn bgra_pixel(row: &[u8], x: usize) -> Option<[u8; 4]> {
        let at = x.checked_mul(4)?;
        let bytes = row.get(at..at + 4)?;
        Some([bytes[0], bytes[1], bytes[2], bytes[3]])
    }

    fn format_probe(kind: &ProbeKind, bytes: &[u8]) -> String {
        match *kind {
            ProbeKind::Half { width } => {
                let mid = (width / 2) as usize;
                let end = width.saturating_sub(1) as usize;
                let a = Self::half_pixel(bytes, 0);
                let b = Self::half_pixel(bytes, mid);
                let c = Self::half_pixel(bytes, end);
                format!("half@0={a:04x?} @mid={b:04x?} @end={c:04x?}")
            }
            ProbeKind::SurfaceRow { width } => {
                let mid = (width / 2) as usize;
                let end = width.saturating_sub(1) as usize;
                let show = |p: Option<[u32; 4]>| match p {
                    Some([r, g, bl, al]) => format!("[{r:08x},{g:08x},{bl:08x},{al:08x}]"),
                    None => String::from("none"),
                };
                format!(
                    "work@0={} @mid={} @end={}",
                    show(Self::f32_pixel(bytes, 0)),
                    show(Self::f32_pixel(bytes, mid)),
                    show(Self::f32_pixel(bytes, end)),
                )
            }
            ProbeKind::Dirty { tiles_x, tiles_y } => {
                let texels = (tiles_x as usize).saturating_mul(tiles_y as usize);
                let mut nonzero = 0u32;
                let mut max = 0u32;
                let mut head = [0u32; 4];
                for index in 0..texels {
                    let at = index * 16;
                    if at + 4 > bytes.len() {
                        break;
                    }
                    let value = u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap_or([0; 4]));
                    if value != 0 {
                        nonzero += 1;
                    }
                    max = max.max(value);
                    if index < head.len() {
                        head[index] = value;
                    }
                }
                format!("dirty nz={nonzero}/{texels} max={max:#x} head={head:08x?}")
            }
            ProbeKind::Bgra8Stats { width, height } => {
                let total = width.saturating_mul(height) as usize;
                let mut nz = 0u32;
                let mut max = 0u8;
                let mut first = None;
                for index in 0..total {
                    let at = index * 4;
                    let Some(pixel) = bytes.get(at..at + 4) else {
                        break;
                    };
                    if pixel.iter().any(|&b| b != 0) {
                        nz += 1;
                        if first.is_none() {
                            let x = (index as u64) % width;
                            let y = (index as u64) / width;
                            first = Some((x, y, [pixel[0], pixel[1], pixel[2], pixel[3]]));
                        }
                    }
                    max = max.max(pixel[0]).max(pixel[1]).max(pixel[2]).max(pixel[3]);
                }
                format!("stats nz={nz}/{total} max={max:02x} first={first:?}")
            }
            ProbeKind::Bgra8Row { width } => {
                let mid = (width / 2) as usize;
                let end = width.saturating_sub(1) as usize;
                let show = |p: Option<[u8; 4]>| match p {
                    Some([b, g, r, a]) => format!("[{b:02x},{g:02x},{r:02x},{a:02x}]"),
                    None => String::from("none"),
                };
                format!(
                    "bgra@0={} @mid={} @end={}",
                    show(Self::bgra_pixel(bytes, 0)),
                    show(Self::bgra_pixel(bytes, mid)),
                    show(Self::bgra_pixel(bytes, end)),
                )
            }
        }
    }

    fn poll_diagnostic_reads(&mut self) {
        let reads = core::mem::take(&mut self.diagnostic_probes.reads);
        for probe in reads {
            let ProbeRead { key, read, kind } = probe;
            match self.read_back_complete(&read) {
                Ok(true) => {
                    let mut bytes = Vec::new();
                    let _ = read.write_out(|_, row| {
                        bytes.extend_from_slice(row);
                        Ok::<(), ()>(())
                    });
                    self.end_read_back(read);
                    let value = Self::format_probe(&kind, &bytes);
                    let unchanged = self
                        .diagnostic_probes
                        .last
                        .iter()
                        .any(|(known, old)| *known == key && *old == value);
                    if !unchanged {
                        if let Some((_, old)) = self
                            .diagnostic_probes
                            .last
                            .iter_mut()
                            .find(|(known, _)| *known == key)
                        {
                            *old = value.clone();
                        } else {
                            self.diagnostic_probes
                                .last
                                .push((key.clone(), value.clone()));
                        }
                        self.push_surface_note(format!("DIAG {key} {value}"));
                    }
                }
                Ok(false) => self
                    .diagnostic_probes
                    .reads
                    .push(ProbeRead { key, read, kind }),
                Err(_) => self.end_read_back(read),
            }
        }
    }

    fn schedule_diagnostic_reads(&mut self) {
        let pending = |reads: &[ProbeRead], key: &str| reads.iter().any(|probe| probe.key == key);
        if let Some(id) = self.diagnostic_probes.bgr {
            let key = format!("bgr id={}", self.diagnostic_probes.bgr_id);
            if !pending(&self.diagnostic_probes.reads, &key) {
                let image = self.texture_image(id);
                let descriptor = self.texture_descriptor(id).map(|value| *value);
                if let (Ok(image), Ok(mut descriptor)) = (image, descriptor) {
                    let width = descriptor.width;
                    descriptor.pixel_format = PixelFormat::Rgba16Float;
                    descriptor.array_length = 1;
                    let row = width * 8;
                    let region = Region {
                        slice: 0,
                        level: 0,
                        origin: [0, descriptor.height / 2, 0],
                        size: [width, 1, 1],
                    };
                    let strides = Strides {
                        bytes_per_row: row,
                        bytes_per_image: 0,
                    };
                    if let Ok(read) = self.begin_image_read_back(
                        0,
                        image,
                        &descriptor,
                        &region,
                        strides,
                        row as usize,
                    ) {
                        // Pin the reader: this key-0 read is invisible to the
                        // connection-scoped release (see begin_working_read_back).
                        self.add_readers(super::resources::Readers::Texture, id.0);
                        self.diagnostic_probes.reads.push(ProbeRead {
                            key,
                            read,
                            kind: ProbeKind::Half { width },
                        });
                    }
                }
            }
        }
        let surfaces = self.extended_surfaces();
        for surface in surfaces {
            let textures: Vec<u32> = self
                .surface_textures(surface)
                .into_iter()
                .filter(|texture| texture.working != 0)
                .map(|texture| texture.id)
                .collect();
            for texture in textures {
                let key = format!("surf={surface} tex={texture}");
                if !pending(&self.diagnostic_probes.reads, &key) {
                    if let Some((_, _, working, image, descriptor, _, layers, extent)) =
                        self.display_image_of(surface, texture)
                    {
                        if working == Some(crate::metal::vulkan::Format::R32G32B32A32Sfloat)
                            && extent[0] != 0
                            && extent[1] != 0
                        {
                            let width = u64::from(extent[0]);
                            let height = u64::from(extent[1]);
                            let mut row_descriptor = descriptor;
                            row_descriptor.pixel_format = PixelFormat::Rgba32Float;
                            row_descriptor.array_length = u64::from(layers) + 2;
                            let row = width * 16;
                            let region = Region {
                                slice: 0,
                                level: 0,
                                origin: [0, height / 2, 0],
                                size: [width, 1, 1],
                            };
                            let strides = Strides {
                                bytes_per_row: row,
                                bytes_per_image: 0,
                            };
                            if let Ok(read) = self.begin_image_read_back(
                                0,
                                image,
                                &row_descriptor,
                                &region,
                                strides,
                                row as usize,
                            ) {
                                // Pin the reader: this key-0 read is invisible to the
                                // connection-scoped release.
                                self.add_readers(super::resources::Readers::Texture, texture);
                                self.diagnostic_probes.reads.push(ProbeRead {
                                    key,
                                    read,
                                    kind: ProbeKind::SurfaceRow { width },
                                });
                            }
                        }
                    }
                }
                let key = format!("dirty={surface} tex={texture}");
                if !pending(&self.diagnostic_probes.reads, &key) {
                    if let Some((_, _, working, image, descriptor, _, layers, extent)) =
                        self.display_image_of(surface, texture)
                    {
                        if working == Some(crate::metal::vulkan::Format::R32G32B32A32Sfloat)
                            && extent[0] != 0
                            && extent[1] != 0
                        {
                            let width = u64::from(extent[0]);
                            let height = u64::from(extent[1]);
                            let mut dirty_descriptor = descriptor;
                            dirty_descriptor.pixel_format = PixelFormat::Rgba32Uint;
                            dirty_descriptor.array_length = u64::from(layers) + 2;
                            let tiles_x = width.div_ceil(64);
                            let tiles_y = height.div_ceil(64);
                            let dirty_row = tiles_x * 16;
                            let region = Region {
                                slice: 2,
                                level: 0,
                                origin: [0, 0, 0],
                                size: [tiles_x, tiles_y, 1],
                            };
                            let strides = Strides {
                                bytes_per_row: dirty_row,
                                bytes_per_image: 0,
                            };
                            if let Ok(read) = self.begin_image_read_back(
                                0,
                                image,
                                &dirty_descriptor,
                                &region,
                                strides,
                                (dirty_row * tiles_y) as usize,
                            ) {
                                // Pin the reader: this key-0 read is invisible to the
                                // connection-scoped release.
                                self.add_readers(super::resources::Readers::Texture, texture);
                                self.diagnostic_probes.reads.push(ProbeRead {
                                    key,
                                    read,
                                    kind: ProbeKind::Dirty {
                                        tiles_x: tiles_x as u32,
                                        tiles_y: tiles_y as u32,
                                    },
                                });
                            }
                        }
                    }
                }
            }
        }
        for (label, size) in [("bgra512", 512u64), ("bgra1366", 1366u64)] {
            let height = if size == 512 { 512 } else { 768 };
            let mut textures = self.textures_matching(PixelFormat::Bgra8Unorm, size, height);
            textures.sort_by_key(|id| id.0);
            if textures.len() > 8 {
                textures.drain(..textures.len() - 8);
            }
            for id in textures {
                let aligned = self.has_aligned_copy(id);
                for y in [0, height / 2] {
                    let key = format!("{label} id={} aligned={aligned} y={y}", id.0);
                    if pending(&self.diagnostic_probes.reads, &key) {
                        continue;
                    }
                    let image = self.texture_image(id);
                    let descriptor = self.texture_descriptor(id).map(|value| *value);
                    if let (Ok(image), Ok(mut descriptor)) = (image, descriptor) {
                        let width = descriptor.width;
                        descriptor.array_length = 1;
                        let row = width * 4;
                        let region = Region {
                            slice: 0,
                            level: 0,
                            origin: [0, y, 0],
                            size: [width, 1, 1],
                        };
                        let strides = Strides {
                            bytes_per_row: row,
                            bytes_per_image: 0,
                        };
                        if let Ok(read) = self.begin_image_read_back(
                            0,
                            image,
                            &descriptor,
                            &region,
                            strides,
                            row as usize,
                        ) {
                            // Pin the reader: this key-0 read is invisible to the
                            // connection-scoped release.
                            self.add_readers(super::resources::Readers::Texture, id.0);
                            self.diagnostic_probes.reads.push(ProbeRead {
                                key,
                                read,
                                kind: ProbeKind::Bgra8Row { width },
                            });
                        }
                    }
                }
                if label == "bgra512" {
                    let stats_key = format!("bgra512stats id={} aligned={aligned}", id.0);
                    if !pending(&self.diagnostic_probes.reads, &stats_key) {
                        let image = self.texture_image(id);
                        let descriptor = self.texture_descriptor(id).map(|value| *value);
                        if let (Ok(image), Ok(mut descriptor)) = (image, descriptor) {
                            let width = descriptor.width;
                            let height = descriptor.height;
                            descriptor.array_length = 1;
                            let row = width * 4;
                            let region = Region {
                                slice: 0,
                                level: 0,
                                origin: [0, 0, 0],
                                size: [width, height, 1],
                            };
                            let strides = Strides {
                                bytes_per_row: row,
                                bytes_per_image: 0,
                            };
                            let length = row.saturating_mul(height) as usize;
                            if let Ok(read) = self.begin_image_read_back(
                                0,
                                image,
                                &descriptor,
                                &region,
                                strides,
                                length,
                            ) {
                                // Pin the reader: this key-0 read is invisible to the
                                // connection-scoped release.
                                self.add_readers(super::resources::Readers::Texture, id.0);
                                self.diagnostic_probes.reads.push(ProbeRead {
                                    key: stats_key,
                                    read,
                                    kind: ProbeKind::Bgra8Stats { width, height },
                                });
                            }
                        }
                    }
                }
            }
        }
    }

    pub(super) fn poll_diagnostic_probes(&mut self) {
        self.poll_diagnostic_reads();
        self.schedule_diagnostic_reads();
    }

    fn compose_layers(
        &mut self,
        scanout: &ScanoutBuffer,
        frame: &DisplayFrame,
        count: u32,
        imported: &mut Vec<Imported>,
    ) -> Result<u64> {
        let mut layers = Vec::new();
        for layer in &frame.layers {
            let copy = match layer.format {
                ComposeFormat::Xr10A8 if layer.surface != 0 => {
                    self.surface_copy(layer.surface, layer.source)
                }
                _ => None,
            };
            if let Some(copy) = copy {
                self.display_copies += 1;
                layers.push(ComposeLayer {
                    color: copy.color,
                    alpha: copy.alpha,
                    stride: copy.color_bytes_per_row,
                    alpha_stride: copy.alpha_bytes_per_row,
                    format: layer.format,
                    premultiplied: layer.premultiplied,
                    source: layer.source,
                    destination: layer.destination,
                });
                continue;
            }
            let alpha = match (layer.format, &layer.alpha) {
                (ComposeFormat::Xr10A8, Some(alpha)) => Some(alpha),
                (ComposeFormat::Xr10A8, None) => {
                    return Err(Error::Invalid(
                        "a two-plane display layer has its alpha plane",
                    ));
                }
                _ => None,
            };
            let color = self.import_plane(&layer.color, layer.stride, 4, layer.source)?;
            imported.push(color.0);
            let alpha = match alpha {
                Some(plane) => {
                    let alpha = self.import_plane(plane, layer.alpha_stride, 1, layer.source)?;
                    imported.push(alpha.0);
                    alpha.1
                }
                None => 0,
            };
            layers.push(ComposeLayer {
                color: color.1,
                alpha,
                stride: layer.stride,
                alpha_stride: layer.alpha_stride,
                format: layer.format,
                premultiplied: layer.premultiplied,
                source: layer.source,
                destination: layer.destination,
            });
        }
        let arguments = ComposeArguments {
            destination: scanout.address,
            pitch: frame.pitch,
            width: frame.width,
            first_row: frame.rows.start,
            count,
            layers,
        };
        let native = scanout.native.as_ref().map(|(_, buffer, _)| *buffer);
        let bytes = scanout.bytes;
        let rows = frame.rows.clone();
        let pitch = u64::from(frame.pitch);
        let imported_ref = || BufferRef {
            buffer: scanout.buffer,
            offset: 0,
            address: 0,
            length: bytes,
        };
        let native_ref = |native| BufferRef {
            buffer: native,
            offset: 0,
            address: 0,
            length: bytes,
        };
        let mut commands = self.new_command_buffer();
        // The span both transfers cover: pitch between rows, visible
        // bytes only in the final row (above which the compose bounds were
        // validated), zero for an empty row range.
        let offset = u64::from(rows.start) * pitch;
        let span = {
            let count = u64::from(rows.end.saturating_sub(rows.start));
            if count == 0 {
                0
            } else {
                (count - 1) * pitch + u64::from(frame.width) * 4
            }
        };
        let recorded = commands
            .begin_blit()
            .and_then(|()| {
                // Seed the device's buffer from the imported one, which holds
                // the previous frame (and, on the first one, a sentinel the
                // CPU wrote): a compose that writes none of it then leaves
                // the sentinel for the copy back, not a guess at zero memory.
                // Only the span copied back is seeded.
                let Some(native) = native else {
                    return Ok(());
                };
                if span == 0 {
                    return Ok(());
                }
                commands.copy_buffer(imported_ref(), offset, native_ref(native), offset, span)
            })
            .and_then(|()| commands.compose(&mut self.resolver(), &arguments))
            .and_then(|()| {
                // The rows the compose kernel wrote in the device's memory
                // move into the imported buffer, which the CPU reads.
                let Some(native) = native else {
                    return Ok(());
                };
                if span == 0 {
                    return Ok(());
                }
                commands.copy_buffer(native_ref(native), offset, imported_ref(), offset, span)
            })
            .and_then(|()| commands.end_encoding(&mut self.resolver()));
        match recorded {
            Ok(()) => self.commit_on(0, DISPLAY_QUEUE, commands),
            Err(error) => {
                self.discard(commands);
                Err(error)
            }
        }
    }

    /// Imports `plane`'s pages, checked to hold every pixel of `source`
    /// at `size` bytes a pixel and `stride` bytes a row, and answers them
    /// with the GPU address of the plane's first pixel.
    fn import_plane(
        &mut self,
        plane: &DisplayPlane,
        stride: u32,
        size: u32,
        source: [u32; 4],
    ) -> Result<(Imported, u64)> {
        let bytes: u64 = plane.ranges.iter().map(|range| range.bytes).sum();
        let [x, y, width, height] = source.map(i128::from);
        let origin = i128::from(plane.origin);
        let first = origin + y * i128::from(stride) + x * i128::from(size);
        let end = origin + (y + height - 1) * i128::from(stride) + (x + width) * i128::from(size);
        ensure(
            width > 0 && height > 0 && first >= 0 && end <= i128::from(bytes),
            "a display layer's source lies in its pages",
        )?;
        let memory = self.backend.import_own(&plane.ranges)?;
        if let Some(key) = self.backend.kept_bound(memory) {
            self.book.retaken(key);
        }
        self.book_memory(memory, bytes, || format!("display layer of {bytes} bytes"));
        let (buffer, address) = self.addressed(memory, bytes)?;
        let imported = Imported { memory, buffer };
        Ok((imported, address.wrapping_add_signed(plane.origin)))
    }

    /// A buffer over all of `memory`, with its GPU address; the memory is
    /// freed when none can be made.
    fn addressed(&mut self, memory: Memory, bytes: u64) -> Result<(Buffer, u64)> {
        let info = BufferInfo {
            size: bytes,
            // The copy engine moves a display's rows in and out of it.
            usage: ADDRESSED | BufferUsage::TRANSFER_SRC | BufferUsage::TRANSFER_DST,
            flags: BufferCreate::EMPTY,
        };
        self.backend
            .create_placed_buffer(&info, memory, 0)
            .inspect_err(|_| {
                self.release_for(Scope::DEVICE, |device| device.release_memory(memory, 0));
            })
    }

    /// Frees an import once no command buffer submitted so far runs: they
    /// are the device's own work, whoever asked for it.
    fn release_imported(&mut self, imported: Imported) {
        self.release_for(Scope::DEVICE, |device| {
            device.defer(Object::Buffer(imported.buffer));
            device.release_memory(imported.memory, 0);
        });
    }
}

#[cfg(test)]
mod tests;
