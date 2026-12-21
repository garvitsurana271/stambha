//! IOSurface textures of Apple's two-plane extended-range formats
//! (`RGB10A8_2P_XR10` and its sRGB variant).
//!
//! The surface's first plane holds each texel's blue, green and red codes in
//! a 32-bit word and its second plane 8-bit alpha, which WindowServer's
//! framebuffers and Core Animation's surfaces share with the display. The
//! texture is those planes: shaders sample and read them through linear
//! images, an `RGB10A2Unorm` view of the codes and an `R8Unorm` view of
//! alpha, which they decode ([`ResourceId::XR10`]). A pass renders the
//! texture as the half floats its format's other textures hold, in a
//! working image kept with it: the pass's start decodes the planes into it
//! when the attachment loads, and its end encodes it into the planes when it
//! stores ([`ExtendedPlanes`]), as an Apple GPU's tile memory holds the
//! outputs between its loads and stores. Shader writes, views, blits and the
//! CPU's copies of these textures are not implemented and are refused; the
//! CPU reaches the surface's planes itself.
//!
//! Where the GPU's memory is not the guest RAM the planes lie in, a
//! rendered texture keeps a device copy of its planes ([`PlaneCopy`]), whose
//! linear images its sampled descriptors view: framebuffer reads (backdrop
//! captures, blur copies) then run at the GPU's memory speed rather than
//! across the bus. The copy holds what the planes hold whoever samples it,
//! named or through an argument buffer (its aligned copies,
//! [`Device::plan_aligned_copies`]): a command buffer refreshes it first
//! when the CPU wrote the surface, whose new seed the guest reports of every
//! live copied texture, and one that wrote the surface through another
//! texture or a buffer refreshes it at its end; a pass after another
//! texture over the same surface stored it in the same command buffer
//! refreshes it before; and an encode writes each texel whose codes or
//! alpha changed into the planes and the copy both, comparing with the
//! copy, which replaces the working image's mirror. Decodes read the copy.
//! The planes stay what the display, the CPU and other processes' textures
//! read. A texture only sampled, as another process's over a surface it
//! does not render, keeps no copy and samples the planes in guest RAM:
//! correct, since they hold what the surface does, but across the bus,
//! which the profile counts (`in_place` in GPU PASSES).
use super::{
    Backing, Device, SurfaceNote, TestedCopyObject, TextureId, TextureObject,
    aligned_copies::{CopyFill, RowCopy},
};
use crate::metal::{
    abi::TextureUsage,
    binding::{HeapArray, NULL_DESCRIPTOR, ResourceId, TexelArguments},
    capabilities::FormatCapabilities,
    command_buffer::{BufferRef, Segment},
    error::{Error, Result, ensure},
    hazard::FULL,
    pass::{AttachmentView, ExtendedPlanes, PlaneAttachment, PlaneCopy, PlanePass, TestedCopy},
    pixel_format::{Encoding, PixelFormat, Planes},
    resource::{self, CpuAccess, PlaneLayout, TextureDescriptor},
    shader::Compiler,
    vulkan::{
        BufferCreate, BufferUsage, ComponentSwizzle, ImageAspects, ImageCreate, ImageTiling,
        ImageType, ImageUsage, ImageViewType, MemoryProperties, SampleCounts,
        backend::BufferAllocation,
        backend::{Backend, Descriptor, Object},
        command::Command,
        object::{
            BufferInfo, ImageInfo, ImageView, ImageViewInfo, MemoryRequest, SubresourceRange,
        },
    },
};
use alloc::{format, vec::Vec};

/// An IOSurface texture's planes and what its working image holds.
///
/// The working image is what passes render: a pass that loads decodes the
/// planes into it only when it may not hold what they do, and a pass that
/// stores encodes it into them, which the display, the CPU and shaders then
/// read. The planes change under the working image when the CPU writes the
/// surface, which changes its seed (`IOSurfaceGetSeed`, as the guest reports
/// it at commit), or when another
/// texture over the same surface encodes into them, which counts in the
/// surface's generation. Without a report the planes are decoded every time.
#[derive(Clone, Copy, Debug)]
pub(in crate::metal::device) struct PlaneState {
    planes: [PlaneLayout; 2],
    /// The surface's ID and the seed its last pass reported.
    surface: Option<(u32, u32)>,
    /// The surface's generation the working image holds, as the texture's
    /// last stored pass encoded it.
    synced: Option<PlaneSync>,
    /// The planes' device copy, which shaders sample in their place.
    copy: Option<PlaneCopy>,
}

#[derive(Clone, Copy, Debug)]
struct PlaneSync {
    storage: ResourceId,
    generation: u64,
    serial: u64,
}

/// What a pass does with an extended-range attachment
/// ([`Device::extended_pass_planes`]).
#[derive(Clone, Copy, Debug)]
pub(in crate::metal::device) struct PlaneActions {
    /// It loads the attachment's texels.
    pub loads: bool,
    /// It stores them.
    pub stores: bool,
    /// The attachment's IOSurface ID and seed, as the guest reported them.
    pub surface: Option<(u32, u32)>,
}

/// Changes planned for the segments that are ready to submit. Only accepted
/// work publishes them, and a background refusal clears its working images.
#[derive(Debug, Default)]
pub(in crate::metal::device) struct PlaneChanges {
    images: Vec<PlaneUpdate>,
    /// How many stores advance each surface's generation.
    stores: Vec<(u32, u64)>,
    /// Stores of unreported surfaces, which advance every generation.
    unreported: u64,
    /// The last writer of each surface since the last unreported store.
    writers: Vec<PlaneWriter>,
    counts: crate::metal::device::pass_times::PlaneCounts,
    /// Traces of the passes that load a working image, for the platform's
    /// log: whether a decode was recorded and whether it was skipped because
    /// the image already held the planes.
    probes: Vec<alloc::string::String>,
}

#[derive(Clone, Copy, Debug)]
struct PlaneUpdate {
    attachment: PlaneAttachment,
    storage: ResourceId,
    synced: Option<PlaneSync>,
}

#[derive(Clone, Copy, Debug)]
struct PlaneWriter {
    note: SurfaceNote,
    copies: [Option<RowCopy>; 2],
}

impl PlaneChanges {
    fn image(&self, texture: TextureId) -> Option<&PlaneUpdate> {
        self.images
            .iter()
            .find(|image| image.attachment.texture == texture)
    }

    fn generation(&self, surface: u32, base: u64) -> u64 {
        let stores = self.stores.iter().find(|&&(id, _)| id == surface);
        base + self.unreported + stores.map_or(0, |&(_, count)| count)
    }

    fn store(&mut self, writer: Option<PlaneWriter>) {
        let Some(writer) = writer else {
            self.unreported += 1;
            self.writers.clear();
            return;
        };
        let surface = writer.note.surface;
        match self.stores.iter_mut().find(|(id, _)| *id == surface) {
            Some((_, count)) => *count += 1,
            None => self.stores.push((surface, 1)),
        }
        match self
            .writers
            .iter_mut()
            .find(|known| known.note.surface == surface)
        {
            Some(known) => *known = writer,
            None => self.writers.push(writer),
        }
    }
}

/// The stamps passes mark their dirty tiles with, one per pass on any
/// texture, never zero. After 2^32 passes a stamp repeats: a tile last
/// marked that long ago is then converted again, which its mirror makes a
/// comparison that writes nothing.
static STAMPS: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);

fn next_stamp() -> u32 {
    loop {
        let stamp = STAMPS
            .fetch_add(1, core::sync::atomic::Ordering::Relaxed)
            .wrapping_add(1);
        if stamp != 0 {
            return stamp;
        }
    }
}

/// The layout of a device copy of a surface's planes of `extent` texels
/// ([`PlaneCopy`]): the codes words, then the alpha bytes, each plane's rows
/// and start aligned as the GPU's linear images take them (`alignments`,
/// [`Capabilities::linear_texture_alignments`]). Answers each plane's
/// layout and the copy's size.
///
/// [`Capabilities::linear_texture_alignments`]: crate::metal::capabilities::Capabilities::linear_texture_alignments
fn device_layout(alignments: (u64, u64), extent: [u64; 2]) -> ([PlaneLayout; 2], u64) {
    let (row, offset) = (alignments.0.max(1), alignments.1.max(1));
    let [width, height] = extent;
    let color_row = (width * 4).next_multiple_of(row);
    let alpha_row = width.next_multiple_of(row);
    let alpha_offset = (color_row * height).next_multiple_of(offset);
    let layouts = [
        PlaneLayout {
            offset: 0,
            bytes_per_row: color_row,
        },
        PlaneLayout {
            offset: alpha_offset,
            bytes_per_row: alpha_row,
        },
    ];
    (layouts, alpha_offset + alpha_row * height)
}

/// Whether `format` is a two-plane extended-range format.
fn extended(format: PixelFormat) -> bool {
    matches!(format.describe().encoding(), Encoding::ExtendedRange(codes) if codes.planes)
}

