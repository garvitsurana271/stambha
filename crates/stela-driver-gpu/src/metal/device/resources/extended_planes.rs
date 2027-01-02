//! IOSurface textures of Apple's two-plane extended-range formats
//! (`RGB10A8_2P_XR10` and its sRGB variant), and of the opaque one-plane
//! ones (`BGR10_XR` and its sRGB variant).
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
//! [`Device::aligned_copy_commands`]): a command buffer refreshes it first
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
//!
//! A `BGR10_XR` surface ('w30r', which backs a CAMetalLayer of the format)
//! is the first plane alone ([`Device::new_extended_word_texture`]): shaders
//! take its alpha from a second view of the codes' image whose components
//! all read one. The format's own texel kernels convert its working image,
//! whose alpha stays one: they decode an opaque texel, and encode Apple's
//! word, its top two bits ones. They compare with no mirror and write one
//! address, so every encode is of all the pass drew, and where the texture
//! has a device copy goes through it.
use super::{Backing, Device, TestedCopyObject, TextureId, TextureObject};
use crate::metal::device::display::SurfaceTexture;
use crate::metal::{
    abi::TextureUsage,
    binding::{HeapArray, NULL_DESCRIPTOR, ResourceId, TexelArguments},
    capabilities::FormatCapabilities,
    command_buffer::BufferRef,
    error::{Error, Result, ensure},
    pass::{AttachmentView, ExtendedPlanes, PlaneCopy, TestedCopy},
    pixel_format::{Encoding, PixelFormat, Planes},
    resource::{self, CpuAccess, PlaneLayout, TextureDescriptor},
    shader::Compiler,
    vulkan::{
        BufferCreate, BufferUsage, ComponentSwizzle, ImageAspects, ImageCreate, ImageTiling,
        ImageType, ImageUsage, ImageViewType, MemoryProperties, SampleCounts,
        backend::BufferAllocation,
        backend::{Backend, Descriptor, Object},
        object::{
            BufferInfo, Image, ImageInfo, ImageView, ImageViewInfo, MemoryRequest, SubresourceRange,
        },
    },
};
use alloc::vec::Vec;

/// An IOSurface texture's planes and what its working image holds.
///
/// The working image is what passes render: a pass that loads decodes the
/// planes into it only when it may not hold what they do, and a pass that
/// stores encodes it into them, which the display, the CPU and shaders then
/// read. The planes change under the working image when the CPU writes the
/// surface, which changes its seed (`IOSurfaceGetSeed`, as the guest reports
/// it with each pass, [`AttachmentRequest::surface`]), or when another
/// texture over the same surface encodes into them, which counts in the
/// surface's generation. Without a report the planes are decoded every time.
///
/// [`AttachmentRequest::surface`]: crate::metal::device::queue::AttachmentRequest::surface
#[derive(Clone, Copy, Debug)]
pub(in crate::metal::device) struct PlaneState {
    color: PlaneLayout,
    /// The alpha plane; `None` for an opaque surface of one plane.
    alpha: Option<PlaneLayout>,
    /// The surface's ID and the seed its last pass reported.
    surface: Option<(u32, u32)>,
    /// The surface's generation the working image holds, as the texture's
    /// last stored pass encoded it.
    synced: Option<u64>,
    /// The planes' device copy, which shaders sample in their place.
    copy: Option<PlaneCopy>,
}

/// What a pass does with an extended-range attachment
/// ([`Device::extended_pass_planes`]).
#[derive(Clone, Copy, Debug)]
pub(in crate::metal::device) struct PlaneActions {
    /// It loads the attachment's texels.
    pub loads: bool,
    /// It stores them.
    pub stores: bool,
    /// Its store action was set before it began.
    pub settled: bool,
    /// The attachment's IOSurface ID and seed, as the guest reported them.
    pub surface: Option<(u32, u32)>,
}

/// What a command buffer's passes change of the extended-range textures'
/// [`PlaneState`]s and their surfaces' generations, which its commit applies
/// once it reaches the queue ([`Device::apply_plane_changes`]). A command
/// buffer dropped or failed (a replay answered Pending while a pipeline
/// compiles, or faulting) changes nothing, so the replay made again plans
/// its decodes from the state as it was.
#[derive(Clone, Debug, Default)]
pub struct PlaneChanges {
    /// Textures' states as the command buffer's passes leave them.
    states: Vec<(u32, PlaneState)>,
    /// Each surface whose generation the passes read: the device's
    /// generation when first read, and the stores that advance it.
    surfaces: Vec<(u32, u64, u64)>,
    /// Stores of unreported surfaces, which advance every generation.
    unreported: u64,
    /// Each surface the passes stored and the texture they stored through,
    /// whose device copies of the surface's planes the store leaves current
    /// ([`PlaneCopy`]); another texture's are refreshed before its next pass.
    writers: Vec<(u32, u32)>,
    /// Each surface a pass encoded into its device copy, the texture it
    /// encoded through, and the command buffer segment that encodes it: the
    /// writer the display takes, published only when that segment's
    /// submission completes, never while recording.
    encoded: Vec<(u32, u32, usize)>,
    /// Each stored surface's generation after its stores, the newest: the
    /// display takes an image only once a generation this new has completed,
    /// so the queue publishes these when the submission they ride on does,
    /// not at commit, which only reserved the texels.
    stored: Vec<(u32, u64)>,
    /// What its passes convert, which the commit adds to the profile's
    /// report.
    pub(crate) counts: crate::metal::device::pass_times::PlaneCounts,
}

impl PlaneChanges {
    fn state(&self, id: u32) -> Option<PlaneState> {
        self.states
            .iter()
            .find(|(known, _)| *known == id)
            .map(|&(_, state)| state)
    }

    fn set_state(&mut self, id: u32, state: PlaneState) {
        match self.states.iter_mut().find(|(known, _)| *known == id) {
            Some(slot) => slot.1 = state,
            None => self.states.push((id, state)),
        }
    }

    /// Notes that a pass encoded `surface` through texture `texture`, in the
    /// command buffer's segment `segment`: published as the surface's writer
    /// only when that segment's submission completes, so a recording
    /// discarded on the way never displaces the committed writer, and a
    /// refused suffix does not hide a prefix's completed encode. The texture
    /// id, not a copy address: a device without buffer device addresses has
    /// no address to publish.
    pub(crate) fn note_encoded(&mut self, surface: u32, texture: u32, segment: usize) {
        self.encoded.push((surface, texture, segment));
    }

    /// Takes the encoded writers so the queue can publish them when the
    /// submission they ride on completes, not at commit.
    pub(crate) fn take_encoded(&mut self) -> Vec<(u32, u32, usize)> {
        core::mem::take(&mut self.encoded)
    }

    /// Maps the segments of the encodes through `segments`, which joins
    /// segments that wait for nothing into the previous one: old index to
    /// new ([`merge_unwaited`](crate::metal::command_buffer::merge_unwaited)).
    pub(crate) fn remap_segments(&mut self, segments: &[usize]) {
        for (_, _, segment) in &mut self.encoded {
            if let Some(&mapped) = segments.get(*segment) {
                *segment = mapped;
            }
        }
    }

    /// Takes the stored surfaces' newest generations, so the queue can
    /// publish them completed when the submission they ride on completes.
    pub(crate) fn take_stored(&mut self) -> Vec<(u32, u64)> {
        core::mem::take(&mut self.stored)
    }