impl<B: Backend, C: Compiler> Device<B, C> {
    /// `newTextureWithDescriptor:iosurface:plane:` of a two-plane
    /// extended-range format on the buffer over the surface: each plane's
    /// linear image, whose sampled descriptors are consecutive, the alpha
    /// plane's following the codes'. Usages beyond reading and rendering
    /// are reported.
    pub fn new_extended_plane_texture(
        &mut self,
        buffer_id: super::super::BufferId,
        descriptor: &TextureDescriptor,
        planes: [PlaneLayout; 2],
    ) -> Result<TextureId> {
        let formats = descriptor
            .pixel_format
            .extended_planes()
            .ok_or(Error::Invalid("the format has no extended-range planes"))?;
        if !descriptor.swizzle.is_identity() {
            return Err(Error::Unsupported(
                "swizzled two-plane extended-range textures",
            ));
        }
        ensure(
            descriptor.texture_type == crate::metal::abi::TextureType::D2
                && descriptor.mipmap_level_count == 1
                && descriptor.sample_count <= 1,
            "an IOSurface texture is one 2D level",
        )?;
        let unsupported = descriptor
            .usage
            .difference(TextureUsage::SHADER_READ | TextureUsage::RENDER_TARGET);
        if !descriptor.usage.is_empty() && !unsupported.is_empty() {
            self.unsupported(
                "two-plane extended-range textures' usages beyond reading and rendering",
            );
        }
        let readable = |format: PixelFormat| {
            self.capabilities
                .format(format)
                .contains(FormatCapabilities::READ | FormatCapabilities::LINEAR)
        };
        if !formats.iter().all(|&format| readable(format)) {
            return Err(Error::Unsupported(
                "two-plane extended-range textures on this device",
            ));
        }
        let buffer = self.whole_buffer(buffer_id)?;
        let (vk_buffer, memory, memory_offset, length) = (
            buffer.buffer,
            buffer.memory,
            buffer.memory_offset,
            buffer.length,
        );
        let plane = |pixel_format, layout: PlaneLayout| {
            let plane = TextureDescriptor {
                pixel_format,
                usage: TextureUsage::SHADER_READ,
                ..*descriptor
            };
            resource::linear_texture(
                &self.capabilities,
                &plane,
                length,
                layout.offset,
                layout.bytes_per_row,
            )
        };
        let plans = [plane(formats[0], planes[0])?, plane(formats[1], planes[1])?];
        let device = self.device_planes(descriptor)?;
        let mut images = Vec::with_capacity(2);
        let mut views = Vec::with_capacity(2);
        let mut copies = Vec::new();
        let created = (|| -> Result<ResourceId> {
            for (index, ((plan, layout), format)) in
                plans.iter().zip(planes).zip(formats).enumerate()
            {
                let rows = super::aligned_copies::Rows {
                    buffer: vk_buffer,
                    memory,
                    memory_offset,
                    layout,
                    texel_bytes: u64::from(format.describe().block.bytes),
                };
                let sampled = match &device {
                    // The plane's image is its device copy's, placed in the
                    // copy's memory.
                    Some((allocation, layouts, size)) => {
                        let at = layouts[index];
                        let plane = TextureDescriptor {
                            pixel_format: format,
                            usage: TextureUsage::SHADER_READ,
                            ..*descriptor
                        };
                        let device_plan = resource::linear_texture(
                            &self.capabilities,
                            &plane,
                            *size,
                            at.offset,
                            at.bytes_per_row,
                        )?;
                        let info = ImageInfo {
                            usage: (device_plan.image.usage
                                | ImageUsage::TRANSFER_SRC
                                | ImageUsage::TRANSFER_DST)
                                .difference(ImageUsage::HOST_TRANSFER),
                            ..device_plan.image.clone()
                        };
                        let image = self.backend.create_placed_image(
                            &info,
                            allocation.memory,
                            at.offset,
                        )?;
                        images.push(image);
                        let extent = [descriptor.width, descriptor.height].map(|side| side as u32);
                        copies.push(self.device_plane_copy(image, rows, extent)?);
                        device_plan.views.sampled
                    }
                    None => {
                        let (image, copy) = self.plane_image(plan, rows, false)?;
                        images.push(image);
                        copies.extend(copy);
                        plan.views.sampled
                    }
                };
                let info = sampled.ok_or(Error::Invalid("a plane has no sampled view"))?;
                let image = *images.last().expect("the plane's image was just made");
                views.push(self.backend.create_image_view(image, &info)?);
            }
            let first = self.descriptors.allocate_run(HeapArray::SampledImages, 2)?;
            for (index, view) in (first..).zip(&views) {
                self.backend
                    .write_descriptor(index, Descriptor::SampledImage(*view));
            }
            let srgb = if descriptor.pixel_format.describe().srgb {
                ResourceId::XR10_SRGB
            } else {
                0
            };
            Ok(ResourceId::new(first, NULL_DESCRIPTOR)
                .with_planes(Planes::Full, ResourceId::XR10 | srgb)
                .with_filter_class(descriptor.pixel_format.filter_class()))
        })();
        let id = match created {
            Ok(id) => id,
            Err(error) => {
                for view in views {
                    self.backend.destroy(Object::ImageView(view));
                }
                for image in images {
                    self.backend.destroy(Object::Image(image));
                }
                self.release_aligned_copies(copies);
                if let Some((allocation, ..)) = device {
                    self.allocated -= allocation.allocated;
                    self.destroy_cpu_copy(allocation);
                }
                return Err(error);
            }
        };
        let texture = TextureObject {
            image: Some(images[0]),
            descriptor: *descriptor,
            id,
            views,
            texel_views: Vec::new(),
            attachment_views: Vec::new(),
            attachment_storage: Vec::new(),
            tested_copies: Vec::new(),
            cpu_access: CpuAccess::Linear,
            backing: Backing::Buffer(buffer_id),
            memory: None,
            parent: None,
            dependents: 0,
            cpu_copy: None,
            second_plane: Some(images[1]),
            plane_memory: device.map(|(allocation, ..)| allocation),
        };
        let copy = device.map(|(allocation, layouts, _)| {
            let row = |layout: PlaneLayout| layout.bytes_per_row as u32;
            PlaneCopy {
                color: allocation.address + layouts[0].offset,
                color_bytes_per_row: row(layouts[0]),
                alpha: allocation.address + layouts[1].offset,
                alpha_bytes_per_row: row(layouts[1]),
            }
        });
        self.resources.buffers.get_mut(buffer_id.0)?.dependents += 1;
        let id = TextureId(self.resources.textures.insert(texture));
        self.keep_aligned_copies(id, copies);
        self.resources.extended_planes.insert(
            id.0,
            PlaneState {
                planes,
                surface: None,
                synced: None,
                copy,
            },
        );
        Ok(id)
    }

    /// The device copy of a new extended-range IOSurface texture of
    /// `descriptor`'s planes ([`PlaneCopy`]): its memory, each plane's
    /// layout in it and its size. A copy is kept where the GPU's own memory
    /// is not the guest RAM the planes lie in and the texture is rendered:
    /// passes that sample it then read at the GPU's memory speed, and its
    /// encodes compare with it. `None` elsewhere, and when no device memory
    /// is left for it, which is reported once: the planes are then sampled
    /// in place.
    #[allow(clippy::type_complexity)]
    fn device_planes(
        &mut self,
        descriptor: &TextureDescriptor,
    ) -> Result<Option<(BufferAllocation, [PlaneLayout; 2], u64)>> {
        let rendered =
            descriptor.usage.is_empty() || descriptor.usage.contains(TextureUsage::RENDER_TARGET);
        if self.capabilities.has_unified_memory || !rendered {
            return Ok(None);
        }
        let (layouts, size) = device_layout(
            self.capabilities.linear_texture_alignments(),
            [descriptor.width, descriptor.height],
        );
        let info = BufferInfo {
            size,
            usage: BufferUsage::SHADER_DEVICE_ADDRESS
                | BufferUsage::STORAGE_BUFFER
                | BufferUsage::TRANSFER_SRC
                | BufferUsage::TRANSFER_DST,
            flags: BufferCreate::EMPTY,
        };
        let request = MemoryRequest {
            required: MemoryProperties::DEVICE_LOCAL,
            preferred: MemoryProperties::EMPTY,
            mapped: false,
        };
        match self.make_buffer(&info, request) {
            Ok(allocation) => {
                self.allocated += allocation.allocated;
                Ok(Some((allocation, layouts, size)))
            }
            Err(Error::OutOfMemory) if !self.deferred_for_memory() => {
                self.unsupported(
                    "device copies of rendered two-plane extended-range surfaces, which are \
                     then sampled in guest RAM",
                );
                Ok(None)
            }
            Err(error) => Err(error),
        }
    }

    /// Forgets an IOSurface texture's planes, and its surface's generation
    /// once no texture lies in the surface.
    pub(super) fn forget_extended_planes(&mut self, id: TextureId) {
        let Some(state) = self.resources.extended_planes.remove(&id.0) else {
            return;
        };
        if let Some((surface, _)) = state.surface
            && !self
                .resources
                .extended_planes
                .values()
                .any(|other| other.surface.is_some_and(|(other, _)| other == surface))
        {
            self.resources.extended_generations.remove(&surface);
        }
    }

    /// The device copy of the planes of IOSurface `surface` that holds what
    /// they do, where a texture over it keeps one whose source rectangle
    /// `source` (`[x, y, width, height]`) lies in its texture: one no other
    /// texture's write left stale ([`Self::device_copy_holds_rows`]). The
    /// CPU's writes, which change the surface's seed, are seen at the next
    /// command buffer, whose seed reports name it; the display composes
    /// two-plane layers only of the lossless-compressed `&b38` form, which
    /// an Apple GPU's encoder writes and no CPU reads or writes in place.
    pub(in crate::metal::device) fn surface_copy(
        &self,
        surface: u32,
        source: [u32; 4],
    ) -> Option<PlaneCopy> {
        let [x, y, width, height] = source.map(u64::from);
        self.resources
            .extended_planes
            .iter()
            .filter(|(_, state)| state.surface.is_some_and(|(id, _)| id == surface))
            .find_map(|(&id, state)| {
                let copy = state.copy?;
                let texture = self.resources.textures.get(id).ok()?;
                let fits = x + width <= texture.descriptor.width
                    && y + height <= texture.descriptor.height;
                (fits && self.device_copy_holds_rows(TextureId(id))).then_some(copy)
            })
    }

    /// How many of a command buffer's reported textures sample extended-range
    /// planes in guest RAM on a GPU of its own memory: textures of such
    /// planes, or views of one, that keep no device copy. Correct, as the
    /// planes hold what the surface does, but each sample crosses the bus.
    pub(in crate::metal::device) fn planes_in_place(&self, surfaces: &[super::SurfaceNote]) -> u64 {
        if self.capabilities.has_unified_memory {
            return 0;
        }
        let root = |mut id: TextureId| {
            for _ in 0..8 {
                let parent = self.resources.textures.get(id.0).ok()?.parent;
                match parent {
                    Some(parent) => id = parent,
                    None => return Some(id),
                }
            }
            None
        };
        let in_place = surfaces
            .iter()
            .filter_map(|note| root(note.texture?))
            .filter(|id| {
                self.resources
                    .extended_planes
                    .get(&id.0)
                    .is_some_and(|state| state.copy.is_none())
            })
            .count();
        in_place as u64
    }

    /// Whether `id` is an IOSurface texture of extended-range planes.
    pub(super) fn has_extended_planes(&self, id: TextureId) -> bool {
        self.resources.extended_planes.contains_key(&id.0)
    }

    /// The working image an extended-range IOSurface texture renders in, of
    /// `view`'s level and layers: half floats, created on first use and
    /// kept with the texture, with a raw storage view the texel kernels
    /// and storage attachments access.
    pub(super) fn extended_working(
        &mut self,
        id: TextureId,
        view: AttachmentView<()>,
    ) -> Result<TestedCopy> {
        let texture = self.resources.textures.get(id.0)?;
        if let Some(object) = texture
            .tested_copies
            .iter()
            .find(|object| object.view == view && object.aspect == ImageAspects::COLOR)
        {
            return Ok(object.copy);
        }
        let planes = texture
            .image
            .ok_or(Error::Invalid("texture buffers are not attachments"))?;
        let descriptor = texture.descriptor;
        let format = resource::vulkan_format(descriptor.pixel_format)?;
        let raw = resource::raw_texel_format(descriptor.pixel_format)
            .ok_or(Error::Unsupported("rendering to this pixel format"))?;
        let extent = [descriptor.width as u32, descriptor.height as u32];
        let layers = view.range.layer_count;
        // The layer after the rendered ones mirrors the planes: each
        // texel's codes word and alpha byte, which encodes compare; the next
        // holds the dirty tiles passes mark (`TexelArguments::DIRTY_LAYER`).
        let mirrored = layers + 2;
        let info = ImageInfo {
            flags: ImageCreate::MUTABLE_FORMAT | ImageCreate::EXTENDED_USAGE,
            image_type: ImageType::D2,
            format,
            extent: [extent[0], extent[1], 1],
            mip_levels: 1,
            array_layers: mirrored,
            samples: SampleCounts::C1,
            tiling: ImageTiling::Optimal,
            usage: ImageUsage::STORAGE | ImageUsage::COLOR_ATTACHMENT,
            view_formats: alloc::vec![format, raw],
            linear: None,
        };
        let request = MemoryRequest {
            required: MemoryProperties::DEVICE_LOCAL,
            preferred: MemoryProperties::EMPTY,
            mapped: false,
        };
        let (image, memory, bytes) = self.make_image(&info, request)?;
        self.allocated += bytes;
        let view_info = ImageViewInfo {
            view_type: ImageViewType::D2Array,
            format: raw,
            components: [ComponentSwizzle::Identity; 4],
            range: SubresourceRange {
                aspects: ImageAspects::COLOR,
                base_mip_level: 0,
                level_count: 1,
                base_array_layer: 0,
                layer_count: mirrored,
            },
            usage: ImageUsage::STORAGE,
            min_lod: 0.0,
        };
        let created = match self.backend.create_image_view(image, &view_info) {
            Ok(image_view) => match self.descriptor(Descriptor::StorageImage(image_view)) {
                Ok(descriptor) => Ok((image_view, descriptor)),
                Err(error) => {
                    self.backend.destroy(Object::ImageView(image_view));
                    Err(error)
                }
            },
            Err(error) => Err(error),
        };
        let (image_view, storage) = match created {
            Ok(created) => created,
            Err(error) => {
                self.backend.destroy(Object::Image(image));
                self.release_memory(memory, bytes);
                return Err(error);
            }
        };
        let copy = TestedCopy {
            id: ResourceId::texture(NULL_DESCRIPTOR, storage, 1),
            image,
            attachment: planes,
            aspect: ImageAspects::COLOR,
            level: 0,
            base_layer: view.range.base_array_layer,
            layers,
            extent,
            encoding: 0,
            planes: false,
        };
        self.resources
            .textures
            .get_mut(id.0)?
            .tested_copies
            .push(TestedCopyObject {
                view,
                aspect: ImageAspects::COLOR,
                copy,
                memory,
                bytes,
                image_view,
                descriptor: storage,
            });
        Ok(copy)
    }

    /// The attachment view of an extended-range IOSurface texture: its
    /// working image's, created on first use and kept with the texture.
    pub(super) fn extended_attachment_view(
        &mut self,
        id: TextureId,
        view: AttachmentView<()>,
    ) -> Result<ImageView> {
        let working = self.extended_working(id, view)?;
        let texture = self.resources.textures.get(id.0)?;
        let info = ImageViewInfo {
            view_type: view.view_type,
            format: resource::vulkan_format(texture.descriptor.pixel_format)?,
            components: [ComponentSwizzle::Identity; 4],
            range: SubresourceRange {
                base_mip_level: 0,
                base_array_layer: 0,
                ..view.range
            },
            usage: ImageUsage::COLOR_ATTACHMENT,
            min_lod: 0.0,
        };
        let created = self.backend.create_image_view(working.image, &info)?;
        self.resources
            .textures
            .get_mut(id.0)?
            .attachment_views
            .push((view, created));
        Ok(created)
    }

    /// Resolves the ready segment against the current queue order. A pass
    /// can reuse the working image after an accepted store, or after a store
    /// in the same segment, which cannot be refused independently.
    pub(in crate::metal::device) fn prepare_plane_passes(
        &self,
        segment: &mut Segment,
        connection: u64,
        serial: u64,
        leading: &[CopyFill],
    ) -> PlaneChanges {
        let mut changes = PlaneChanges::default();
        if !segment
            .commands
            .iter()
            .any(|command| matches!(command, Command::PlanePass(_)))
        {
            return changes;
        }
        let commands = core::mem::take(&mut segment.commands);
        segment.commands.reserve(commands.len());
        for command in commands {
            match command {
                Command::PlanePass(pass) => self.prepare_plane_pass(
                    &mut segment.commands,
                    *pass,
                    connection,
                    serial,
                    leading,
                    &mut changes,
                ),
                command => segment.commands.push(command),
            }
        }
        changes
    }

    fn prepare_plane_pass(
        &self,
        commands: &mut Vec<Command>,
        pass: PlanePass,
        connection: u64,
        serial: u64,
        leading: &[CopyFill],
        changes: &mut PlaneChanges,
    ) {
        let PlanePass {
            attachment,
            storage,
            extent,
            working_created,
            loads,
            narrows,
            stores,
            writes_rows,
            write_surface,
            decode,
            copy_rows,
            refreshes,
        } = pass;
        let PlaneAttachment {
            texture,
            note,
            whole,
        } = attachment;
        // The guest's fresh seed report at submission may follow the seed
        // captured at commit, after a CPU write and event signal.
        let note =
            note.map(|(surface, seed)| (surface, self.surface_seed(connection, surface, seed)));
        let attachment = PlaneAttachment { note, ..attachment };
        let write_surface = write_surface
            .map(|(surface, seed)| (surface, self.surface_seed(connection, surface, seed)));
        let can_refuse = self.backend.can_refuse_in_background();
        let base = |surface| {
            self.resources
                .extended_generations
                .get(&surface)
                .copied()
                .unwrap_or(0)
        };
        let current = note.and_then(|(surface, _)| {
            let matches = |&sync: &PlaneSync| {
                sync.storage == storage
                    && sync.generation == changes.generation(surface, base(surface))
            };
            if let Some(previous) = changes.image(texture) {
                previous
                    .synced
                    .filter(|sync| previous.attachment.note == note && matches(sync))
            } else {
                self.resources
                    .extended_planes
                    .get(&texture.0)
                    .and_then(|state| {
                        state.synced.filter(|sync| {
                            state.surface == note
                                && matches(sync)
                                && (!can_refuse || !self.queue.pending(sync.serial))
                        })
                    })
            }
        });
        if let Some((surface, seed)) = note {
            changes.probes.push(format!(
                "PROBE XR10 texture={} surface={surface} seed={seed} whole={} ext={}x{} \
                 made={} loads={} narrows={} stores={} writes={} decode={} texels={} \
                 current={} storage={}",
                texture.0,
                whole as u8,
                extent[0],
                extent[1],
                working_created as u8,
                loads as u8,
                narrows as u8,
                stores as u8,
                writes_rows as u8,
                decode.is_some() as u8,
                decode.map_or(0, |(_, texels)| texels),
                current.is_some() as u8,
                storage.0,
            ));
        }
        let note = note.map(|(surface, seed)| SurfaceNote {
            texture: Some(texture),
            surface,
            seed,
        });
        // An intervening alias store can make the opening upload stale,
        // even at an unchanged seed.
        let mut refreshed = false;
        if let Some(note) = note {
            let writer = changes
                .writers
                .iter()
                .find(|writer| writer.note.surface == note.surface);
            let mut refreshes = copy_rows
                .into_iter()
                .flatten()
                .filter(|&rows| match writer {
                    Some(writer) => writer.note != note || !writer.copies.contains(&Some(rows)),
                    None => {
                        changes.unreported != 0
                            || self.plane_copy_needs_refresh(texture, note, rows, leading)
                    }
                })
                .peekable();
            if refreshes.peek().is_some() {
                commands.push(Command::Barrier(FULL));
                for rows in refreshes {
                    commands.push(rows.refresh());
                    changes.counts.copied += 1;
                    changes.counts.copied_texels +=
                        u64::from(rows.region.extent[0]) * u64::from(rows.region.extent[1]);
                }
                commands.push(Command::Barrier(FULL));
                refreshed = true;
            }
        }
        if let Some((arguments, count)) = decode.filter(|_| current.is_none()) {
            if !refreshed {
                commands.push(Command::Barrier(FULL));
            }
            commands.push(Command::StoreTexels { arguments, count });
            commands.push(Command::Barrier(FULL));
            changes.counts.decoded += 1;
            changes.counts.decoded_texels += u64::from(count);
        }
        if writes_rows {
            changes.store(write_surface.map(|(surface, seed)| PlaneWriter {
                note: SurfaceNote {
                    texture: Some(texture),
                    surface,
                    seed,
                },
                copies: if copy_rows.iter().any(Option::is_some) {
                    copy_rows
                } else {
                    refreshes
                },
            }));
        }
        let synced = if !stores {
            None
        } else if !writes_rows && current.is_some() {
            current
        } else {
            note.filter(|_| whole || current.is_some())
                .map(|note| PlaneSync {
                    storage,
                    serial,
                    generation: changes.generation(note.surface, base(note.surface)),
                })
        };
        let update = PlaneUpdate {
            attachment,
            storage,
            synced,
        };
        match changes
            .images
            .iter_mut()
            .find(|image| image.attachment.texture == texture)
        {
            Some(image) => *image = update,
            None => changes.images.push(update),
        }
    }