    /// `surface`'s generation after the passes so far, from `device`'s.
    fn generation(&mut self, surface: u32, device: u64) -> u64 {
        let at = match self
            .surfaces
            .iter()
            .position(|&(known, ..)| known == surface)
        {
            Some(at) => at,
            None => {
                self.surfaces.push((surface, device, 0));
                self.surfaces.len() - 1
            }
        };
        let (_, base, stores) = self.surfaces[at];
        base + stores + self.unreported
    }

    /// Advances `surface`'s generation by a store; answers the new one, and
    /// keeps the newest for the completed publication.
    fn store(&mut self, surface: u32, device: u64) -> u64 {
        self.generation(surface, device);
        let slot = self
            .surfaces
            .iter_mut()
            .find(|(known, ..)| *known == surface)
            .expect("the surface was just read");
        slot.2 += 1;
        let generation = slot.1 + slot.2 + self.unreported;
        match self.stored.iter_mut().find(|(known, _)| *known == surface) {
            Some(stored) => stored.1 = stored.1.max(generation),
            None => self.stored.push((surface, generation)),
        }
        generation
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
/// ([`PlaneCopy`]): the codes words, then the bytes of a surface with
/// `alpha`, each plane's rows and start aligned as the GPU's linear images
/// take them (`alignments`, [`Capabilities::linear_texture_alignments`]).
/// Answers each plane's layout and the copy's size.
///
/// [`Capabilities::linear_texture_alignments`]: crate::metal::capabilities::Capabilities::linear_texture_alignments
fn device_layout(alignments: (u64, u64), extent: [u64; 2], alpha: bool) -> ([PlaneLayout; 2], u64) {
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
    let size = if alpha {
        alpha_offset + alpha_row * height
    } else {
        color_row * height
    };
    (layouts, size)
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
        self.extended_surface_texture(buffer_id, descriptor, &formats, &planes)
    }

    /// `newTextureWithDescriptor:iosurface:plane:` of an opaque one-plane
    /// extended-range format (`BGR10_XR`, `BGR10_XR_sRGB`) on the buffer
    /// over the surface: the codes' linear image under two consecutive
    /// sampled descriptors, whose second reads ones for the alpha plane the
    /// surface has not. Usages beyond reading and rendering are reported.
    pub fn new_extended_word_texture(
        &mut self,
        buffer_id: super::super::BufferId,
        descriptor: &TextureDescriptor,
        plane: PlaneLayout,
    ) -> Result<TextureId> {
        let format = descriptor
            .pixel_format
            .extended_words()
            .ok_or(Error::Invalid("the format has no extended-range words"))?;
        self.extended_surface_texture(buffer_id, descriptor, &[format], &[plane])
    }

    /// The texture of `descriptor` over a surface's `planes`, whose images
    /// have `formats`: the codes' and, unless it is opaque, alpha's.
    fn extended_surface_texture(
        &mut self,
        buffer_id: super::super::BufferId,
        descriptor: &TextureDescriptor,
        formats: &[PixelFormat],
        planes: &[PlaneLayout],
    ) -> Result<TextureId> {
        let opaque = planes.len() == 1;
        if !descriptor.swizzle.is_identity() {
            return Err(Error::Unsupported(
                "swizzled extended-range surface textures",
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
                "extended-range surface textures' usages beyond reading and rendering",
            );
        }
        let readable = |format: PixelFormat| {
            self.capabilities
                .format(format)
                .contains(FormatCapabilities::READ | FormatCapabilities::LINEAR)
        };
        if !formats.iter().all(|&format| readable(format)) {
            return Err(Error::Unsupported(
                "extended-range surface textures on this device",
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
        let plans = formats
            .iter()
            .zip(planes)
            .map(|(&format, &layout)| plane(format, layout))
            .collect::<Result<Vec<_>>>()?;
        let device = self.device_planes(descriptor, !opaque)?;
        let mut images = Vec::with_capacity(2);
        let mut views = Vec::with_capacity(2);
        let mut copies = Vec::new();
        let created = (|| -> Result<ResourceId> {
            for (index, ((plan, &layout), &format)) in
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
                if opaque {
                    let ones = ImageViewInfo {
                        components: [ComponentSwizzle::One; 4],
                        ..info
                    };
                    views.push(self.backend.create_image_view(image, &ones)?);
                }
            }
            let first = self.descriptors.allocate_run(HeapArray::SampledImages, 2)?;
            for (written, (index, view)) in (first..).zip(&views).enumerate() {
                if let Err(error) = self
                    .backend
                    .write_descriptor(index, Descriptor::SampledImage(*view))
                {
                    self.fail_run(HeapArray::SampledImages, first, written as u32, 2);
                    return Err(self.rollback_error(error));
                }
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
                    // `destroy_cpu_copy` debits the allocation at its
                    // retirement: no manual subtraction here.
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
            // The one image twice for a surface of one plane: like a
            // two-plane texture it has two sampled descriptors, and its
            // image holds codes, which no view, blit or CPU copy converts.
            second_plane: images.last().copied(),
            plane_memory: device.map(|(allocation, ..)| allocation),
        };
        let copy = device.map(|(allocation, layouts, _)| {
            let row = |layout: PlaneLayout| layout.bytes_per_row as u32;
            PlaneCopy {
                color: allocation.address + layouts[0].offset,
                color_bytes_per_row: row(layouts[0]),
                alpha: if opaque {
                    0
                } else {
                    allocation.address + layouts[1].offset
                },
                alpha_bytes_per_row: if opaque { 0 } else { row(layouts[1]) },
            }
        });
        self.resources.buffers.get_mut(buffer_id.0)?.dependents += 1;
        let id = TextureId(self.resources.textures.insert(texture));
        self.keep_aligned_copies(id, copies);
        self.resources.extended_planes.insert(
            id.0,
            PlaneState {
                color: planes[0],
                alpha: planes.get(1).copied(),
                surface: None,
                synced: None,
                copy,
            },
        );
        Ok(id)
    }

    /// The device copy of a new extended-range IOSurface texture of
    /// `descriptor`'s planes ([`PlaneCopy`]), the second only with `alpha`:
    /// its memory, each plane's layout in it and its size. A copy is kept where the GPU's own memory
    /// is not the guest RAM the planes lie in and the texture is rendered:
    /// passes that sample it then read at the GPU's memory speed, and its
    /// encodes compare with it. `None` elsewhere, and when no device memory
    /// is left for it, which is reported once: the planes are then sampled
    /// in place.
    #[allow(clippy::type_complexity)]
    fn device_planes(
        &mut self,
        descriptor: &TextureDescriptor,
        alpha: bool,
    ) -> Result<Option<(BufferAllocation, [PlaneLayout; 2], u64)>> {
        let rendered =
            descriptor.usage.is_empty() || descriptor.usage.contains(TextureUsage::RENDER_TARGET);
        if !rendered {
            return Ok(None);
        }
        // A plane image of the copy lies at the rows' own pitch, which a
        // device without DRM format modifiers cannot carry: the backend
        // refuses an explicit linear pitch there. Sample the rows instead
        // (an aligned copy where they cannot be placed in place).
        if !self
            .backend
            .physical_device()
            .features
            .image_drm_format_modifier
        {
            return Ok(None);
        }
        // Stela: keep the copy even on a unified-memory GPU. The display's
        // two-plane surface is encoded into this copy and then moved into its
        // planes by the copy engine, which the display sees; without it the
        // direct texel writes never reached the pages the display scans.
        let (layouts, size) = device_layout(
            self.capabilities.linear_texture_alignments(),
            [descriptor.width, descriptor.height],
            alpha,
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
            device_address: true,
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
                // The planes are sampled in place instead: this attempt's
                // refusal must not ride along to a later operation's line.
                self.clear_allocation_refusal();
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
        // A destroyed writer no longer selects anything: a surviving
        // texture over the surface must not be rejected for a dead writer.
        self.encoded_writers
            .retain(|(_, texture, _)| *texture != id.0);
        self.queue.forget_writer(id.0);
        if let Some((surface, _)) = state.surface
            && !self
                .resources
                .extended_planes
                .values()
                .any(|other| other.surface.is_some_and(|(other, _)| other == surface))
        {
            self.resources.extended_generations.remove(&surface);
            // No texture follows the surface any longer: its writer
            // entry goes with the generation, not for the device's life,
            // and no completed generation survives the reset for a later
            // texture over the same ID.
            self.encoded_writers
                .retain(|(known, _, _)| *known != surface);
            self.resources.completed_generations.remove(&surface);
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

    /// Publishes completed encodes at device submission order: each
    /// surface's writer becomes the texture that encoded it at the newest
    /// order, unless work that reached the device later already published.
    /// Orders are the queue's per-submission ones, not the commit serial and
    /// not the retirement poll order.
    pub(in crate::metal::device) fn publish_encoded(&mut self, encoded: Vec<(u32, u32, u64)>) {
        for (surface, texture, order) in encoded {
            // A later commit may have moved the texture to another surface
            // and pruned this one: do not reinsert an entry for a surface
            // no live state follows.
            if !self
                .resources
                .extended_planes
                .get(&texture)
                .is_some_and(|state| state.surface.is_some_and(|(known, _)| known == surface))
            {
                continue;
            }
            match self
                .encoded_writers
                .iter_mut()
                .find(|(known, _, _)| *known == surface)
            {
                Some(slot) => {
                    if order >= slot.2 {
                        slot.1 = texture;
                        slot.2 = order;
                    }
                }
                None => self.encoded_writers.push((surface, texture, order)),
            }
        }
    }

    /// The texture that last committed an encode of `surface`: its writer
    /// as [`Self::apply_plane_changes`] published it, so a recording
    /// discarded before commit never displaces it. A texture id, valid
    /// also on devices without buffer device addresses.
    fn encoded_writer(&self, surface: u32) -> Option<u32> {
        self.encoded_writers
            .iter()
            .find(|(known, _, _)| *known == surface)
            .map(|&(_, texture, _)| texture)
    }

    /// Publishes the generations of `surface`'s stores that completed: the
    /// display takes a working image only up to the newest of them, as a
    /// generation is reserved at commit while the GPU writes its texels
    /// later, and the read-back queue runs apart from the renders.
    pub(in crate::metal::device) fn publish_stored(&mut self, stored: Vec<(u32, u64)>) {
        for (surface, generation) in stored {
            // A surface no texture follows any longer keeps none, as its
            // extended generation is dropped: a reused ID starts afresh.
            if !self
                .resources
                .extended_planes
                .values()
                .any(|state| state.surface.is_some_and(|(id, _)| id == surface))
            {
                continue;
            }
            let completed = self
                .resources
                .completed_generations
                .entry(surface)
                .or_insert(generation);
            *completed = (*completed).max(generation);
        }
    }

    /// The device copy of IOSurface `surface`'s planes as a buffer the copy
    /// engine reads, that copy's two plane layouts, the surface's height and
    /// its logical width, when the copy holds the current frame. Raw-address
    /// shader stores do not reach memory on a GPU without device addresses
    /// (Haswell), so the display takes the copy with the copy engine instead.
    pub(in crate::metal::device) fn display_copy(
        &self,
        surface: u32,
    ) -> Option<(BufferRef, u64, u32, u32, u32, u32)> {
        self.resources
            .extended_planes
            .iter()
            .filter(|(_, state)| state.surface.is_some_and(|(id, _)| id == surface))
            .find_map(|(&id, state)| {
                let texture = self.resources.textures.get(id).ok()?;
                let allocation = texture.plane_memory.as_ref()?;
                let copy = state.copy?;
                // Several textures may lie over one IOSurface: take the copy
                // the surface's last completed encode wrote, not merely a
                // current one — and none at all before the first completes.
                if self.encoded_writer(surface) != Some(id) {
                    return None;
                }
                if !self.device_copy_holds_rows(TextureId(id)) {
                    return None;
                }
                // The newest store through it must have completed too: a
                // held suffix may still write the copy the engine reads.
                let generation = self
                    .resources
                    .extended_generations
                    .get(&surface)
                    .copied()
                    .unwrap_or_default();
                let completed = self
                    .resources
                    .completed_generations
                    .get(&surface)
                    .copied()
                    .unwrap_or_default();
                if generation > completed {
                    return None;
                }
                let height = texture.descriptor.height;
                let color_offset = copy.color.checked_sub(allocation.address)?;
                let alpha_offset = copy.alpha.checked_sub(allocation.address)?;
                let color_end =
                    color_offset + u64::from(copy.color_bytes_per_row) * u64::from(height);
                let alpha_end =
                    alpha_offset + u64::from(copy.alpha_bytes_per_row) * u64::from(height);
                let size = color_end.max(alpha_end).max(1);
                let buffer = BufferRef {
                    buffer: allocation.buffer,
                    offset: 0,
                    address: allocation.address,
                    length: size,
                };
                Some((
                    buffer,
                    color_offset,
                    copy.color_bytes_per_row,
                    height as u32,
                    texture.descriptor.width as u32,
                    id,
                ))
            })
    }

    /// IOSurface IDs among the extended-range plane textures.
    pub(in crate::metal::device) fn extended_surfaces(&self) -> Vec<u32> {
        let mut surfaces = Vec::new();
        for state in self.resources.extended_planes.values() {
            if let Some((surface, _)) = state.surface {
                if !surfaces.contains(&surface) {
                    surfaces.push(surface);
                }
            }
        }
        surfaces
    }

    /// Every texture over IOSurface `surface`, the attachment views the
    /// passes made of it, its tested color copies and working images, and
    /// its format and extent, for a probe's log: the display's working image
    /// is one of these.
    pub(in crate::metal::device) fn surface_textures(
        &self,
        surface: u32,
    ) -> alloc::vec::Vec<SurfaceTexture> {
        self.resources
            .extended_planes
            .iter()
            .filter(|(_, state)| state.surface.is_some_and(|(id, _)| id == surface))
            .map(|(&id, _)| {
                let texture = self.resources.textures.get(id).ok();
                let (mut views, mut colors, mut working) = (0, 0, 0);
                let (pixel_format, extent) = match &texture {
                    Some(texture) => {
                        views = texture.attachment_views.len() as u32;
                        for object in &texture.tested_copies {
                            if object.aspect == ImageAspects::COLOR {
                                colors += 1;
                                working += u32::from(object.working);
                            }
                        }
                        (
                            texture.descriptor.pixel_format,
                            [
                                texture.descriptor.width as u32,
                                texture.descriptor.height as u32,
                            ],
                        )
                    }
                    None => (PixelFormat::Rgba8Unorm, [0, 0]),
                };
                SurfaceTexture {
                    id,
                    views,
                    colors,
                    working,
                    pixel_format,
                    extent,
                }
            })
            .collect()
    }

    /// The working image texture `texture` over IOSurface `surface` keeps,
    /// whether or not it is the one the last encode named: for a probe that
    /// tries each texture over a surface.
    pub(in crate::metal::device) fn display_image_of(
        &self,
        surface: u32,
        texture: u32,
    ) -> Option<(
        u32,
        u32,
        Option<crate::metal::vulkan::Format>,
        Image,
        TextureDescriptor,
        u64,
        u32,
        [u32; 2],
    )> {
        let state = self.resources.extended_planes.get(&texture)?;
        if !state.surface.is_some_and(|(id, _)| id == surface) {
            return None;
        }
        let body = self.resources.textures.get(texture).ok()?;
        let object = body
            .tested_copies
            .iter()
            .find(|object| object.aspect == ImageAspects::COLOR && object.working)?;
        Some((
            texture,
            body.attachment_views.len() as u32,
            object.working_format,
            object.copy.image,
            body.descriptor,
            u64::from(object.copy.base_layer),
            object.copy.layers,
            object.copy.extent,
        ))
    }

    /// IOSurface `surface`'s working image, where its passes rendered it as
    /// half floats, with the texture descriptor, the first rendered layer and
    /// the extent: the image the display copies when no device address lets
    /// the encode reach the planes.
    pub(in crate::metal::device) fn display_image(
        &self,
        surface: u32,
    ) -> Option<(
        u32,
        u32,
        Option<crate::metal::vulkan::Format>,
        Image,
        TextureDescriptor,
        u64,
        u32,
        [u32; 2],
    )> {
        self.resources
            .extended_planes
            .iter()
            .filter(|(_, state)| {
                // The working image holds the surface's current generation
                // only while its texture's last pass stored it: a later
                // clearing pass leaves the writer ID but not the pixels,
                // and an intervening store through another texture (or an
                // unreported one) advances the generation without touching
                // this state's `synced` value.
                let generation = self
                    .resources
                    .extended_generations
                    .get(&surface)
                    .copied()
                    .unwrap_or_default();
                // And only once a store that reached it completed: the
                // generation is reserved at commit, while the read-back
                // queue runs apart from the renders that write the texels.
                let completed = self
                    .resources
                    .completed_generations
                    .get(&surface)
                    .copied()
                    .unwrap_or_default();
                state.synced == Some(generation)
                    && generation <= completed
                    && state.surface.is_some_and(|(id, _)| id == surface)
            })
            .find_map(|(&id, _state)| {
                let texture = self.resources.textures.get(id).ok()?;
                // The image is the surface's frame only after a completed
                // encode published this texture as its writer: before the
                // first store runs, the CPU frame stands.
                if self.encoded_writer(surface) != Some(id) {
                    return None;
                }
                // The working image stands on its own: a failed allocation
                // of the plane copies leaves `device_copy_holds_rows` false
                // even after this image rendered the frame, and the image
                // needs none of them. Its presence below and the synced
                // generation above are what make it readable.
                let object = texture
                    .tested_copies
                    .iter()
                    .find(|object| object.aspect == ImageAspects::COLOR && object.working)?;
                Some((
                    id,
                    texture.attachment_views.len() as u32,
                    object.working_format,
                    object.copy.image,
                    texture.descriptor,
                    u64::from(object.copy.base_layer),
                    object.copy.layers,
                    object.copy.extent,
                ))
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
    pub(in crate::metal::device) fn has_extended_planes(&self, id: TextureId) -> bool {
        self.resources.extended_planes.contains_key(&id.0)
    }

    /// The existing working image of `id` for `view`'s subresource range: the
    /// working image is always created with a `D2Array` storage view, so one
    /// keyed by range covers both a `D2` attachment view and a `D2Array`
    /// copy view of the same layers.
    pub(super) fn existing_working(
        &self,
        id: TextureId,
        view: AttachmentView<()>,
    ) -> Option<TestedCopy> {
        self.resources
            .textures
            .get(id.0)
            .ok()?
            .tested_copies
            .iter()
            .find(|object| {
                object.working
                    && object.view.range == view.range
                    && object.aspect == ImageAspects::COLOR
            })
            .map(|object| object.copy)
    }

    /// The working image an extended-range IOSurface texture renders in, of
    /// `view`'s level and layers: full floats, created on first use and kept
    /// with the texture, with a raw storage view the texel kernels and
    /// storage attachments access. Haswell's render target write stores the
    /// fragment function's 32-bit components, so the image is 32-bit a
    /// channel rather than the half floats the surface's format realizes.
    pub(super) fn extended_working(
        &mut self,
        id: TextureId,
        view: AttachmentView<()>,
    ) -> Result<TestedCopy> {
        if let Some(copy) = self.existing_working(id, view) {
            return Ok(copy);
        }
        let texture = self.resources.textures.get(id.0)?;
        let planes = texture
            .image
            .ok_or(Error::Invalid("texture buffers are not attachments"))?;
        let descriptor = texture.descriptor;
        let format = crate::metal::vulkan::Format::R32G32B32A32Sfloat;
        let raw = crate::metal::vulkan::Format::R32G32B32A32Uint;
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
            usage: ImageUsage::STORAGE | ImageUsage::COLOR_ATTACHMENT | ImageUsage::TRANSFER_SRC,
            view_formats: alloc::vec![format, raw],
            linear: None,
        };
        let request = MemoryRequest {
            device_address: false,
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
                working: true,
                working_format: Some(format),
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
        let info = ImageViewInfo {
            view_type: view.view_type,
            format: crate::metal::vulkan::Format::R32G32B32A32Sfloat,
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

    /// Applies a committed command buffer's [`PlaneChanges`]: its stores
    /// advance the surfaces' generations and its passes leave the textures'
    /// states. A texture destroyed since keeps none. Were a generation the
    /// passes read advanced meanwhile by another commit, no state of theirs
    /// holds the planes. Generations of surfaces no texture follows any
    /// longer are dropped.
    pub(in crate::metal::device) fn apply_plane_changes(&mut self, changes: PlaneChanges) {
        let PlaneChanges {
            states,
            surfaces,
            unreported,
            writers: _,
            encoded,
            stored: _,
            counts,
        } = changes;
        self.note_plane_counts(counts);
        // The committed writers publish here, with the change that
        // committed them: a discarded recording never reaches this. (The
        // queue takes its submissions' writers out first and publishes
        // them at flight completion instead, segment by segment.)
        self.publish_encoded(
            encoded
                .into_iter()
                .map(|(surface, texture, _)| (surface, texture, u64::MAX))
                .collect(),
        );
        if states.is_empty() && surfaces.is_empty() && unreported == 0 {
            return;
        }
        let generations = &mut self.resources.extended_generations;
        let moved = surfaces.iter().any(|&(surface, base, _)| {
            generations.get(&surface).copied().unwrap_or_default() != base
        });
        if unreported != 0 {
            for generation in generations.values_mut() {
                *generation += unreported;
            }
        }
        for &(surface, base, stores) in &surfaces {
            if stores != 0 || unreported != 0 {
                let generation = generations.entry(surface).or_insert(base);
                *generation = (*generation).max(base + stores + unreported);
                if moved {
                    *generation += 1;
                }
            }
        }
        for (id, state) in states {
            if let Some(kept) = self.resources.extended_planes.get_mut(&id) {
                *kept = PlaneState {
                    synced: state.synced.filter(|_| !moved),
                    ..state
                };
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
        let live: Vec<u32> = self
            .resources
            .extended_generations
            .keys()
            .copied()
            .collect();
        self.encoded_writers
            .retain(|(surface, _, _)| live.contains(surface));
        // A surface nothing follows keeps no completed generation either: a
        // reused ID would otherwise start past zero.
        self.resources
            .completed_generations
            .retain(|surface, _| live.contains(surface));
    }

    /// What a pass converts of its color attachment `id`, attached as
    /// `view` over `extent`, when its format is a two-plane extended-range
    /// one or it is an opaque surface's: an IOSurface texture's planes, decoded into its working image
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
        changes: &mut PlaneChanges,
    ) -> Result<Option<ExtendedPlanes>> {
        let PlaneActions {
            loads,
            stores,
            settled,
            surface,
        } = actions;
        let texture = self.resources.textures.get(id.0)?;
        let format = texture.descriptor.pixel_format;
        let state = self.resources.extended_planes.get(&id.0).copied();
        if !extended(format) && state.is_none() {
            return Ok(None);
        }
        if texture.descriptor.sample_count > 1 {
            return Err(Error::Unsupported(
                "multisampled two-plane extended-range attachments",
            ));
        }
        let encoding = format.describe().encoding().texel_kernel();
        let size = [texture.descriptor.width, texture.descriptor.height].map(|size| size as u32);
        let Some(kept) = state else {
            return Ok(Some(ExtendedPlanes {
                storage: self.attachment_storage(id, view)?,
                encoding,
                surface: surface.map_or(0, |(surface, _)| surface),
                texture: id.0,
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
        let working = self.extended_working(id, view)?;
        let (color, alpha) = (kept.color, kept.alpha);
        // The state as this command buffer's earlier passes leave it; its
        // commit applies what this pass changes ([`PlaneChanges`]).
        let state = changes.state(id.0).unwrap_or(kept);
        let generations = &self.resources.extended_generations;
        let device = |surface: u32| generations.get(&surface).copied().unwrap_or_default();
        // The working image holds the planes when nothing wrote them since
        // this texture's last stored pass: neither the CPU (the seed is the
        // same) nor another texture (the generation is).
        let generation = surface.map(|(surface, _)| changes.generation(surface, device(surface)));
        let current = surface.is_some()
            && state.surface == surface
            && state.synced.is_some()
            && state.synced == generation
            && view.range.base_array_layer == 0;
        // The device copy holds the planes as the command buffer began
        // ([`Self::aligned_copy_commands`]) unless another texture wrote
        // them since, or the guest did not name the surface, whose commits
        // then refresh no copy: it is refreshed before the pass.
        let copy_stale = kept.copy.is_some()
            && surface.is_none_or(|(surface, _)| {
                changes
                    .writers
                    .iter()
                    .any(|&(written, writer)| written == surface && writer != id.0)
            });
        // A pass that stores writes the planes under every other texture's
        // image: of its surface, or of any surface when the guest did not
        // name it. Its own image then holds what it encodes, all of the
        // planes where it held them before, or decodes or clears them all.
        let synced = match surface {
            Some((surface, _)) if stores => {
                let generation = changes.store(surface, device(surface));
                if let Some(writer) = changes
                    .writers
                    .iter_mut()
                    .find(|(written, _)| *written == surface)
                {
                    writer.1 = id.0;
                } else {
                    changes.writers.push((surface, id.0));
                }
                (settled && (current || extent == size)).then_some(generation)
            }
            None if stores => {
                changes.unreported += 1;
                None
            }
            _ => None,
        };
        changes.set_state(
            id.0,
            PlaneState {
                surface,
                synced,
                ..state
            },
        );
        let extended = ExtendedPlanes {
            storage: working.id,
            encoding,
            working: true,
            surface: surface.map_or(0, |(surface, _)| surface),
            texture: id.0,
            extent,
            layers: 1,
            color: address + color.offset,
            color_bytes_per_row: narrow(color.bytes_per_row)?,
            alpha: alpha.map_or(0, |alpha| address + alpha.offset),
            alpha_bytes_per_row: alpha.map_or(Ok(0), |alpha| narrow(alpha.bytes_per_row))?,
            loads: loads && !current,
            stores,
            resolved: false,
            // What it does not draw keeps the planes' codes, whether its
            // image held them or it decodes them. A storing pass converts the
            // whole plane instead: the display's surface was decoded every
            // frame and never encoded, because its pass drew no rectangle the
            // narrowing counted, and the panel stayed black.
            narrows: loads && !stores,
            // A surface followed decodes all of it, after which its image
            // holds the planes.
            decodes_whole: surface.is_some(),
            // The mirror holds what the planes do where the image did, or
            // once the pass decodes them all: its encode then writes only
            // the texels whose codes changed. Otherwise it writes all it
            // encodes, and the mirror with them. Over unified memory the
            // planes lie in the memory the mirror does: comparing reads
            // as much as the writes it saves, and keeping it writes more,
            // so no mirror is kept and encodes write the planes.
            // A device copy holds what the planes do, whatever this texture
            // last wrote: its encodes compare with it instead. An opaque
            // surface's encoding compares with neither.
            mirror: match surface {
                _ if alpha.is_none() => 0,
                _ if kept.copy.is_some() => TexelArguments::MIRROR_COPY,
                _ if self.capabilities.has_unified_memory => 0,
                Some(_) if current || loads => TexelArguments::MIRROR_COMPARE,
                Some(_) => TexelArguments::MIRROR_WRITE,
                None => 0,
            },
            // A pass that loads keeps the planes where it does not draw:
            // its fragments mark the tiles they reach, those of a two-plane
            // format's pipelines. Haswell's fragment storage writes never
            // reach the working image, so its dirty marks cannot guide an
            // encode: convert the whole region instead.
            stamp: if self.capabilities.architecture != "HASWELL"
                && surface.is_some()
                && loads
                && alpha.is_some()
            {
                next_stamp()
            } else {
                0
            },
            refreshes: self.plane_refreshes(id),
            copy: kept.copy,
            copy_rows: self.device_copy_rows(id),
            copy_stale,
        };
        if surface.is_some() && stores {
            crate::metal::device::pass_times::note_extended(
                surface.map_or(0, |(surface, _)| surface),
                extended.color,
                extended.alpha,
                extended.color_bytes_per_row,
                extended.alpha_bytes_per_row,
                loads,
                stores,
                settled,
                current,
                extended.copy.is_some(),
                encoding,
            );
        }
        Ok(Some(extended))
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
        device::{
            fixture::device,
            queue::{AttachmentRequest, RenderPassRequest},
        },
        pipeline::MAX_COLOR_ATTACHMENTS,
        vulkan::{ImageAspects, ImageViewType, command::Command, object::SubresourceRange},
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
                // A storing pass converts the whole plane whether or not it
                // drew anything (its `narrows` is false): a loading pass
                // decodes all of it and encodes all of it back.
                let expected: &[_] = if kernels == 2 {
                    &[
                        ("decode", texels),
                        ("begin", 0),
                        ("end", 0),
                        ("encode", texels),
                    ]
                } else {
                    &[("begin", 0), ("end", 0), ("encode", texels)]
                };
                assert_eq!(order, expected, "{format:?} {load:?}");
            }
            // Blits, views and the CPU's copies are refused.
            assert!(device.texture_image(texture).is_err());
            device.destroy_texture(texture).unwrap();
        }
        // A texture of its own holds half floats, which its pass renders as
        // they are: no plane buffers, so no conversion runs.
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
        assert!(kernels.is_empty(), "no planes to convert: {kernels:?}");
    }

    /// The conversions an empty pass of `request` runs, in order: a decode
    /// of all the planes, or an encode of all of them.
    fn conversions(
        device: &mut crate::metal::device::fixture::TestDevice,
        request: &RenderPassRequest,
    ) -> Vec<&'static str> {
        let mut commands = device.new_command_buffer();
        device.begin_render(&mut commands, request).unwrap();
        commands.end_encoding(&mut device.resolver()).unwrap();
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
    /// generation; a pass that stores encodes the whole plane. Unreported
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
        // Its first pass decodes all of the planes and encodes all of them
        // back (a storing pass does not narrow); the next, which draws
        // nothing, decodes nothing but still encodes the whole plane.
        assert_eq!(
            conversions(&mut device, &load(first, 1)),
            ["decode", "encode"]
        );
        assert_eq!(conversions(&mut device, &load(first, 1)), ["encode"]);
        // The CPU wrote the surface.
        assert_eq!(
            conversions(&mut device, &load(first, 2)),
            ["decode", "encode"]
        );
        assert_eq!(conversions(&mut device, &load(first, 2)), ["encode"]);
        // A pass that clears all of it encodes all of it, which its image
        // then holds.
        let clear = reported(first, LoadAction::Clear, Some((7, 2)));
        assert_eq!(conversions(&mut device, &clear), ["encode"]);
        assert_eq!(conversions(&mut device, &load(first, 2)), ["encode"]);
        // Another texture over the surface decodes it, and once it stores,
        // the first texture's image no longer holds the planes.
        let second = device
            .new_extended_plane_texture(buffer, &surface_texture(format), PLANES)
            .unwrap();
        assert_eq!(
            conversions(&mut device, &load(second, 2)),
            ["decode", "encode"]
        );
        assert_eq!(conversions(&mut device, &load(second, 2)), ["encode"]);
        assert_eq!(
            conversions(&mut device, &load(first, 2)),
            ["decode", "encode"]
        );
        assert_eq!(conversions(&mut device, &load(first, 2)), ["encode"]);
        // A pass that does not store leaves its image apart from the planes.
        let mut kept = load(first, 2);
        kept.color_attachments[0].as_mut().unwrap().store_action = StoreAction::DontCare;
        assert!(conversions(&mut device, &kept).is_empty());
        assert_eq!(
            conversions(&mut device, &load(first, 2)),
            ["decode", "encode"]
        );
        // Without a report, every loading pass decodes all of the planes
        // (a storing pass does not narrow its decode), and writes the
        // planes under every image.
        assert_eq!(
            conversions(&mut device, &pass(second, LoadAction::Load)),
            ["decode", "encode"]
        );
        assert_eq!(
            conversions(&mut device, &load(first, 2)),
            ["decode", "encode"]
        );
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
        assert_eq!(conversions(&mut device, &load(1)), ["decode", "encode"]);
        assert_eq!(conversions(&mut device, &load(1)), ["encode"]);
        // A CPU write, its replay dropped, then made again.
        abandon(&mut device, &load(2));
        assert_eq!(conversions(&mut device, &load(2)), ["decode", "encode"]);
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
        assert_eq!(conversions(&mut device, &load(3)), ["encode"]);
        // Surfaces no texture follows keep no generation.
        let second = device
            .new_extended_plane_texture(buffer, &surface_texture(format), PLANES)
            .unwrap();
        for surface in 100..110 {
            conversions(
                &mut device,
                &reported(second, LoadAction::Load, Some((surface, 1))),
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

    /// A followed surface's working image with no device copy mirrors its
    /// planes in a second layer: an encode compares with it where the image
    /// held the planes or the pass decoded them all, so only texels whose
    /// codes changed are written; otherwise it writes everything it
    /// encodes, and the mirror.
    #[test]
    fn encodes_compare_with_the_planes_mirror_once_it_holds_them() {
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
            let mut changes = PlaneChanges::default();
            let actions = PlaneActions {
                loads,
                stores: true,
                settled: true,
                surface,
            };
            let planes = device
                .extended_pass_planes(texture, view, [1280, 800], actions, &mut changes)
                .unwrap()
                .unwrap();
            device.apply_plane_changes(changes);
            stamps.push(planes.stamp);
            (planes.loads, planes.mirror)
        };
        let (write, compare) = (TexelArguments::MIRROR_WRITE, TexelArguments::MIRROR_COMPARE);
        // The first loading pass decodes all of the planes into both layers.
        assert_eq!(plan(true, Some((7, 1))), (true, compare));
        // A clear over an image that holds them.
        assert_eq!(plan(false, Some((7, 1))), (false, compare));
        // The CPU wrote the surface: a clear writes all it encodes.
        assert_eq!(plan(false, Some((7, 2))), (false, write));
        assert_eq!(plan(true, Some((7, 2))), (false, compare));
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
            settled: true,
            surface: Some((7, 1)),
        };
        let mut changes = PlaneChanges::default();
        for loads in [true, false] {
            let planes = device
                .extended_pass_planes(texture, view, extent, actions(loads), &mut changes)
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
        device
            .extended_pass_planes(other, view, extent, actions(true), &mut changes)
            .unwrap();
        let planes = device
            .extended_pass_planes(texture, view, extent, actions(true), &mut changes)
            .unwrap()
            .unwrap();
        assert!(planes.copy_stale);
        let planes = device
            .extended_pass_planes(texture, view, extent, actions(true), &mut changes)
            .unwrap()
            .unwrap();
        assert!(!planes.copy_stale);
        device.apply_plane_changes(changes);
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
        assert!(device.resources.extended_planes[&unified.0].copy.is_some());
        assert_eq!(device.planes_in_place(&uses), 0, "in place by design");
        for texture in [texture, other, read, unified] {
            device.destroy_texture(texture).unwrap();
        }
    }

    /// The display reads a rendered surface's working image back through
    /// the same GPU copy a managed texture's `getBytes` takes, and the CPU
    /// gets the pattern the image holds exactly.
    #[test]
    fn a_display_working_image_reads_back_the_pattern_it_holds() {
        let mut device = device();
        let planes = [
            PlaneLayout {
                offset: 0,
                bytes_per_row: 256,
            },
            PlaneLayout {
                offset: 2048,
                bytes_per_row: 256,
            },
        ];
        let buffer = device
            .new_buffer(4096, options(StorageMode::Shared))
            .unwrap();
        let descriptor = TextureDescriptor {
            width: 16,
            height: 8,
            ..surface_texture(PixelFormat::Rgb10A8_2pXr10)
        };
        let texture = device
            .new_extended_plane_texture(buffer, &descriptor, planes)
            .unwrap();
        let note = |texture| crate::metal::device::resources::SurfaceNote {
            texture: Some(texture),
            surface: 7,
            seed: 1,
        };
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
        // The working image is the display's only once the store that reached
        // its generation completed: the generation is reserved at commit.
        assert!(matches!(
            device.begin_display_read_back(5, 7),
            Err(Error::Unsupported("the surface keeps no working image"))
        ));
        // The first store's writer and generation publish when the
        // submission completes; the display takes the image only then.
        let generation = device.resources.extended_generations[&7];
        device.publish_encoded(alloc::vec![(7, texture.0, 1)]);
        device.publish_stored(alloc::vec![(7, generation)]);
        let image = device
            .resources
            .textures
            .get(texture.0)
            .unwrap()
            .tested_copies
            .iter()
            .find(|object| object.aspect == ImageAspects::COLOR)
            .unwrap()
            .copy
            .image;
        // A self-made pattern, as the pass rendered it into the working image:
        // 16 texels a row of the 16-byte working texel, 8 rows.
        let pattern: Vec<u8> = (0..16 * 8 * 16u16)
            .map(|byte| (byte as u8).wrapping_mul(53))
            .collect();
        device.backend.image_bytes.insert(image.0, pattern.clone());
        let (read_back, bytes_per_row, height, _, _, _) =
            device.begin_display_read_back(5, 7).unwrap();
        assert_eq!((bytes_per_row, height), (16 * 16, 8));
        device.backend.finish();
        assert!(device.read_back_complete(&read_back).unwrap());
        let mut read = alloc::vec![0; pattern.len()];
        read_back
            .write_out::<()>(|offset, run| {
                read[offset as usize..][..run.len()].copy_from_slice(run);
                Ok(())
            })
            .unwrap();
        assert_eq!(read, pattern, "the pattern reads back exactly");
        device.end_read_back(read_back);
        device.destroy_texture(texture).unwrap();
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

    /// Over unified memory a rendered surface still keeps its device copy,
    /// which the display path encodes into and the copy engine moves into
    /// the planes, so its encodes compare with the copy. A texture with no
    /// copy keeps no mirror over unified memory, and compares with the
    /// mirror on a device of its own memory.
    #[test]
    fn unified_memory_rendered_surfaces_keep_their_device_copy() {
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
            let mut changes = PlaneChanges::default();
            let actions = PlaneActions {
                loads,
                stores: true,
                settled: true,
                surface: Some((7, seed)),
            };
            let planes = device
                .extended_pass_planes(texture, view, extent, actions, &mut changes)
                .unwrap()
                .unwrap();
            device.apply_plane_changes(changes);
            assert_eq!(planes.mirror, TexelArguments::MIRROR_COPY);
            assert!(planes.copy.is_some());
        }
        // A texture with no device copy (sampled only) on a device of its
        // own memory compares with the mirror.
        device.capabilities.has_unified_memory = false;
        let sampled = TextureDescriptor {
            usage: TextureUsage::SHADER_READ,
            ..surface_texture(PixelFormat::Rgb10A8_2pXr10)
        };
        let sampled = device
            .new_extended_plane_texture(buffer, &sampled, PLANES)
            .unwrap();
        let mut changes = PlaneChanges::default();
        let actions = PlaneActions {
            loads: true,
            stores: true,
            settled: true,
            surface: Some((7, 2)),
        };
        let planes = device
            .extended_pass_planes(sampled, view, extent, actions, &mut changes)
            .unwrap()
            .unwrap();
        assert_eq!(planes.mirror, TexelArguments::MIRROR_COMPARE);
        assert!(planes.copy.is_none());
        device.destroy_texture(sampled).unwrap();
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

    /// A 1280 x 800 `w30r` surface's rows and a texture over them.
    fn word_texture(
        device: &mut crate::metal::device::fixture::TestDevice,
        pixel_format: PixelFormat,
        usage: TextureUsage,
    ) -> Result<TextureId> {
        let buffer = device.new_buffer(5120 * 800, options(StorageMode::Shared))?;
        let descriptor = TextureDescriptor {
            usage,
            ..surface_texture(pixel_format)
        };
        device.new_extended_word_texture(buffer, &descriptor, PLANES[0])
    }

    /// The commands of the last submission's first segment that convert or
    /// copy a surface's rows, and where its pass lies among them.
    fn moves(device: &mut crate::metal::device::fixture::TestDevice) -> Vec<(&'static str, u32)> {
        device.backend().submissions.last().unwrap()[0]
            .commands
            .iter()
            .filter_map(|command| match command {
                Command::StoreTexels { count, .. } => Some(("decode", *count)),
                Command::BeginRendering(_) => Some(("begin", 0)),
                Command::EndRendering => Some(("end", 0)),
                Command::LoadTexels { count, .. } => Some(("encode", *count)),
                Command::CopyImageToBuffer { region, .. } => {
                    Some(("rows", region.extent[0] * region.extent[1]))
                }
                _ => None,
            })
            .collect()
    }

    /// An opaque surface's texture is its codes' image under two sampled
    /// descriptors, the second of which reads ones where a two-plane
    /// texture's reads alpha: shaders decode it as they do those, through
    /// the sRGB curve for the sRGB variant, and read alpha one.
    #[test]
    fn opaque_surface_textures_sample_their_codes_and_an_alpha_of_one() {
        let mut device = device();
        let in_use = |device: &crate::metal::device::fixture::TestDevice| {
            [HeapArray::SampledImages, HeapArray::StorageImages]
                .map(|array| device.descriptors.in_use(array))
        };
        let before = in_use(&device);
        for (format, srgb) in [
            (PixelFormat::Bgr10Xr, 0),
            (PixelFormat::Bgr10XrSrgb, ResourceId::XR10_SRGB),
        ] {
            // As WindowServer samples another process's drawable.
            let texture = word_texture(&mut device, format, TextureUsage::SHADER_READ).unwrap();
            let id = device.texture_resource_id(texture).unwrap();
            assert_eq!(
                id.high() >> ResourceId::PLANES_SHIFT & 7,
                Planes::Full as u32
            );
            assert_eq!(
                id.high() & (ResourceId::XR10 | ResourceId::XR10_SRGB),
                ResourceId::XR10 | srgb
            );
            let object = device.resources.textures.get(texture.0).unwrap();
            let (image, views) = (object.image.unwrap(), object.views.clone());
            assert!(device.resources.extended_planes[&texture.0].copy.is_none());
            let made: Vec<_> = views
                .iter()
                .map(|view| {
                    let made = &device.backend().image_views;
                    let (_, of, info) = made.iter().find(|(made, ..)| made == view).unwrap();
                    assert_eq!(*of, image);
                    let words = resource::vulkan_format(PixelFormat::Rgb10A2Unorm).unwrap();
                    assert_eq!(info.format, words);
                    info.components
                })
                .collect();
            assert_eq!(
                made,
                [[ComponentSwizzle::Identity; 4], [ComponentSwizzle::One; 4]]
            );
            let written: Vec<_> = device
                .backend()
                .descriptors
                .iter()
                .filter(|(index, _)| [id.low(), id.low() + 1].contains(index))
                .map(|(_, descriptor)| *descriptor)
                .collect();
            assert_eq!(
                written[written.len() - 2..],
                [
                    Descriptor::SampledImage(views[0]),
                    Descriptor::SampledImage(views[1])
                ]
            );
            let commands = device.new_command_buffer();
            device.commit(commands).unwrap();
            // Its one image is freed once, with its descriptors.
            device.backend().destroyed.clear();
            device.destroy_texture(texture).unwrap();
            let (timeline, serial) = (device.timeline, device.submitted_serial());
            device.backend().complete(timeline, serial);
            device.poll().unwrap();
            let freed = device
                .backend()
                .destroyed
                .iter()
                .filter(|object| **object == Object::Image(image))
                .count();
            assert_eq!(freed, 1);
            assert_eq!(in_use(&device), before, "{format:?}");
        }
    }

    /// A pass that loads an opaque surface decodes its codes before it, and
    /// one that stores encodes them after, with the format's own encoding,
    /// which reads alpha as one and writes one plane: through the device
    /// copy where there is one, whatever the area, and in place over
    /// unified memory. No mirror, dirty tile or alpha plane is involved.
    #[test]
    fn opaque_surface_passes_decode_and_encode_their_codes_alone() {
        for unified in [false, true] {
            let mut device = device();
            device.capabilities.has_unified_memory = unified;
            for format in [PixelFormat::Bgr10Xr, PixelFormat::Bgr10XrSrgb] {
                let usage = TextureUsage::RENDER_TARGET;
                let texture = word_texture(&mut device, format, usage).unwrap();
                let texels = 1280 * 800;
                let mut run = |load, seed| {
                    let mut commands = device.new_command_buffer();
                    let request = reported(texture, load, Some((7, seed)));
                    device.begin_render(&mut commands, &request).unwrap();
                    commands.end_encoding(&mut device.resolver()).unwrap();
                    device.commit(commands).unwrap();
                    moves(&mut device)
                };
                let clears: &[_] = if unified {
                    &[("begin", 0), ("end", 0), ("encode", texels)]
                } else {
                    &[
                        ("begin", 0),
                        ("end", 0),
                        ("encode", texels),
                        ("rows", texels),
                    ]
                };
                assert_eq!(run(LoadAction::Clear, 1), clears, "{format:?}");
                // Its image holds what it encoded, until the CPU writes.
                assert_eq!(run(LoadAction::Load, 1), [("begin", 0), ("end", 0)]);
                assert_eq!(
                    run(LoadAction::Load, 2),
                    [("decode", texels), ("begin", 0), ("end", 0)]
                );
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
                let actions = PlaneActions {
                    loads: true,
                    stores: true,
                    settled: true,
                    surface: Some((7, 3)),
                };
                let mut changes = PlaneChanges::default();
                let planes = device
                    .extended_pass_planes(texture, view, [1280, 800], actions, &mut changes)
                    .unwrap()
                    .unwrap();
                assert_eq!(planes.encoding, format.describe().encoding().texel_kernel());
                assert_eq!((planes.alpha, planes.alpha_bytes_per_row), (0, 0));
                assert_eq!((planes.mirror, planes.stamp), (0, 0));
                assert_eq!(planes.color_bytes_per_row, 5120);
                assert_eq!(planes.copy.is_some(), !unified);
                assert_eq!(
                    planes.copy_rows.map(|rows| rows.is_some()),
                    [!unified, false]
                );
                device.destroy_texture(texture).unwrap();
            }
        }
    }

    /// A clear of an opaque surface clears to the codes it stores, alpha
    /// one whatever the clear color's.
    #[test]
    fn opaque_surfaces_clear_to_their_codes_and_an_alpha_of_one() {
        let mut device = device();
        let usage = TextureUsage::RENDER_TARGET;
        let texture = word_texture(&mut device, PixelFormat::Bgr10Xr, usage).unwrap();
        let mut commands = device.new_command_buffer();
        device
            .begin_render(&mut commands, &pass(texture, LoadAction::Clear))
            .unwrap();
        commands.end_encoding(&mut device.resolver()).unwrap();
        device.commit(commands).unwrap();
        let clear = device.backend().submissions.last().unwrap()[0]
            .commands
            .iter()
            .find_map(|command| match command {
                Command::BeginRendering(rendering) => rendering.color[0].map(|color| color.clear),
                _ => None,
            })
            .unwrap();
        // [2, 0.5, -1, 0.25] within [-384, 639] / 510.
        assert_eq!(
            clear,
            crate::metal::pass::ClearValue::Float([639.0 / 510.0, 0.5, -384.0 / 510.0, 1.0])
        );
        device.destroy_texture(texture).unwrap();
    }

    /// A multisampled pass resolves into an opaque surface's working image,
    /// all of which its end encodes; one that ends without resolving
    /// encodes nothing.
    #[test]
    fn multisampled_passes_resolve_into_opaque_surfaces() {
        let mut device = device();
        let format = PixelFormat::Bgr10XrSrgb;
        let surface = word_texture(&mut device, format, TextureUsage::RENDER_TARGET).unwrap();
        let samples = device
            .new_texture(&TextureDescriptor {
                texture_type: TextureType::D2Multisample,
                sample_count: 4,
                options: options(StorageMode::Private),
                usage: TextureUsage::RENDER_TARGET,
                ..surface_texture(format)
            })
            .unwrap();
        for (action, encodes) in [
            (StoreAction::MultisampleResolve, true),
            (StoreAction::Store, false),
        ] {
            let mut request = pass(samples, LoadAction::Clear);
            let color = request.color_attachments[0].as_mut().unwrap();
            color.resolve = Some((surface, 0, 0, 0));
            color.store_action = action;
            let mut commands = device.new_command_buffer();
            device.begin_render(&mut commands, &request).unwrap();
            commands.end_encoding(&mut device.resolver()).unwrap();
            device.commit(commands).unwrap();
            let texels = 1280 * 800;
            let expected: &[_] = if encodes {
                &[
                    ("begin", 0),
                    ("end", 0),
                    ("encode", texels),
                    ("rows", texels),
                ]
            } else {
                &[("begin", 0), ("end", 0)]
            };
            assert_eq!(moves(&mut device), expected, "{action:?}");
        }
        for texture in [samples, surface] {
            device.destroy_texture(texture).unwrap();
        }
    }

    /// What an opaque surface's texture still refuses: blits, views, the
    /// CPU's copies and swizzles, and the formats that are not words of
    /// codes, `BGRA10_XR`'s 64-bit texels among them, whose buffer textures
    /// stay refused as `BGR10_XR`'s over a plain buffer do.
    #[test]
    fn opaque_surface_textures_refuse_what_two_plane_ones_do() {
        let mut device = device();
        let usage = TextureUsage::SHADER_READ | TextureUsage::RENDER_TARGET;
        let texture = word_texture(&mut device, PixelFormat::Bgr10Xr, usage).unwrap();
        assert!(device.texture_image(texture).is_err());
        let view = crate::metal::resource::TextureViewDescriptor {
            pixel_format: PixelFormat::Bgr10XrSrgb,
            texture_type: TextureType::D2,
            levels: 0..1,
            slices: 0..1,
            swizzle: SwizzleChannels::IDENTITY,
            min_lod: 0.0,
        };
        assert!(device.new_texture_view(texture, &view).is_err());
        device.destroy_texture(texture).unwrap();
        for format in [
            PixelFormat::Bgra10Xr,
            PixelFormat::Bgra10XrSrgb,
            PixelFormat::Rgb10A8_2pXr10,
            PixelFormat::Bgra8Unorm,
        ] {
            assert!(word_texture(&mut device, format, usage).is_err());
        }
        let buffer = device
            .new_buffer(5120 * 1600, options(StorageMode::Shared))
            .unwrap();
        for format in [PixelFormat::Bgr10Xr, PixelFormat::Bgra10Xr] {
            let descriptor = surface_texture(format);
            assert!(
                device
                    .new_texture_from_buffer(buffer, &descriptor, 0, 10240)
                    .is_err()
            );
        }
        // Rows past the surface.
        let descriptor = surface_texture(PixelFormat::Bgr10Xr);
        let past = PlaneLayout {
            offset: 5120 * 801,
            bytes_per_row: 5120,
        };
        assert!(
            device
                .new_extended_word_texture(buffer, &descriptor, past)
                .is_err()
        );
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