    /// Publishes only the ready segments accepted by the driver; held passes
    /// are invisible until their waits are satisfied. A released texture
    /// keeps no state even if its slot has already been reused.
    pub(in crate::metal::device) fn apply_plane_changes(
        &mut self,
        serial: u64,
        changes: PlaneChanges,
    ) {
        let PlaneChanges {
            images,
            stores,
            unreported,
            writers,
            counts,
            probes,
        } = changes;
        self.note_plane_counts(counts);
        for probe in probes {
            // The seed changes as the guest rewrites a surface's planes,
            // but names the same state: the hash leaves it out, so a
            // re-encoded surface does not spend the boot's trace budget.
            let hashed = match probe.find(" seed=") {
                Some(at) => {
                    let end = probe[at + 6..]
                        .find(' ')
                        .map_or(probe.len(), |end| at + 6 + end);
                    [&probe[..at], &probe[end..]].concat()
                }
                None => probe.clone(),
            };
            let hash = hashed.bytes().fold(0xcbf2_9ce4_8422_2325u64, |hash, byte| {
                (hash ^ u64::from(byte)).wrapping_mul(0x100_0000_01b3)
            });
            if self.resources.plane_probes.len() >= Self::PLANE_PROBES
                || self.resources.plane_probe_hashes.len() >= Self::PLANE_PROBE_STATES
                || !self.resources.plane_probe_hashes.insert(hash)
            {
                continue;
            }
            self.resources.plane_probes.push(probe);
        }
        if images.is_empty() {
            return;
        }
        if unreported != 0 || !stores.is_empty() {
            // The command buffer's final refreshes may still be held. Until
            // then, another queue must refresh copies of any written aliases.
            self.dirty_plane_aliases(|surface, rows| {
                (unreported != 0 || stores.iter().any(|&(id, _)| surface == Some(id)))
                    && !writers.iter().any(|writer| {
                        surface == Some(writer.note.surface) && writer.copies.contains(&Some(rows))
                    })
            });
            for writer in writers {
                self.submitted_plane_write(serial, writer.note, writer.copies);
            }
        }
        let generations = &mut self.resources.extended_generations;
        if unreported != 0 {
            for generation in generations.values_mut() {
                *generation += unreported;
            }
        }
        for (surface, count) in stores {
            *generations.entry(surface).or_insert(unreported) += count;
        }
        for image in images {
            let id = image.attachment.texture.0;
            if self.resources.textures.get(id).is_ok_and(|texture| {
                texture
                    .tested_copies
                    .iter()
                    .any(|copy| copy.copy.id == image.storage)
            }) && let Some(kept) = self.resources.extended_planes.get_mut(&id)
            {
                kept.surface = image.attachment.note;
                kept.synced = image.synced;
                if let Some((surface, _)) = kept.surface {
                    // Even a load with no draws can establish a current
                    // image; an unreported store must invalidate it too.
                    generations.entry(surface).or_insert(unreported);
                }
            }
        }
        let planes = &self.resources.extended_planes;
        self.resources.extended_generations.retain(|surface, _| {
            planes.values().any(|state| {
                state
                    .surface
                    .is_some_and(|(followed, _)| followed == *surface)
            })
        });
    }

    /// A refused submission did not establish the state it planned to leave.
    pub(in crate::metal::device) fn refuse_plane_changes(&mut self, serial: u64) {
        for state in self.resources.extended_planes.values_mut() {
            if state.synced.is_some_and(|sync| sync.serial == serial) {
                state.synced = None;
            }
        }
    }

    /// What a pass converts of its color attachment `id`, attached as
    /// `view` over `extent`, when its format is a two-plane extended-range
    /// one: an IOSurface texture's planes, decoded into its working image
    /// where the pass begins if it `loads` and the image may not hold them
    /// ([`PlaneState`]), from `surface` as the guest reported it, and
    /// encoded where it ends if it `stores` ([`PlaneActions`]); another
    /// texture's half floats,
    /// which its end holds to the values its texels read. `None` for other
    /// formats.
    pub(in crate::metal::device) fn extended_pass_planes(
        &mut self,
        id: TextureId,
        view: AttachmentView<()>,
        extent: [u32; 2],
        actions: PlaneActions,
    ) -> Result<Option<ExtendedPlanes>> {
        let PlaneActions {
            loads,
            stores,
            surface,
        } = actions;
        let texture = self.resources.textures.get(id.0)?;
        let format = texture.descriptor.pixel_format;
        if !extended(format) {
            return Ok(None);
        }
        if texture.descriptor.sample_count > 1 {
            return Err(Error::Unsupported(
                "multisampled two-plane extended-range attachments",
            ));
        }
        let encoding = format.describe().encoding().texel_kernel();
        let size = [texture.descriptor.width, texture.descriptor.height].map(|size| size as u32);
        let Some(&kept) = self.resources.extended_planes.get(&id.0) else {
            return Ok(Some(ExtendedPlanes {
                storage: self.attachment_storage(id, view)?,
                encoding,
                extent,
                layers: view.range.layer_count,
                stores,
                ..ExtendedPlanes::default()
            }));
        };
        let Backing::Buffer(buffer) = texture.backing else {
            return Err(Error::Invalid("an IOSurface texture lies in its buffer"));
        };
        let BufferRef { address, .. } = self.buffer(buffer)?;
        let narrow = |value: u64| {
            u32::try_from(value).map_err(|_| Error::Invalid("a plane's rows exceed 4 GiB"))
        };
        // Whether the working image is made here, holding the load action's
        // value alone: a stale image of zero alpha would then be the tile
        // memory the pass reads, not what its planes held.
        let working_created = !texture
            .tested_copies
            .iter()
            .any(|object| object.view == view && object.aspect == ImageAspects::COLOR);
        let working = self.extended_working(id, view)?;
        let planes = kept.planes;
        Ok(Some(ExtendedPlanes {
            storage: working.id,
            encoding,
            extent,
            layers: 1,
            working_created,
            color: address + planes[0].offset,
            color_bytes_per_row: narrow(planes[0].bytes_per_row)?,
            alpha: address + planes[1].offset,
            alpha_bytes_per_row: narrow(planes[1].bytes_per_row)?,
            loads,
            stores,
            // What it does not draw keeps the planes' codes, whether its
            // image held them or it decodes them.
            narrows: loads,
            // A surface followed decodes all of it, after which its image
            // holds the planes.
            decodes_whole: surface.is_some(),
            // A load either reuses a current image and mirror or decodes
            // them both first. Other passes write what they encode and
            // refresh the mirror. Over unified memory the
            // planes lie in the memory the mirror does: comparing reads
            // as much as the writes it saves, and keeping it writes more,
            // so no mirror is kept and encodes write the planes.
            // A device copy holds what the planes do, whatever this texture
            // last wrote: its encodes compare with it instead.
            mirror: match surface {
                _ if kept.copy.is_some() => TexelArguments::MIRROR_COPY,
                _ if self.capabilities.has_unified_memory => 0,
                Some(_) if loads => TexelArguments::MIRROR_COMPARE,
                Some(_) => TexelArguments::MIRROR_WRITE,
                None => 0,
            },
            // A pass that loads keeps the planes where it does not draw:
            // its fragments mark the tiles they reach.
            stamp: if surface.is_some() && loads {
                next_stamp()
            } else {
                0
            },
            refreshes: self.plane_refreshes(id),
            copy: kept.copy,
            copy_rows: self.device_copy_rows(id),
            copy_stale: kept.copy.is_some() && surface.is_none(),
            surface: Some(PlaneAttachment {
                texture: id,
                note: surface,
                whole: extent == size,
            }),
        }))
    }

    /// The most distinct extended-range pass traces a boot keeps: enough to
    /// name each surface and the turns its working image was reused, without
    /// letting continuous drawing fill the ring.
    const PLANE_PROBES: usize = 256;
    /// The most distinct traces a boot writes: their states change at a
    /// surface's first load and store, and the log's family budget holds
    /// about this many lines at once.
    const PLANE_PROBE_STATES: usize = 256;

    /// The extended-range pass traces taken since the last call, which the
    /// platform's log writes without its distinct-note table.
    pub(crate) fn take_plane_probes(&mut self) -> Vec<alloc::string::String> {
        core::mem::take(&mut self.resources.plane_probes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metal::{
        abi::{
            CpuCacheMode, HazardTrackingMode, LoadAction, MultisampleDepthResolveFilter,
            MultisampleStencilResolveFilter, ResourceOptions, StorageMode, StoreAction,
            StoreActionOptions, SwizzleChannels, TextureType, VisibilityResultType,
        },
        command_buffer::CommandBuffer,
        device::{
            fixture::{TestDevice, device},
            queue::{AttachmentRequest, RenderPassRequest},
        },
        pipeline::MAX_COLOR_ATTACHMENTS,
        vulkan::{ImageViewType, command::Command, object::SubresourceRange},
    };

    /// A 1280 x 800 `&b38` surface's planes as the guest sends them: color
    /// words 5120 bytes a row at 0, alpha bytes 1280 a row at 4,161,536.
    const PLANES: [PlaneLayout; 2] = [
        PlaneLayout {
            offset: 0,
            bytes_per_row: 5120,
        },
        PlaneLayout {
            offset: 4_161_536,
            bytes_per_row: 1280,
        },
    ];

    fn options(storage_mode: StorageMode) -> ResourceOptions {
        ResourceOptions {
            cpu_cache_mode: CpuCacheMode::DefaultCache,
            storage_mode,
            hazard_tracking_mode: HazardTrackingMode::Default,
        }
    }

    fn surface_texture(pixel_format: PixelFormat) -> TextureDescriptor {
        TextureDescriptor {
            texture_type: TextureType::D2,
            pixel_format,
            width: 1280,
            height: 800,
            depth: 1,
            mipmap_level_count: 1,
            sample_count: 1,
            array_length: 1,
            options: options(StorageMode::Shared),
            usage: TextureUsage::SHADER_READ | TextureUsage::RENDER_TARGET,
            swizzle: SwizzleChannels::IDENTITY,
        }
    }

    fn pass(texture: TextureId, load_action: LoadAction) -> RenderPassRequest {
        reported(texture, load_action, None)
    }

    /// A pass on `texture` whose guest reported its `surface` and seed.
    fn reported(
        texture: TextureId,
        load_action: LoadAction,
        surface: Option<(u32, u32)>,
    ) -> RenderPassRequest {
        let mut colors = [None; MAX_COLOR_ATTACHMENTS];
        colors[0] = Some(AttachmentRequest {
            texture,
            level: 0,
            slice: 0,
            depth_plane: 0,
            resolve: None,
            load_action,
            store_action: StoreAction::Store,
            store_action_options: StoreActionOptions::EMPTY,
            clear: [2.0, 0.5, -1.0, 0.25],
            surface,
        });
        RenderPassRequest {
            color_attachments: colors,
            depth_attachment: None,
            depth_resolve_filter: MultisampleDepthResolveFilter::Sample0,
            stencil_attachment: None,
            stencil_resolve_filter: MultisampleStencilResolveFilter::Sample0,
            visibility_result_buffer: None,
            visibility_result_type: VisibilityResultType::Reset,
            render_target_array_length: 0,
            render_target_width: 0,
            render_target_height: 0,
            default_raster_sample_count: 0,
            tile_memory: Default::default(),
            sample_positions: Vec::new(),
            rasterization_rate_map: false,
            counter_samples: Vec::new(),
        }
    }

    /// An IOSurface's extended-range texture samples its two planes, which
    /// a pass that loads decodes into its working image first and a pass
    /// that stores encodes into after; another texture of the format holds
    /// its half floats, which a pass's end holds to the codes'.
    #[test]
    fn surface_textures_render_through_their_planes() {
        let mut device = device();
        let buffer = device
            .new_buffer(5_251_264, options(StorageMode::Shared))
            .unwrap();
        for (format, srgb) in [
            (PixelFormat::Rgb10A8_2pXr10, 0),
            (PixelFormat::Rgb10A8_2pXr10Srgb, ResourceId::XR10_SRGB),
        ] {
            let texture = device
                .new_extended_plane_texture(buffer, &surface_texture(format), PLANES)
                .unwrap();
            let id = device.texture_resource_id(texture).unwrap();
            assert_eq!(
                id.high() >> ResourceId::PLANES_SHIFT & 7,
                Planes::Full as u32
            );
            assert_eq!(
                id.high() & (ResourceId::XR10 | ResourceId::XR10_SRGB),
                ResourceId::XR10 | srgb
            );
            for (load, kernels) in [(LoadAction::Load, 2), (LoadAction::Clear, 1)] {
                let mut commands = device.new_command_buffer();
                device
                    .begin_render(&mut commands, &pass(texture, load))
                    .unwrap();
                commands.end_encoding(&mut device.resolver()).unwrap();
                device.commit(commands).unwrap();
                let segment = &device.backend().submissions.last().unwrap()[0];
                let order: Vec<_> = segment
                    .commands
                    .iter()
                    .filter_map(|command| match command {
                        Command::StoreTexels { count, .. } => Some(("decode", *count)),
                        Command::BeginRendering(_) => Some(("begin", 0)),
                        Command::EndRendering => Some(("end", 0)),
                        Command::LoadTexels { count, .. } => Some(("encode", *count)),
                        _ => None,
                    })
                    .collect();
                let texels = 1280 * 800;
                // A loading pass converts only what it drew: here nothing,
                // so its decode is empty and it encodes nothing.
                let expected: &[_] = if kernels == 2 {
                    &[("decode", 0), ("begin", 0), ("end", 0)]
                } else {
                    &[("begin", 0), ("end", 0), ("encode", texels)]
                };
                assert_eq!(order, expected, "{format:?} {load:?}");
            }
            // Blits, views and the CPU's copies are refused.
            assert!(device.texture_image(texture).is_err());
            device.destroy_texture(texture).unwrap();
        }
        // A texture of its own holds half floats: a pass's end holds them.
        let mut own = surface_texture(PixelFormat::Rgb10A8_2pXr10);
        own.options = options(StorageMode::Private);
        let texture = device.new_texture(&own).unwrap();
        let mut commands = device.new_command_buffer();
        device
            .begin_render(&mut commands, &pass(texture, LoadAction::Load))
            .unwrap();
        commands.end_encoding(&mut device.resolver()).unwrap();
        device.commit(commands).unwrap();
        let segment = &device.backend().submissions.last().unwrap()[0];
        let kernels: Vec<_> = segment
            .commands
            .iter()
            .filter_map(|command| match command {
                Command::StoreTexels { .. } => Some(false),
                Command::LoadTexels { .. } => Some(true),
                _ => None,
            })
            .collect();
        assert_eq!(kernels, [true]);
    }

    /// The conversions an empty pass of `request` runs, in order: a decode
    /// of all the planes, or an encode of all of them.
    fn encoded_pass(device: &mut TestDevice, request: &RenderPassRequest) -> CommandBuffer {
        let mut commands = device.new_command_buffer();
        device.begin_render(&mut commands, request).unwrap();
        commands.end_encoding(&mut device.resolver()).unwrap();
        commands
    }

    fn conversions(device: &mut TestDevice, request: &RenderPassRequest) -> Vec<&'static str> {
        let commands = encoded_pass(device, request);
        device.commit(commands).unwrap();
        let segment = &device.backend().submissions.last().unwrap()[0];
        segment
            .commands
            .iter()
            .filter_map(|command| match command {
                Command::StoreTexels { count, .. } => Some(if *count == 1280 * 800 {
                    "decode"
                } else {
                    "part"
                }),
                Command::LoadTexels { count, .. } => Some(if *count == 1280 * 800 {
                    "encode"
                } else {
                    "part"
                }),
                _ => None,
            })
            .collect()
    }

    /// The working image is what passes render: a pass that loads decodes
    /// the planes only when they changed under it, as the CPU's writes
    /// change the surface's seed and another texture's stored passes its
    /// generation; a pass that stores encodes what it drew. Unreported
    /// surfaces decode every time.
    #[test]
    fn passes_decode_only_planes_that_changed_under_their_image() {
        let mut device = device();
        let buffer = device
            .new_buffer(5_251_264, options(StorageMode::Shared))
            .unwrap();
        let format = PixelFormat::Rgb10A8_2pXr10;
        let first = device
            .new_extended_plane_texture(buffer, &surface_texture(format), PLANES)
            .unwrap();
        let load = |texture, seed| reported(texture, LoadAction::Load, Some((7, seed)));
        // Its first pass decodes all of the planes; the next, which draws
        // nothing, converts nothing.
        assert_eq!(conversions(&mut device, &load(first, 1)), ["decode"]);
        assert!(conversions(&mut device, &load(first, 1)).is_empty());
        // The CPU wrote the surface.
        assert_eq!(conversions(&mut device, &load(first, 2)), ["decode"]);
        assert!(conversions(&mut device, &load(first, 2)).is_empty());
        // A pass that clears all of it encodes all of it, which its image
        // then holds.
        let clear = reported(first, LoadAction::Clear, Some((7, 2)));
        assert_eq!(conversions(&mut device, &clear), ["encode"]);
        assert!(conversions(&mut device, &load(first, 2)).is_empty());
        // An empty load on another texture does not change the rows. A
        // clear that writes them invalidates the first texture's image.
        let second = device
            .new_extended_plane_texture(buffer, &surface_texture(format), PLANES)
            .unwrap();
        assert_eq!(conversions(&mut device, &load(second, 2)), ["decode"]);
        assert!(conversions(&mut device, &load(second, 2)).is_empty());
        assert!(conversions(&mut device, &load(first, 2)).is_empty());
        let clear = reported(second, LoadAction::Clear, Some((7, 2)));
        assert_eq!(conversions(&mut device, &clear), ["encode"]);
        assert_eq!(conversions(&mut device, &load(first, 2)), ["decode"]);
        assert!(conversions(&mut device, &load(first, 2)).is_empty());
        // A pass that does not store leaves its image apart from the planes.
        let mut kept = load(first, 2);
        kept.color_attachments[0].as_mut().unwrap().store_action = StoreAction::DontCare;
        assert!(conversions(&mut device, &kept).is_empty());
        assert_eq!(conversions(&mut device, &load(first, 2)), ["decode"]);
        // Without a report, a store can write the planes under any image.
        assert_eq!(
            conversions(&mut device, &pass(second, LoadAction::Clear)),
            ["encode"]
        );
        assert_eq!(conversions(&mut device, &load(first, 2)), ["decode"]);
        device.destroy_texture(second).unwrap();
        device.destroy_texture(first).unwrap();
        assert!(device.resources.extended_generations.is_empty());
    }

    /// A command buffer dropped after planning a pass (its replay answered
    /// Pending while a pipeline compiles, or discarded on a fault) changes
    /// no texture's planes: the replay made again decodes what it needs.
    /// Found by the GPU audit (`audit_abandoned_replay_skips_needed_decode`).
    #[test]
    fn abandoned_replays_leave_the_planes_state_alone() {
        let mut device = device();
        let buffer = device
            .new_buffer(5_251_264, options(StorageMode::Shared))
            .unwrap();
        let format = PixelFormat::Rgb10A8_2pXr10;
        let first = device
            .new_extended_plane_texture(buffer, &surface_texture(format), PLANES)
            .unwrap();
        let load = |seed| reported(first, LoadAction::Load, Some((7, seed)));
        let abandon = |device: &mut crate::metal::device::fixture::TestDevice,
                       request: &RenderPassRequest| {
            let mut commands = device.new_command_buffer();
            device.begin_render(&mut commands, request).unwrap();
            commands.end_encoding(&mut device.resolver()).unwrap();
            device.discard(commands);
        };
        // The first pass, planned and dropped, then made again; a dropped
        // command buffer is the same as one never committed.
        abandon(&mut device, &load(1));
        assert_eq!(conversions(&mut device, &load(1)), ["decode"]);
        assert!(conversions(&mut device, &load(1)).is_empty());
        // A CPU write, its replay dropped, then made again.
        abandon(&mut device, &load(2));
        assert_eq!(conversions(&mut device, &load(2)), ["decode"]);
        // Two passes in one command buffer: the second sees the first's
        // decode, and the commit keeps it.
        let mut commands = device.new_command_buffer();
        for _ in 0..2 {
            device.begin_render(&mut commands, &load(3)).unwrap();
            commands.end_encoding(&mut device.resolver()).unwrap();
        }
        device.commit(commands).unwrap();
        let decodes = device.backend().submissions.last().unwrap()[0]
            .commands
            .iter()
            .filter(|command| matches!(command, Command::StoreTexels { count, .. } if *count == 1280 * 800))
            .count();
        assert_eq!(decodes, 1);
        assert!(conversions(&mut device, &load(3)).is_empty());
        // Surfaces no texture follows keep no generation.
        assert_eq!(
            conversions(
                &mut device,
                &reported(first, LoadAction::Clear, Some((7, 3)))
            ),
            ["encode"]
        );
        let second = device
            .new_extended_plane_texture(buffer, &surface_texture(format), PLANES)
            .unwrap();
        for surface in 100..110 {
            conversions(
                &mut device,
                &reported(second, LoadAction::Clear, Some((surface, 1))),
            );
        }
        assert_eq!(
            device
                .resources
                .extended_generations
                .keys()
                .copied()
                .collect::<Vec<_>>(),
            [7, 109]
        );
        device.destroy_texture(second).unwrap();
        device.destroy_texture(first).unwrap();
        assert!(device.resources.extended_generations.is_empty());
    }

    #[test]
    fn a_held_xr10_store_does_not_make_a_working_image_current() {
        let mut device = device();
        let buffer = device
            .new_buffer(5_251_264, options(StorageMode::Shared))
            .unwrap();
        let format = PixelFormat::Rgb10A8_2pXr10;
        let texture = device
            .new_extended_plane_texture(buffer, &surface_texture(format), PLANES)
            .unwrap();
        let surface = Some((7, 1));
        let event = device.new_event().unwrap();
        let semaphore = device.event_semaphore(event).unwrap();
        let mut waiting = device.new_command_buffer();
        waiting
            .encode_wait_for_event(&mut device.resolver(), semaphore, 1)
            .unwrap();
        device
            .begin_render(&mut waiting, &reported(texture, LoadAction::Clear, surface))
            .unwrap();
        waiting.end_encoding(&mut device.resolver()).unwrap();
        device.commit_on(1, 1, waiting).unwrap();
        assert!(device.holds());

        // Another queue can load the planes before the clear runs.
        let load = reported(texture, LoadAction::Load, surface);
        assert_eq!(conversions(&mut device, &load), ["decode"]);
        device.set_signaled_value(event, 1).unwrap();
        assert!(conversions(&mut device, &load).is_empty());
    }

    #[test]
    fn a_held_xr10_load_refreshes_and_decodes_after_an_alias_store() {
        let mut device = device();
        let buffer = device
            .new_buffer(5_251_264, options(StorageMode::Shared))
            .unwrap();
        let desc = surface_texture(PixelFormat::Rgb10A8_2pXr10);
        let first = device
            .new_extended_plane_texture(buffer, &desc, PLANES)
            .unwrap();
        let alias = device
            .new_extended_plane_texture(buffer, &desc, PLANES)
            .unwrap();
        let surface = Some((7, 1));
        let load = reported(first, LoadAction::Load, surface);
        let clear = |texture| reported(texture, LoadAction::Clear, surface);
        assert_eq!(conversions(&mut device, &clear(first)), ["encode"]);

        // Submit a first segment, so the loading segment resumes without
        // the command buffer's opening uploads.
        let event = device.new_event().unwrap();
        let wait = device.event_semaphore(event).unwrap();
        let mut reader = encoded_pass(&mut device, &load);
        reader
            .encode_wait_for_event(&mut device.resolver(), wait, 1)
            .unwrap();
        device.begin_render(&mut reader, &load).unwrap();
        reader.end_encoding(&mut device.resolver()).unwrap();
        device.commit_on(1, 1, reader).unwrap();

        // The alias writes before the held load, but its final alias
        // refreshes are themselves held. The load must not read an old copy.
        let tail = device.new_event().unwrap();
        let mut writer = encoded_pass(&mut device, &clear(alias));
        let wait_tail = device.event_semaphore(tail).unwrap();
        writer
            .encode_wait_for_event(&mut device.resolver(), wait_tail, 1)
            .unwrap();
        writer.surfaces.push(SurfaceNote {
            texture: Some(alias),
            surface: 7,
            seed: 1,
        });
        device.commit_on(1, 2, writer).unwrap();
        assert!(!device.device_copy_holds_rows(first));
        assert!(device.device_copy_holds_rows(alias));

        device.set_signaled_value(event, 1).unwrap();
        let commands = &device.backend().submissions.last().unwrap()[0].commands;
        let order: Vec<_> = commands
            .iter()
            .filter_map(|command| match command {
                Command::CopyBufferToImage { .. } => Some("refresh"),
                Command::StoreTexels { .. } => Some("decode"),
                Command::BeginRendering(_) => Some("load"),
                _ => None,
            })
            .collect();
        assert_eq!(order, ["refresh", "refresh", "decode", "load"]);
        device.set_signaled_value(tail, 1).unwrap();
        assert!(conversions(&mut device, &load).is_empty());
    }

    #[test]
    fn a_refused_xr10_store_does_not_make_a_working_image_current() {
        let mut device = device();
        let buffer = device
            .new_buffer(5_251_264, options(StorageMode::Shared))
            .unwrap();
        let desc = surface_texture(PixelFormat::Rgb10A8_2pXr10);
        let texture = device
            .new_extended_plane_texture(buffer, &desc, PLANES)
            .unwrap();
        let surface = Some((7, 1));
        let clear = reported(texture, LoadAction::Clear, surface);
        let load = reported(texture, LoadAction::Load, surface);

        let commands = encoded_pass(&mut device, &clear);
        device.backend().submit_error = Some(Error::OutOfMemory);
        assert_eq!(device.commit(commands), Err(Error::OutOfMemory));
        assert_eq!(conversions(&mut device, &load), ["decode"]);
        assert!(conversions(&mut device, &load).is_empty());
    }

    #[test]
    fn a_store_in_an_accepted_xr10_prefix_survives_refusal_of_its_tail() {
        let mut device = device();
        let buffer = device
            .new_buffer(5_251_264, options(StorageMode::Shared))
            .unwrap();
        let desc = surface_texture(PixelFormat::Rgb10A8_2pXr10);
        let texture = device
            .new_extended_plane_texture(buffer, &desc, PLANES)
            .unwrap();
        let surface = Some((7, 1));
        let clear = reported(texture, LoadAction::Clear, surface);
        let load = reported(texture, LoadAction::Load, surface);

        let mut commands = encoded_pass(&mut device, &clear);
        let event = device.new_event().unwrap();
        let wait = device.event_semaphore(event).unwrap();
        commands
            .encode_wait_for_event(&mut device.resolver(), wait, 1)
            .unwrap();
        let serial = device.commit_on(1, 1, commands).unwrap();
        assert!(conversions(&mut device, &load).is_empty());

        device.backend().submit_error = Some(Error::OutOfMemory);
        assert_eq!(device.set_signaled_value(event, 1), Err(Error::OutOfMemory));
        assert_eq!(
            device.take_submit_failure(1, serial),
            Some(Error::OutOfMemory)
        );
        assert!(device.device_copy_holds_rows(texture));
        assert!(conversions(&mut device, &load).is_empty());
    }

    #[test]
    fn a_ready_xr10_segment_refills_after_a_possibly_refused_prefix() {
        let mut device = device();
        device.backend().background_refusals = true;
        let buffer = device
            .new_buffer(5_251_264, options(StorageMode::Shared))
            .unwrap();
        let texture = device
            .new_extended_plane_texture(
                buffer,
                &surface_texture(PixelFormat::Rgb10A8_2pXr10),
                PLANES,
            )
            .unwrap();
        let event = device.new_event().unwrap();
        let wait = device.event_semaphore(event).unwrap();
        device.set_signaled_value(event, 1).unwrap();

        let surface = Some((7, 1));
        let mut commands =
            encoded_pass(&mut device, &reported(texture, LoadAction::Clear, surface));
        commands
            .encode_wait_for_event(&mut device.resolver(), wait, 1)
            .unwrap();
        device
            .begin_render(&mut commands, &reported(texture, LoadAction::Load, surface))
            .unwrap();
        commands.end_encoding(&mut device.resolver()).unwrap();
        commands.surfaces.push(SurfaceNote {
            texture: Some(texture),
            surface: 7,
            seed: 1,
        });

        device.backend().refuse_next = Some(Error::OutOfMemory);
        let serial = device.commit(commands).unwrap();
        let submissions = &device.backend().submissions;
        assert_eq!(submissions.len(), 2);
        let commands = &submissions[1][0].commands;
        let order: Vec<_> = commands
            .iter()
            .filter_map(|command| match command {
                Command::CopyBufferToImage { .. } => Some("refresh"),
                Command::StoreTexels { .. } => Some("decode"),
                Command::BeginRendering(_) => Some("load"),
                _ => None,
            })
            .collect();
        assert_eq!(order, ["refresh", "refresh", "decode", "load"]);
        device.backend().finish();
        device.poll().unwrap();
        assert_eq!(
            device.take_submit_failure(0, serial),
            Some(Error::OutOfMemory)
        );
    }

    #[test]
    fn a_background_refusal_does_not_leave_an_xr10_image_current() {
        for read_while_pending in [false, true] {
            let mut device = device();
            device.backend().background_refusals = true;
            let buffer = device
                .new_buffer(5_251_264, options(StorageMode::Shared))
                .unwrap();
            let desc = surface_texture(PixelFormat::Rgb10A8_2pXr10);
            let texture = device
                .new_extended_plane_texture(buffer, &desc, PLANES)
                .unwrap();
            let surface = Some((7, 1));
            let clear = reported(texture, LoadAction::Clear, surface);
            let load = reported(texture, LoadAction::Load, surface);

            let commands = encoded_pass(&mut device, &clear);
            device.backend().refuse_next = Some(Error::OutOfMemory);
            let serial = device.commit(commands).unwrap();
            assert_eq!(device.surface_copy(7, [0, 0, 1280, 800]), None);
            if read_while_pending {
                assert_eq!(conversions(&mut device, &load), ["decode"]);
            }
            device.backend().finish();
            device.poll().unwrap();
            assert_eq!(
                device.take_submit_failure(0, serial),
                Some(Error::OutOfMemory)
            );
            if !read_while_pending {
                assert_eq!(conversions(&mut device, &load), ["decode"]);
                device.backend().finish();
                device.poll().unwrap();
            }
            assert!(conversions(&mut device, &load).is_empty());
        }
    }

    /// A followed surface's working image with no device copy mirrors its
    /// planes in a second layer: a loading pass uses the mirror the decode
    /// established. A clear writes all its codes and resets the mirror.
    #[test]
    fn a_loading_pass_compares_with_the_mirror() {
        let mut device = device();
        let buffer = device
            .new_buffer(5_251_264, options(StorageMode::Shared))
            .unwrap();
        // With no device memory for a device copy, which compares in the
        // mirror's place.
        device.backend().memory_limit = Some(0);
        let texture = device
            .new_extended_plane_texture(
                buffer,
                &surface_texture(PixelFormat::Rgb10A8_2pXr10),
                PLANES,
            )
            .unwrap();
        device.backend().memory_limit = None;
        let view = AttachmentView {
            texture: (),
            view_type: ImageViewType::D2,
            range: SubresourceRange {
                aspects: ImageAspects::COLOR,
                base_mip_level: 0,
                level_count: 1,
                base_array_layer: 0,
                layer_count: 1,
            },
        };
        let mut stamps = Vec::new();
        let mut plan = |loads, surface| {
            let actions = PlaneActions {
                loads,
                stores: true,
                surface,
            };
            let planes = device
                .extended_pass_planes(texture, view, [1280, 800], actions)
                .unwrap()
                .unwrap();
            stamps.push(planes.stamp);
            (planes.loads, planes.mirror)
        };
        let (write, compare) = (TexelArguments::MIRROR_WRITE, TexelArguments::MIRROR_COMPARE);
        assert_eq!(plan(true, Some((7, 1))), (true, compare));
        assert_eq!(plan(false, Some((7, 1))), (false, write));
        assert_eq!(plan(false, Some((7, 2))), (false, write));
        assert_eq!(plan(true, Some((7, 2))), (true, compare));
        // Unreported surfaces keep no mirror.
        assert_eq!(plan(true, None), (true, 0));
        // Passes that load a followed surface, decoding it or not, mark
        // their tiles with stamps of their own; clears and unreported
        // surfaces mark none.
        assert_eq!(
            stamps.iter().map(|&stamp| stamp != 0).collect::<Vec<_>>(),
            [true, false, false, true, false]
        );
        assert_ne!(stamps[0], stamps[3]);
        // The working image has the mirror's layer.
        let working = device.extended_working(texture, view).unwrap();
        assert_eq!(working.layers, 1);
        device.destroy_texture(texture).unwrap();
    }

    /// On a GPU of its own memory, a rendered surface texture keeps a
    /// device copy of its planes: its images lie in device memory the
    /// texture keeps, laid out as the GPU's linear images take them, and are
    /// what shaders sample; its passes compare with the copy and write it
    /// with the planes. A pass after another texture over
    /// the same surface stored it in the same command buffer refreshes the
    /// copy first. A texture only sampled, and any over unified memory,
    /// keeps none; the former's uses are counted for the profile.
    #[test]
    fn rendered_surfaces_keep_a_device_copy_their_shaders_sample() {
        let mut device = device();
        let buffer = device
            .new_buffer(5_251_264, options(StorageMode::Shared))
            .unwrap();
        let rendered = surface_texture(PixelFormat::Rgb10A8_2pXr10);
        let texture = device
            .new_extended_plane_texture(buffer, &rendered, PLANES)
            .unwrap();
        let copy = device.resources.extended_planes[&texture.0].copy.unwrap();
        let memory = device.resources.textures.get(texture.0).unwrap();
        let address = memory.plane_memory.as_ref().unwrap().address;
        // 1280 codes words and alpha bytes a row fit 256-byte linear rows.
        let alpha_offset = (1280 * 4 * 800_u64).next_multiple_of(256);
        assert_eq!(
            copy,
            PlaneCopy {
                color: address,
                color_bytes_per_row: 1280 * 4,
                alpha: address + alpha_offset,
                alpha_bytes_per_row: 1280,
            }
        );
        let refreshes = device.device_copy_rows(texture);
        let images = [memory.image, memory.second_plane];
        assert_eq!(refreshes.map(|copy| copy.map(|copy| copy.image)), images);
        // Each refresh reads its plane's rows where the guest lays them.
        assert_eq!(
            refreshes.map(|copy| copy.map(|copy| copy.region.buffer_offset)),
            [Some(0), Some(PLANES[1].offset)]
        );
        assert_eq!(device.plane_refreshes(texture), [None; 2]);
        let view = AttachmentView {
            texture: (),
            view_type: ImageViewType::D2,
            range: SubresourceRange {
                aspects: ImageAspects::COLOR,
                base_mip_level: 0,
                level_count: 1,
                base_array_layer: 0,
                layer_count: 1,
            },
        };
        let extent = [1280, 800];
        let actions = |loads| PlaneActions {
            loads,
            stores: true,
            surface: Some((7, 1)),
        };
        for loads in [true, false] {
            let planes = device
                .extended_pass_planes(texture, view, extent, actions(loads))
                .unwrap()
                .unwrap();
            assert_eq!(planes.mirror, TexelArguments::MIRROR_COPY);
            assert_eq!(planes.copy, Some(copy));
            assert_eq!((planes.copy_rows, planes.copy_stale), (refreshes, false));
            assert_eq!(planes.refreshes, [None; 2]);
        }
        // Another texture over the surface stores it: the first one's copy
        // is refreshed before its next pass, once.
        let other = device
            .new_extended_plane_texture(buffer, &rendered, PLANES)
            .unwrap();
        let mut commands = device.new_command_buffer();
        for (id, load) in [
            (other, LoadAction::Clear),
            (texture, LoadAction::Clear),
            (texture, LoadAction::Load),
        ] {
            let request = reported(id, load, Some((7, 1)));
            device.begin_render(&mut commands, &request).unwrap();
            commands.end_encoding(&mut device.resolver()).unwrap();
        }
        device.commit(commands).unwrap();
        let commands = &device.backend().submissions.last().unwrap()[0].commands;
        let copies = commands.iter().skip_while(|command| !matches!(command, Command::EndRendering)).filter(|command| {
            matches!(command, Command::CopyBufferToImage { dst, .. } if images.contains(&Some(*dst)))
        });
        assert_eq!(copies.count(), 2);
        // Only sampled, or over unified memory: no copy.
        let sampled = TextureDescriptor {
            usage: TextureUsage::SHADER_READ,
            ..rendered
        };
        let read = device
            .new_extended_plane_texture(buffer, &sampled, PLANES)
            .unwrap();
        assert!(device.resources.extended_planes[&read.0].copy.is_none());
        // Its reported uses sample the planes in guest RAM, which the
        // profile counts; a buffer's or a copied texture's do not.
        let note = |texture| crate::metal::device::resources::SurfaceNote {
            texture,
            surface: 7,
            seed: 1,
        };
        let uses = [note(Some(read)), note(Some(texture)), note(None)];
        assert_eq!(device.planes_in_place(&uses), 1);
        device.capabilities.has_unified_memory = true;
        let unified = device
            .new_extended_plane_texture(buffer, &rendered, PLANES)
            .unwrap();
        assert!(device.resources.extended_planes[&unified.0].copy.is_none());
        assert_eq!(device.planes_in_place(&uses), 0, "in place by design");
        for texture in [texture, other, read, unified] {
            device.destroy_texture(texture).unwrap();
        }
    }

    /// The display finds a surface's device copy by its IOSurface ID once
    /// a reported pass rendered it, while the copy holds the rows: not
    /// before, nor for a source past the texture. Another texture over the
    /// surface that writes it refreshes the copy at its command buffer's
    /// end, which then holds the rows again.
    #[test]
    fn the_display_finds_a_rendered_surfaces_device_copy_while_it_holds_the_rows() {
        let mut device = device();
        let buffer = device
            .new_buffer(5_251_264, options(StorageMode::Shared))
            .unwrap();
        let rendered = surface_texture(PixelFormat::Rgb10A8_2pXr10);
        let texture = device
            .new_extended_plane_texture(buffer, &rendered, PLANES)
            .unwrap();
        let copy = device.resources.extended_planes[&texture.0].copy;
        let whole = [0, 0, 1280, 800];
        assert_eq!(device.surface_copy(7, whole), None);
        let note = |texture| crate::metal::device::resources::SurfaceNote {
            texture: Some(texture),
            surface: 7,
            seed: 1,
        };
        let render = |device: &mut crate::metal::device::fixture::TestDevice, texture| {
            let mut commands = device.new_command_buffer();
            device
                .begin_render(
                    &mut commands,
                    &reported(texture, LoadAction::Load, Some((7, 1))),
                )
                .unwrap();
            commands.end_encoding(&mut device.resolver()).unwrap();
            commands.surfaces.push(note(texture));
            device.commit(commands).unwrap();
        };
        render(&mut device, texture);
        assert_eq!(device.surface_copy(7, whole), copy);
        assert_eq!(device.surface_copy(8, whole), None);
        assert_eq!(device.surface_copy(7, [1, 0, 1280, 800]), None);
        // Another texture over the surface without a copy of its own.
        let sampled = TextureDescriptor {
            usage: TextureUsage::SHADER_READ,
            ..rendered
        };
        let other = device
            .new_extended_plane_texture(buffer, &sampled, PLANES)
            .unwrap();
        let mut commands = device.new_command_buffer();
        commands.surfaces.push(note(other));
        commands.written.push(other);
        device.commit(commands).unwrap();
        let refreshed = device
            .backend()
            .submissions
            .last()
            .unwrap()
            .iter()
            .flat_map(|segment| segment.commands.iter())
            .filter(|command| matches!(command, Command::CopyBufferToImage { .. }))
            .count();
        assert_eq!(refreshed, 2, "both planes' copies, after the write");
        assert_eq!(device.surface_copy(7, whole), copy);
        for texture in [texture, other] {
            device.destroy_texture(texture).unwrap();
        }
    }

    /// Over unified memory an encode writes the planes in place, every
    /// texel it encodes, with no mirror to compare or keep and no device
    /// copy: either would move more bytes through the same memory than the
    /// planes' writes they save.
    #[test]
    fn unified_memory_encodes_write_the_planes_with_no_mirror_or_staging() {
        let mut device = device();
        device.capabilities.has_unified_memory = true;
        let buffer = device
            .new_buffer(5_251_264, options(StorageMode::Shared))
            .unwrap();
        let texture = device
            .new_extended_plane_texture(
                buffer,
                &surface_texture(PixelFormat::Rgb10A8_2pXr10),
                PLANES,
            )
            .unwrap();
        let view = AttachmentView {
            texture: (),
            view_type: ImageViewType::D2,
            range: SubresourceRange {
                aspects: ImageAspects::COLOR,
                base_mip_level: 0,
                level_count: 1,
                base_array_layer: 0,
                layer_count: 1,
            },
        };
        let extent = [1280, 800];
        for (loads, seed) in [(true, 1), (false, 1), (true, 1), (false, 2)] {
            let actions = PlaneActions {
                loads,
                stores: true,
                surface: Some((7, seed)),
            };
            let planes = device
                .extended_pass_planes(texture, view, extent, actions)
                .unwrap()
                .unwrap();
            assert_eq!(planes.mirror, 0);
            assert!(planes.copy.is_none());
        }
        // The same texture, made with no device copy, on a device of its
        // own memory compares with the mirror.
        device.capabilities.has_unified_memory = false;
        let actions = PlaneActions {
            loads: true,
            stores: true,
            surface: Some((7, 2)),
        };
        let planes = device
            .extended_pass_planes(texture, view, extent, actions)
            .unwrap()
            .unwrap();
        assert_eq!(planes.mirror, TexelArguments::MIRROR_COMPARE);
        assert!(planes.copy.is_none());
        device.destroy_texture(texture).unwrap();
    }

    /// An encode of a large area converts what it drew into the planes'
    /// device copy alone, and copies move it into the planes' rows, the
    /// codes' and alpha's, after a barrier. Without device memory for a
    /// copy, which is reported once, the texture keeps none: its shaders
    /// sample the rows and its encodes write them in place.
    #[test]
    fn large_encodes_write_the_device_copy_and_copy_it_into_the_rows() {
        let mut device = device();
        let buffer = device
            .new_buffer(5_251_264, options(StorageMode::Shared))
            .unwrap();
        let rows = device.resources.buffers.get(buffer.0).unwrap().buffer;
        let texture = device
            .new_extended_plane_texture(
                buffer,
                &surface_texture(PixelFormat::Rgb10A8_2pXr10),
                PLANES,
            )
            .unwrap();
        let (color, alpha) = {
            let object = device.resources.textures.get(texture.0).unwrap();
            (object.image.unwrap(), object.second_plane.unwrap())
        };
        let clear = reported(texture, LoadAction::Clear, Some((7, 1)));
        let encode = |device: &mut crate::metal::device::fixture::TestDevice| {
            let mut commands = device.new_command_buffer();
            device.begin_render(&mut commands, &clear).unwrap();
            commands.end_encoding(&mut device.resolver()).unwrap();
            device.commit(commands).unwrap();
            let segment = &device.backend().submissions.last().unwrap()[0];
            let at = segment
                .commands
                .iter()
                .position(|command| matches!(command, Command::LoadTexels { .. }))
                .expect("the pass encodes");
            segment.commands[at + 1..]
                .iter()
                .filter_map(|command| match command {
                    Command::Barrier(barrier) => Some(Err(barrier.dst_stages)),
                    Command::CopyImageToBuffer { src, dst, region } => Some(Ok((
                        *src,
                        *dst,
                        region.buffer_offset,
                        region.buffer_row_length,
                        region.offset,
                        region.extent,
                    ))),
                    _ => None,
                })
                .take(3)
                .collect::<Vec<_>>()
        };
        let copies = encode(&mut device);
        assert_eq!(
            copies,
            [
                Err(crate::metal::vulkan::PipelineStages::ALL_TRANSFER),
                Ok((color, rows, 0, 1280, [0, 0, 0], [1280, 800, 1])),
                Ok((
                    alpha,
                    rows,
                    PLANES[1].offset,
                    1280,
                    [0, 0, 0],
                    [1280, 800, 1]
                )),
            ]
        );
        assert_eq!(encode(&mut device), copies);
        device.destroy_texture(texture).unwrap();
        // Without device memory for a copy.
        while device.take_unsupported().is_some() {}
        device.backend().memory_limit = Some(0);
        let texture = device
            .new_extended_plane_texture(
                buffer,
                &surface_texture(PixelFormat::Rgb10A8_2pXr10),
                PLANES,
            )
            .unwrap();
        device.backend().memory_limit = None;
        assert!(device.resources.extended_planes[&texture.0].copy.is_none());
        assert!(
            device
                .take_unsupported()
                .is_some_and(|what| what.starts_with("device copies"))
        );
        device.destroy_texture(texture).unwrap();
    }

    /// Destroying a two-plane IOSurface texture frees its two sampled
    /// descriptors and its working image's storage descriptor, and nothing
    /// its plane flags would name as a storage index (`XR10`, `XR10_SRGB`
    /// sit in those bits): the counts return to where they were, where the
    /// flags were released as a storage run that was never allocated.
    #[test]
    fn destroyed_surface_textures_free_only_their_descriptors() {
        let mut device = device();
        let buffer = device
            .new_buffer(5_251_264, options(StorageMode::Shared))
            .unwrap();
        let in_use = |device: &crate::metal::device::fixture::TestDevice| {
            [HeapArray::SampledImages, HeapArray::StorageImages]
                .map(|array| device.descriptors.in_use(array))
        };
        let before = in_use(&device);
        for format in [PixelFormat::Rgb10A8_2pXr10, PixelFormat::Rgb10A8_2pXr10Srgb] {
            let texture = device
                .new_extended_plane_texture(buffer, &surface_texture(format), PLANES)
                .unwrap();
            let mut commands = device.new_command_buffer();
            device
                .begin_render(&mut commands, &pass(texture, LoadAction::Clear))
                .unwrap();
            commands.end_encoding(&mut device.resolver()).unwrap();
            device.commit(commands).unwrap();
            device.destroy_texture(texture).unwrap();
            let (timeline, serial) = (device.timeline, device.submitted_serial());
            device.backend().complete(timeline, serial);
            device.poll().unwrap();
            assert_eq!(in_use(&device), before, "{format:?}");
        }
    }

    #[test]
    fn only_the_two_plane_formats_have_extended_planes() {
        assert!(extended(PixelFormat::Rgb10A8_2pXr10));
        assert!(extended(PixelFormat::Rgb10A8_2pXr10Srgb));
        assert!(!extended(PixelFormat::Bgr10Xr));
        assert!(!extended(PixelFormat::Bgra8Unorm));
        assert_eq!(
            PixelFormat::Rgb10A8_2pXr10.extended_planes(),
            Some([PixelFormat::Rgb10A2Unorm, PixelFormat::R8Unorm])
        );
        assert_eq!(
            resource::vulkan_format(PixelFormat::Rgb10A8_2pXr10).unwrap(),
            crate::metal::vulkan::Format::R16G16B16A16Sfloat
        );
    }
}
