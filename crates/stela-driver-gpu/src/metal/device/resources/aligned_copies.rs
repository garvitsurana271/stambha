//! Aligned copies of linear textures whose rows the GPU cannot address in
//! place.
//!
//! Metal takes a buffer's or IOSurface's rows at any whole number of pixels
//! a row that the device's linear alignment allows, and macOS lays out
//! IOSurface planes to Apple GPUs' 16 bytes: an '&b38' screen surface's
//! alpha plane is one byte a pixel, its row the screen's width, as 3440 or
//! 1680. NVIDIA's linear images need 32-byte row pitches and offsets
//! ([`resource::linear_layout_fits`]). Such a plane's texture is an image in
//! the GPU's own layout instead, its aligned copy, which copies keep equal
//! to the rows, the guest's memory, where the CPU, the display and other
//! textures read and write them:
//!
//! - a command buffer begins by copying an aligned copy's rows into it when
//!   anything may have written the rows since: the CPU, the display, another
//!   texture over the same surface. Until a command buffer reports the
//!   texture as an IOSurface object it uses (`SurfaceUse`), that is every
//!   command buffer, since nothing tells when the rows change: a buffer's
//!   contents the CPU writes in place. Once reported, the copy is refreshed
//!   only by a command buffer that uses it, and only when the surface's
//!   seed differs from the one it was copied at or a command buffer wrote
//!   the surface through another object since. Before, every command
//!   buffer copied every such plane: 10.4 million texels each on an AMD
//!   iGPU, whose 256-byte linear rows a 4K video wallpaper's planes miss,
//!   half of its time while the desktop animated;
//! - a command buffer that writes a texture (attaches it to a pass, blits
//!   into it, binds it for shader writes) ends by copying the aligned copy
//!   back into its rows;
//! - a pass that encodes a two-plane extended-range texture's planes, which
//!   it writes in the rows themselves, copies the rows into the aligned
//!   copies after it, for the command buffer's later reads; a rendered one
//!   on a GPU of its own memory keeps a device copy of its planes instead
//!   ([`PlaneCopy`](crate::metal::pass::PlaneCopy)), whose encodes write it
//!   with the rows, and which a command buffer that writes it unreported
//!   fills first while nothing filled it yet;
//! - the CPU's copies of such a texture convert row by row in the rows.
//!
//! A texture whose rows fit usually keeps its linear image placed in the
//! rows, with no copy.
//!
//! On a discrete GPU, a large IOSurface texture it only samples, of a
//! two-plane format it cannot render (such as a 4K video frame), is kept in
//! device memory even when its rows fit. Sampling from guest RAM across the
//! bus took 10–19 ms per Mission Control frame on an RTX 5080. A unified-memory
//! GPU samples fitting rows directly, saving a full copy when the frame
//! changes. A large sampled texture's copies are refreshed only when the
//! surface changed since it was last copied, and can be sampled directly or
//! through an argument buffer or a residency set:
//! - the guest reports each IOSurface object a command buffer uses with the
//!   surface's ID and seed as committed (`SurfaceUse`), and each other live
//!   copied texture that shaders can reach indirectly whose seed has not
//!   completed an upload yet. The CPU's writes change the seed, so the
//!   command buffer begins by refreshing those copies;
//! - a command buffer that writes a surface (a pass attachment, a blit
//!   destination, a texture shaders may write, any buffer over it) ends by
//!   refreshing every copy over it but the one texture over the surface it
//!   wrote whose copy then holds the rows: its end copies the copy back
//!   into them, or its encode wrote them and refreshed the copy after;
//! - the service's own writes of the rows for the CPU (`replaceRegion`),
//!   which change no seed, make the next command buffer refresh the copies
//!   over them.
use super::{Device, TextureId};
use crate::metal::{
    abi::TextureUsage,
    command_buffer::CommandBuffer,
    error::{Error, Result},
    hazard::FULL,
    pixel_format::Encoding,
    resource::{self, PlaneLayout, TexturePlan},
    shader::Compiler,
    vulkan::{
        ImageAspects, MemoryProperties,
        backend::Backend,
        command::{BufferImageCopy, Command, Subresource},
        object::{Buffer, Image, Memory, MemoryRequest},
    },
};
use alloc::{collections::BTreeMap, vec::Vec};

/// A plane's aligned copy: its image and memory, and the copy between it
/// and the plane's rows.
#[derive(Debug)]
pub(in crate::metal::device) struct AlignedCopy {
    memory: Memory,
    bytes: u64,
    rows: RowCopy,
    refresh: Refresh,
    /// The rows' memory and where they start in it, for the CPU's copies.
    rows_memory: Memory,
    place: u64,
    bytes_per_row: u64,
    texel_bytes: u64,
    /// A plane of an extended-range IOSurface texture's device copy
    /// ([`PlaneCopy`]), whose memory the texture keeps and whose encodes
    /// write it with the rows: nothing refreshes it after them.
    ///
    /// [`PlaneCopy`]: crate::metal::pass::PlaneCopy
    device: bool,
    rows_written: RowsWritten,
}

/// When an aligned copy is refreshed from its rows.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Refresh {
    /// By every command buffer: rows the GPU cannot address in place, of a
    /// texture no command buffer reported over an IOSurface yet. The first
    /// report makes it [`Refresh::Changed`].
    Always,
    /// By a command buffer that uses it whose surface's seed differs from
    /// the last submitted fill. `surface` is the surface's ID once the guest
    /// reported it.
    Changed {
        surface: Option<u32>,
        filled: Option<Fill>,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Fill {
    seed: u32,
    serial: u64,
}

/// The service's CPU writes do not change the seed. Refresh them even if no
/// texture is named, and try again if the driver reports a rejected upload.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum RowsWritten {
    Clean,
    Dirty,
    Submitted { serial: u64, writeback: bool },
}

impl RowsWritten {
    fn needs_upload(self, pending: impl FnOnce(u64) -> bool) -> bool {
        match self {
            Self::Clean => false,
            Self::Dirty => true,
            Self::Submitted { serial, writeback } => pending(serial) && !writeback,
        }
    }
}

/// Leading uploads are decided when the first segment can be submitted.
/// Trailing fills publish what the last segment leaves in the copies.
#[derive(Debug, Default)]
pub(in crate::metal::device) struct AlignedFills {
    pub lead: Vec<Upload>,
    pub tail: Vec<CopyFill>,
    /// The surfaces the tail writes back, with their seed and sole holder,
    /// and the copies the commit's tail already covers. A copied alias
    /// registered while the command buffer is held is absent from both;
    /// the tail refreshes it from the rows after its writebacks.
    pub(in crate::metal::device) tail_surfaces: Vec<WrittenSurface>,
    pub(in crate::metal::device) tail_handled: Vec<(TextureId, Image)>,
}

impl AlignedFills {
    /// Replaces every reported seed with the latest one the guest reported
    /// before this held work submits, so a CPU write between the commit and
    /// its event signal refreshes and publishes the changed rows.
    pub(in crate::metal::device) fn refresh_surface_seeds(
        &mut self,
        seed: impl Fn(u32, u32) -> u32,
    ) {
        for upload in &mut self.lead {
            if let UploadWhen::Reported { note, .. } = &mut upload.when {
                note.seed = seed(note.surface, note.seed);
            }
        }
        for fill in &mut self.tail {
            if let (Some(surface), Some(value)) = (fill.surface, &mut fill.seed) {
                *value = seed(surface, *value);
            }
        }
        for written in &mut self.tail_surfaces {
            written.seed = seed(written.surface, written.seed);
        }
    }
}

/// A surface a command buffer wrote, its seed, and its one texture written
/// whose copies hold the rows once the command buffer ends.
#[derive(Clone, Debug)]
pub(in crate::metal::device) struct WrittenSurface {
    pub(in crate::metal::device) surface: u32,
    pub(in crate::metal::device) seed: u32,
    /// The sole writer and the writeback image of each of its aligned
    /// copies. The image is part of its identity: a new alias can reuse the
    /// writer's texture slot while the command buffer is held.
    pub(in crate::metal::device) sole: Option<(TextureId, Vec<Image>)>,
}

impl WrittenSurface {
    fn is_sole(&self, texture: TextureId, image: Image) -> bool {
        self.sole
            .as_ref()
            .is_some_and(|(sole, images)| *sole == texture && images.contains(&image))
    }
}

#[derive(Debug)]
pub(in crate::metal::device) struct Upload {
    texture: u32,
    // Keep the resources resolved at commit, even if the texture is released
    // while this work is held. The command buffer pins the rows and image.
    rows: RowCopy,
    when: UploadWhen,
}

#[derive(Clone, Copy, Debug)]
enum UploadWhen {
    Always,
    RowsWritten,
    Unfilled,
    Reported { note: SurfaceNote, named: bool },
}

#[derive(Debug)]
pub(in crate::metal::device) struct CopyFill {
    texture: u32,
    image: Image,
    seed: Option<u32>,
    /// The IOSurface whose seed `seed` names, when it is a reported surface.
    surface: Option<u32>,
    // A write may change the rows without changing the seed.
    writeback: bool,
}

/// An IOSurface object a command buffer uses, as the guest reported it:
/// the texture (`None` for a buffer) and the surface's ID and seed at its
/// commit.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SurfaceNote {
    pub texture: Option<TextureId>,
    pub surface: u32,
    pub seed: u32,
}

/// The fewest texels of a sampled-only two-plane surface's first plane kept
/// in device memory: a 1920x1080 frame's. Smaller ones cost less sampled in
/// place than their copies.
pub(in crate::metal::device) const DEVICE_COPY_TEXELS: u64 = 1920 * 1080;

/// The most video frames read unwritten that a device notes
/// ([`Device::note_unwritten_frame`]).
const UNWRITTEN_NOTES: u32 = 16;

/// A copy between a plane's rows in `buffer` and its aligned copy `image`,
/// both ways: `region` names the rows by their offset and their pitch in
/// texels.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RowCopy {
    pub buffer: Buffer,
    pub image: Image,
    pub region: BufferImageCopy,
}

impl RowCopy {
    /// The copy into the aligned copy, which reads the rows.
    pub fn refresh(&self) -> Command {
        Command::CopyBufferToImage {
            src: self.buffer,
            dst: self.image,
            region: self.region,
        }
    }

    /// The copy back into the rows.
    pub fn write_back(&self) -> Command {
        Command::CopyImageToBuffer {
            src: self.image,
            dst: self.buffer,
            region: self.region,
        }
    }
}

/// Where a plane's rows lie: in `buffer`, bound `memory_offset` bytes into
/// `memory`, at `layout`, of `texel_bytes` pixels.
#[derive(Clone, Copy, Debug)]
pub(in crate::metal::device) struct Rows {
    pub buffer: Buffer,
    pub memory: Memory,
    pub memory_offset: u64,
    pub layout: PlaneLayout,
    pub texel_bytes: u64,
}

impl<B: Backend, C: Compiler> Device<B, C> {
    /// The image of a linear plane `plan` over `rows`: its linear image
    /// placed in the rows when the GPU addresses them in place and does not
    /// need a copy to sample from local memory. Otherwise this makes an
    /// aligned copy, which the caller keeps with the
    /// texture ([`Self::keep_aligned_copies`]) or releases
    /// ([`Self::release_aligned_copies`]) once it destroyed the image. With
    /// `sampled`, a plane's copy is refreshed only where used and changed
    /// ([`Refresh::Changed`]), including copies needed for unaligned rows
    /// on a unified-memory GPU.
    pub(in crate::metal::device) fn plane_image(
        &mut self,
        plan: &TexturePlan,
        rows: Rows,
        sampled: bool,
    ) -> Result<(Image, Option<AlignedCopy>)> {
        let Rows {
            buffer,
            memory,
            memory_offset,
            layout,
            texel_bytes,
        } = rows;
        let place = memory_offset
            .checked_add(layout.offset)
            .ok_or(Error::Invalid("the rows lie past the memory"))?;
        let fits = resource::linear_layout_fits(&self.capabilities, place, layout.bytes_per_row);
        if fits && (!sampled || self.capabilities.has_unified_memory) {
            match self.backend.create_placed_image(&plan.image, memory, place) {
                Ok(image) => return Ok((image, None)),
                // Some imports still cannot back a linear image even when
                // their pitch and offset fit. Keep the sampled copy there.
                Err(Error::Invalid(_) | Error::Unsupported(_)) if sampled => {}
                Err(error) => return Err(error),
            }
        }
        // A sampled plane is an IOSurface's, which every use reports.
        let refresh = if sampled {
            Refresh::Changed {
                surface: None,
                filled: None,
            }
        } else {
            Refresh::Always
        };
        let row_length = u32::try_from(layout.bytes_per_row / texel_bytes.max(1))
            .map_err(|_| Error::Invalid("bytesPerRow exceeds the row pitch range"))?;
        let info = resource::aligned_copy(&plan.image);
        let request = MemoryRequest {
            required: MemoryProperties::DEVICE_LOCAL,
            preferred: MemoryProperties::EMPTY,
            mapped: false,
        };
        let (image, copy_memory, bytes) = self.make_image(&info, request)?;
        self.allocated += bytes;
        self.book_memory(copy_memory, bytes, || {
            alloc::format!(
                "aligned copy of a {}x{} plane",
                info.extent[0],
                info.extent[1]
            )
        });
        let [width, height, _] = info.extent;
        let region = BufferImageCopy {
            buffer_offset: layout.offset,
            buffer_row_length: row_length,
            buffer_image_height: 0,
            subresource: Subresource {
                aspects: ImageAspects::COLOR,
                mip_level: 0,
                base_array_layer: 0,
                layer_count: 1,
            },
            offset: [0; 3],
            extent: [width, height, 1],
        };
        Ok((
            image,
            Some(AlignedCopy {
                memory: copy_memory,
                bytes,
                rows: RowCopy {
                    buffer,
                    image,
                    region,
                },
                refresh,
                rows_memory: memory,
                place,
                bytes_per_row: layout.bytes_per_row,
                texel_bytes,
                device: false,
                rows_written: RowsWritten::Clean,
            }),
        ))
    }

    /// The aligned copy of a plane of an extended-range IOSurface texture's
    /// device copy: `image`, placed in device memory the texture keeps,
    /// refreshed from the plane's `rows` where used and changed
    /// ([`Refresh::Changed`]) and written with them by encodes.
    pub(in crate::metal::device) fn device_plane_copy(
        &self,
        image: Image,
        rows: Rows,
        extent: [u32; 2],
    ) -> Result<AlignedCopy> {
        let Rows {
            buffer,
            memory,
            memory_offset,
            layout,
            texel_bytes,
        } = rows;
        let place = memory_offset
            .checked_add(layout.offset)
            .ok_or(Error::Invalid("the rows lie past the memory"))?;
        let row_length = u32::try_from(layout.bytes_per_row / texel_bytes.max(1))
            .map_err(|_| Error::Invalid("bytesPerRow exceeds the row pitch range"))?;
        Ok(AlignedCopy {
            memory,
            bytes: 0,
            rows: RowCopy {
                buffer,
                image,
                region: BufferImageCopy {
                    buffer_offset: layout.offset,
                    buffer_row_length: row_length,
                    buffer_image_height: 0,
                    subresource: Subresource {
                        aspects: ImageAspects::COLOR,
                        mip_level: 0,
                        base_array_layer: 0,
                        layer_count: 1,
                    },
                    offset: [0; 3],
                    extent: [extent[0], extent[1], 1],
                },
            },
            refresh: Refresh::Changed {
                surface: None,
                filled: None,
            },
            rows_memory: memory,
            place,
            bytes_per_row: layout.bytes_per_row,
            texel_bytes,
            device: true,
            rows_written: RowsWritten::Clean,
        })
    }

    /// Releases the memory of aligned copies whose images are destroyed.
    pub(in crate::metal::device) fn release_aligned_copies(
        &mut self,
        copies: impl IntoIterator<Item = AlignedCopy>,
    ) {
        // A device copy's memory is its texture's.
        for copy in copies.into_iter().filter(|copy| !copy.device) {
            self.release_memory(copy.memory, copy.bytes);
        }
    }

    /// Keeps texture `id`'s aligned copies, which commits then refresh.
    pub(in crate::metal::device) fn keep_aligned_copies(
        &mut self,
        id: TextureId,
        copies: Vec<AlignedCopy>,
    ) {
        if copies.is_empty() {
            return;
        }
        // Shader writes reach the rows from command buffers that bind the
        // texture or attach it; one written only through an argument
        // buffer leaves them in the aligned copy.
        let writable = self.resources.textures.get(id.0).is_ok_and(|texture| {
            texture
                .descriptor
                .usage
                .contains(TextureUsage::SHADER_WRITE)
        });
        if writable {
            self.unsupported(
                "shader writes through argument buffers alone to textures in rows the GPU \
                 cannot address in place",
            );
        }
        self.resources.aligned_copies.insert(id.0, copies);
    }

    /// Takes texture `id`'s aligned copies as it is destroyed.
    pub(in crate::metal::device) fn take_aligned_copies(
        &mut self,
        id: TextureId,
    ) -> Option<Vec<AlignedCopy>> {
        self.resources.aligned_copies.remove(&id.0)
    }

    /// Whether texture `id`, or the texture it views, is an aligned copy.
    pub fn has_aligned_copy(&self, id: TextureId) -> bool {
        self.aligned_root(id).is_some()
    }

    /// The texture with aligned copies that `id` is or views.
    fn aligned_root(&self, id: TextureId) -> Option<TextureId> {
        let mut root = id;
        loop {
            if self.resources.aligned_copies.contains_key(&root.0) {
                return Some(root);
            }
            root = self.resources.textures.get(root.0).ok()?.parent?;
        }
    }

    /// Notes that `commands` writes texture `id`, which its end then copies
    /// back into the rows when it is an aligned copy. An extended-range
    /// IOSurface texture writes its rows itself.
    pub fn note_texture_write(&self, commands: &mut CommandBuffer, id: TextureId) {
        if !commands.written.contains(&id) {
            commands.written.push(id);
        }
        let Some(root) = self.aligned_root(id) else {
            return;
        };
        if self.has_extended_planes(root) {
            return;
        }
        if !commands.aligned_writes.contains(&root) {
            commands.aligned_writes.push(root);
        }
    }

    /// Notes a texture bound for shaders: one they may write is written.
    pub fn note_texture_binding(&self, commands: &mut CommandBuffer, id: TextureId) {
        let writes = self.resources.textures.get(id.0).is_ok_and(|texture| {
            texture
                .descriptor
                .usage
                .contains(TextureUsage::SHADER_WRITE)
        });
        if writes {
            self.note_texture_write(commands, id);
        }
    }

    /// Plans a command buffer's opening uploads and builds its writebacks and
    /// alias refreshes at the end. A held buffer may submit after a newer one,
    /// so the uploads compare seeds and publish fills in submission order.
    ///
    /// It begins with every [`Refresh::Always`] copy, and each
    /// [`Refresh::Changed`] copy whose surface's seed differs from the one
    /// it was last filled at: of a texture it uses (`surfaces`), or of one
    /// kept in device memory it may reach unnamed whose seed changed
    /// (`seeds`, which the guest reports for indirect access). A
    /// device copy no command buffer filled yet, of a texture it writes
    /// unreported, is filled first as well. A reported texture's `Always`
    /// copies become `Changed`.
    ///
    /// It ends by copying back into their rows the copies of the textures
    /// it wrote (`written`), then refreshing every other copy of a surface
    /// it may have written (`writes`: the textures it writes; any buffer
    /// over a surface), but for that surface's one texture it wrote whose
    /// copies hold the rows once it ends ([`Self::holds_rows_at_end`]). A
    /// copy is thus current at every command buffer's start whoever reads
    /// it, named or through an argument buffer: the CPU's writes reach it
    /// through the seed reports, the GPU's through these refreshes.
    pub(in crate::metal::device) fn plan_aligned_copies(
        &mut self,
        written: &[TextureId],
        surfaces: &[SurfaceNote],
        seeds: &[SurfaceNote],
        writes: &[TextureId],
    ) -> (Vec<Command>, AlignedFills) {
        self.resources
            .uploaded_copies
            .retain(|&serial, _| self.queue.pending_or_held(serial));
        let used: BTreeMap<_, _> = seeds
            .iter()
            .map(|note| (note, false))
            .chain(surfaces.iter().map(|note| (note, true)))
            .filter_map(|(note, named)| Some((self.aligned_root(note.texture?)?.0, (*note, named))))
            .collect();
        let mut fills = AlignedFills::default();
        let can_refuse = self.backend.can_refuse_in_background();
        // A reported use says the texture is an IOSurface's, whose writes
        // change its seed or come from command buffers, which report them.
        for (&texture, copies) in &mut self.resources.aligned_copies {
            let report = used.get(&texture);
            for copy in copies {
                if let RowsWritten::Submitted { serial, .. } = copy.rows_written
                    && (!can_refuse || !self.queue.pending(serial))
                {
                    copy.rows_written = RowsWritten::Clean;
                }
                let when = if let Some(&(note, named)) = report {
                    let filled = match copy.refresh {
                        Refresh::Always => None,
                        Refresh::Changed { filled, .. } => filled,
                    };
                    copy.refresh = Refresh::Changed {
                        surface: Some(note.surface),
                        filled,
                    };
                    UploadWhen::Reported { note, named }
                } else if copy.refresh == Refresh::Always {
                    UploadWhen::Always
                } else if copy.rows_written != RowsWritten::Clean {
                    UploadWhen::RowsWritten
                } else if copy.device && writes.contains(&TextureId(texture)) {
                    // The encoder compares against the existing device copy.
                    UploadWhen::Unfilled
                } else {
                    continue;
                };
                fills.lead.push(Upload {
                    texture,
                    rows: copy.rows,
                    when,
                });
            }
        }
        let copies = &self.resources.aligned_copies;
        let mut tail: Vec<Command> = written
            .iter()
            .filter_map(|id| copies.get(&id.0))
            .flatten()
            .map(|copy| copy.rows.write_back())
            .collect();
        let dirty: Vec<&SurfaceNote> = surfaces
            .iter()
            .filter(|note| note.texture.is_none_or(|texture| writes.contains(&texture)))
            .collect();
        // Each surface written, its seed, and its one texture written whose
        // copies hold the rows once the command buffer ends.
        let mut written_surfaces: Vec<WrittenSurface> = Vec::new();
        for note in &dirty {
            if written_surfaces
                .iter()
                .any(|written| written.surface == note.surface)
            {
                continue;
            }
            let mut writers = dirty
                .iter()
                .filter(|other| other.surface == note.surface)
                .map(|other| other.texture.and_then(|texture| self.aligned_root(texture)));
            let first = writers.next().flatten();
            let sole = first
                .filter(|first| {
                    writers.all(|other| other == Some(*first))
                        && self.holds_rows_at_end(*first, written)
                })
                .map(|sole| {
                    let images = self
                        .resources
                        .aligned_copies
                        .get(&sole.0)
                        .map(|copies| copies.iter().map(|copy| copy.rows.image).collect())
                        .unwrap_or_default();
                    (sole, images)
                });
            written_surfaces.push(WrittenSurface {
                surface: note.surface,
                seed: note.seed,
                sole,
            });
        }
        let mut refreshes = Vec::new();
        let mut handled = Vec::new();
        for (&texture, copies) in &self.resources.aligned_copies {
            for copy in copies {
                let Refresh::Changed {
                    surface: Some(surface),
                    ..
                } = copy.refresh
                else {
                    continue;
                };
                let Some(written) = written_surfaces
                    .iter()
                    .find(|written| written.surface == surface)
                else {
                    continue;
                };
                handled.push((TextureId(texture), copy.rows.image));
                if !written.is_sole(TextureId(texture), copy.rows.image) {
                    refreshes.push(copy.rows.refresh());
                } else if self.has_extended_planes(TextureId(texture)) {
                    // An XR10 pass writes these copies itself. Its submit
                    // publishes them, which may happen before this tail.
                    continue;
                }
                fills.tail.push(CopyFill {
                    texture,
                    image: copy.rows.image,
                    seed: Some(written.seed),
                    surface: Some(written.surface),
                    writeback: true,
                });
            }
        }
        if !refreshes.is_empty() {
            if !tail.is_empty() {
                tail.push(Command::Barrier(FULL));
            }
            tail.extend(refreshes);
        }
        if !tail.is_empty() {
            tail.push(Command::Barrier(FULL));
        }
        fills.tail_surfaces = written_surfaces;
        fills.tail_handled = handled;
        (tail, fills)
    }

    /// The copies of aliases that appeared over a written surface while the
    /// command buffer was held, which its committed tail could not name:
    /// refreshed from the rows after its writebacks, with the same fills to
    /// publish at submission.
    pub(in crate::metal::device) fn tail_alias_refreshes(
        &self,
        surfaces: &[WrittenSurface],
        handled: &[(TextureId, Image)],
    ) -> (Vec<Command>, Vec<CopyFill>) {
        let mut refreshes = Vec::new();
        let mut fills = Vec::new();
        for (&texture, copies) in &self.resources.aligned_copies {
            for copy in copies {
                let Refresh::Changed {
                    surface: Some(surface),
                    ..
                } = copy.refresh
                else {
                    continue;
                };
                let Some(written) = surfaces.iter().find(|written| written.surface == surface)
                else {
                    continue;
                };
                if handled.contains(&(TextureId(texture), copy.rows.image)) {
                    continue;
                }
                if !written.is_sole(TextureId(texture), copy.rows.image) {
                    refreshes.push(copy.rows.refresh());
                } else if self.has_extended_planes(TextureId(texture)) {
                    continue;
                }
                fills.push(CopyFill {
                    texture,
                    image: copy.rows.image,
                    seed: Some(written.seed),
                    surface: Some(written.surface),
                    writeback: true,
                });
            }
        }
        let mut commands = Vec::new();
        if !refreshes.is_empty() {
            commands.push(Command::Barrier(FULL));
            commands.extend(refreshes);
            commands.push(Command::Barrier(FULL));
        }
        (commands, fills)
    }

    pub(in crate::metal::device) fn aligned_uploads(
        &mut self,
        serial: u64,
        mut uploads: Vec<Upload>,
    ) -> (Vec<Command>, Vec<CopyFill>) {
        let mut commands = Vec::new();
        let mut fills = Vec::new();
        let mut named_anew = Vec::new();
        let can_refuse = self.backend.can_refuse_in_background();
        let pending = |serial| can_refuse && self.queue.pending(serial);
        let uploaded = self.resources.uploaded_copies.get(&serial);
        // An XR10 store can write the rows while this work is held, or
        // before its own command buffer's trailing alias refreshes run.
        for (&texture, copies) in &self.resources.aligned_copies {
            for copy in copies {
                let already_uploaded = uploaded.is_some_and(|uploaded| {
                    uploaded.contains(&(TextureId(texture), copy.rows.image))
                });
                if copy.rows_written.needs_upload(pending)
                    && copy.rows_written
                        != (RowsWritten::Submitted {
                            serial,
                            writeback: true,
                        })
                    && !matches!(
                        copy.rows_written,
                        RowsWritten::Submitted { serial: previous, writeback: true }
                            if pending(previous)
                    )
                    && !(already_uploaded && copy.rows_written != RowsWritten::Dirty)
                    && !uploads.iter().any(|upload| upload.rows == copy.rows)
                {
                    uploads.push(Upload {
                        texture,
                        rows: copy.rows,
                        when: UploadWhen::RowsWritten,
                    });
                }
            }
        }
        for Upload {
            texture,
            rows,
            when,
        } in uploads
        {
            let copy = self
                .resources
                .aligned_copies
                .get(&texture)
                .and_then(|copies| copies.iter().find(|copy| copy.rows.image == rows.image));
            if matches!(when, UploadWhen::Always)
                && copy.is_none_or(|copy| copy.refresh == Refresh::Always)
            {
                commands.push(rows.refresh());
                continue;
            }
            let dirty = copy.is_none_or(|copy| copy.rows_written.needs_upload(pending));
            let filled = copy.and_then(|copy| match copy.refresh {
                Refresh::Always => None,
                Refresh::Changed { filled, .. } => filled,
            });
            let seed = match when {
                UploadWhen::Always | UploadWhen::Unfilled if filled.is_none() => None,
                UploadWhen::Always | UploadWhen::Unfilled | UploadWhen::RowsWritten if dirty => {
                    None
                }
                UploadWhen::Reported { note, named } => {
                    let changed = filled.is_none_or(|fill| fill.seed != note.seed);
                    if !dirty && !changed && !filled.is_some_and(|fill| pending(fill.serial)) {
                        continue;
                    }
                    if changed && named && !named_anew.contains(&(TextureId(texture), note)) {
                        named_anew.push((TextureId(texture), note));
                    }
                    Some(note.seed)
                }
                _ => continue,
            };
            commands.push(rows.refresh());
            let surface = match when {
                UploadWhen::Reported { note, .. } => Some(note.surface),
                _ => None,
            };
            fills.push(CopyFill {
                texture,
                image: rows.image,
                seed,
                surface,
                writeback: false,
            });
        }
        for (root, note) in named_anew {
            self.note_unwritten_frame(root, note);
        }
        if !commands.is_empty() {
            commands.push(Command::Barrier(FULL));
        }
        (commands, fills)
    }

    /// Later submissions on the same Vulkan queue follow accepted fills.
    /// A driver that can refuse them later needs a confirmed fill before
    /// other work can rely on it.
    pub(in crate::metal::device) fn submitted_aligned_fills(
        &mut self,
        serial: u64,
        fills: impl IntoIterator<Item = CopyFill>,
    ) {
        for CopyFill {
            texture,
            image,
            seed,
            surface: _,
            writeback,
        } in fills
        {
            let Some(copy) = self
                .resources
                .aligned_copies
                .get_mut(&texture)
                .and_then(|copies| copies.iter_mut().find(|copy| copy.rows.image == image))
            else {
                continue;
            };
            if let Refresh::Changed { filled, .. } = &mut copy.refresh {
                let seed = seed.or_else(|| filled.map(|fill| fill.seed));
                // Retries of the same rows keep the first upload as their
                // reference, so a stream of retries can settle once it ends.
                if writeback
                    || copy.rows_written == RowsWritten::Dirty
                    || seed != filled.map(|fill| fill.seed)
                {
                    *filled = seed.map(|seed| Fill { seed, serial });
                }
            }
            if copy.rows_written == RowsWritten::Dirty {
                copy.rows_written = RowsWritten::Submitted { serial, writeback };
            }
            let copy = (TextureId(texture), image);
            let uploaded = self.resources.uploaded_copies.entry(serial).or_default();
            if !uploaded.contains(&copy) {
                uploaded.push(copy);
            }
        }
    }

    /// Some drivers accept a submission and only later report a refusal.
    /// Retry its fills on the next use, unless newer work already filled them.
    pub(in crate::metal::device) fn refuse_aligned_fills(&mut self, serial: u64) {
        self.resources.uploaded_copies.remove(&serial);
        for copy in self.resources.aligned_copies.values_mut().flatten() {
            if let Refresh::Changed { filled, .. } = &mut copy.refresh
                && filled.is_some_and(|fill| fill.serial == serial)
            {
                *filled = None;
            }
            if copy.rows_written
                == (RowsWritten::Submitted {
                    serial,
                    writeback: false,
                })
                || copy.rows_written
                    == (RowsWritten::Submitted {
                        serial,
                        writeback: true,
                    })
            {
                copy.rows_written = RowsWritten::Dirty;
            }
        }
    }

    /// Notes, for the boot log, a frame of a two-plane YCbCr surface (a
    /// video frame) that a command buffer names for a new seed while its
    /// chroma's middle or last row reads all zero in the rows, guest
    /// memory: a frame its decoder had not written, which shows those rows
    /// green. Natural video never holds a whole row of zero chroma. The
    /// note says how many command buffers were in flight: with none, no GPU
    /// work could still write the rows before this one copies them, and the
    /// frame was handed over unwritten; with some, a GPU decoder's may. At
    /// most [`UNWRITTEN_NOTES`] notes a device.
    ///
    /// jon's (0.6.1) and dev64's (0.6.5-test3) lock screens showed the
    /// aerial video's lower rows as green blocks for about a second, after
    /// the surfaces were already held in use until their sampling command
    /// buffers completed: these notes tell a frame unwritten in guest memory
    /// from a device copy or composition that lost written rows.
    fn note_unwritten_frame(&mut self, root: TextureId, note: SurfaceNote) {
        if self.resources.unwritten_frames >= UNWRITTEN_NOTES {
            return;
        }
        let Ok(texture) = self.resources.textures.get(root.0) else {
            return;
        };
        let format = texture.descriptor.pixel_format;
        let (width, height) = (texture.descriptor.width, texture.descriptor.height);
        let Some(chroma_image) = texture.second_plane else {
            return;
        };
        if format.planes().is_none() || format.extended_planes().is_some() {
            return;
        }
        let Some(chroma) = self
            .resources
            .aligned_copies
            .get(&root.0)
            .into_iter()
            .flatten()
            .find(|copy| !copy.device && copy.rows.image == chroma_image)
        else {
            return;
        };
        let [row_texels, rows, _] = chroma.rows.region.extent;
        let row_bytes = u64::from(row_texels) * chroma.texel_bytes;
        let (memory, place, bytes_per_row) =
            (chroma.rows_memory, chroma.place, chroma.bytes_per_row);
        let Ok(length) = usize::try_from(row_bytes) else {
            return;
        };
        if rows == 0 || length == 0 {
            return;
        }
        let mut row = alloc::vec![0u8; length];
        let mut zero = |index: u32| -> Option<bool> {
            row.fill(0);
            let offset = place.checked_add(u64::from(index).checked_mul(bytes_per_row)?)?;
            self.backend.read_memory(memory, offset, &mut row).ok()?;
            Some(row.iter().all(|&byte| byte == 0))
        };
        let (Some(middle), Some(last)) = (zero(rows / 2), zero(rows - 1)) else {
            return;
        };
        if !middle && !last {
            return;
        }
        self.resources.unwritten_frames += 1;
        let said = |zero: bool| if zero { "zero" } else { "written" };
        // The command buffer making this upload is already tracked.
        let in_flight = self.queue.in_flight_count().saturating_sub(1);
        self.note_memory(alloc::format!(
            "VIDEO FRAME UNWRITTEN surface={} seed={} {format:?} {width}x{height}: a command \
             buffer names it with its chroma's middle row {} and last row {} in guest memory, \
             {in_flight} command buffers in flight",
            note.surface,
            note.seed,
            said(middle),
            said(last),
        ));
    }

    /// Whether texture `root`'s aligned copies hold its rows once a command
    /// buffer that wrote it ends, `written` the textures whose copies its
    /// end copies back into their rows: such a texture, or an
    /// extended-range one, whose passes encode the rows and refresh the
    /// copies from them after.
    fn holds_rows_at_end(&self, root: TextureId, written: &[TextureId]) -> bool {
        written.contains(&root) || self.has_extended_planes(root)
    }

    /// The copies that refresh an extended-range IOSurface texture's
    /// planes' aligned copies after a pass encodes the planes: the first
    /// plane's and the second's.
    pub(in crate::metal::device) fn plane_refreshes(&self, id: TextureId) -> [Option<RowCopy>; 2] {
        let mut refreshes = [None; 2];
        let Some(copies) = self.resources.aligned_copies.get(&id.0) else {
            return refreshes;
        };
        let Ok(texture) = self.resources.textures.get(id.0) else {
            return refreshes;
        };
        for copy in copies.iter().filter(|copy| !copy.device) {
            if Some(copy.rows.image) == texture.image {
                refreshes[0] = Some(copy.rows);
            } else if Some(copy.rows.image) == texture.second_plane {
                refreshes[1] = Some(copy.rows);
            }
        }
        refreshes
    }

    /// Whether texture `id` keeps a device copy of its planes that holds
    /// their rows as of the surface's seed last reported: filled, and not
    /// written for the CPU by the service since.
    pub(in crate::metal::device) fn device_copy_holds_rows(&self, id: TextureId) -> bool {
        let pending =
            |serial| self.backend.can_refuse_in_background() && self.queue.pending(serial);
        let mut copies = self
            .resources
            .aligned_copies
            .get(&id.0)
            .into_iter()
            .flatten()
            .filter(|copy| copy.device)
            .peekable();
        copies.peek().is_some()
            && copies.all(|copy| {
                !copy.rows_written.needs_upload(pending)
                    && matches!(
                        copy.refresh,
                        Refresh::Changed {
                            filled: Some(fill),
                            ..
                        } if !pending(fill.serial)
                    )
            })
    }

    /// Whether a pass needs to refresh a device plane before using it. It
    /// can share the submission's opening upload or a confirmed fill.
    pub(in crate::metal::device) fn plane_copy_needs_refresh(
        &self,
        id: TextureId,
        note: SurfaceNote,
        rows: RowCopy,
        leading: &[CopyFill],
    ) -> bool {
        if leading
            .iter()
            .any(|fill| fill.texture == id.0 && fill.image == rows.image)
        {
            return false;
        }
        let pending =
            |serial| self.backend.can_refuse_in_background() && self.queue.pending(serial);
        !self.resources.aligned_copies.get(&id.0).into_iter().flatten().any(|copy| {
            copy.rows == rows
                && !copy.rows_written.needs_upload(pending)
                && matches!(
                    copy.refresh,
                    Refresh::Changed { surface: Some(surface), filled: Some(fill) }
                        if surface == note.surface && fill.seed == note.seed && !pending(fill.serial)
                )
        })
    }

    /// A submitted XR10 pass may update the rows before its command buffer's
    /// alias refreshes can run. Mark the copies for a refill.
    pub(in crate::metal::device) fn dirty_plane_aliases(
        &mut self,
        written: impl Fn(Option<u32>, RowCopy) -> bool,
    ) {
        for copy in self.resources.aligned_copies.values_mut().flatten() {
            if let Refresh::Changed { surface, .. } = copy.refresh
                && written(surface, copy.rows)
            {
                copy.rows_written = RowsWritten::Dirty;
            }
        }
    }

    /// The last accepted XR10 store establishes its own copies immediately,
    /// even if the end of its command buffer is still held.
    pub(in crate::metal::device) fn submitted_plane_write(
        &mut self,
        serial: u64,
        note: SurfaceNote,
        rows: [Option<RowCopy>; 2],
    ) {
        let Some(copies) = note
            .texture
            .and_then(|id| self.resources.aligned_copies.get_mut(&id.0))
        else {
            return;
        };
        for copy in copies
            .iter_mut()
            .filter(|copy| rows.contains(&Some(copy.rows)))
        {
            // If the copy already held the rows, a store keeps it current
            // whether the segment runs or is refused: it writes both.
            if copy.rows_written == RowsWritten::Dirty
                || !matches!(copy.refresh,
                    Refresh::Changed { surface: Some(surface), filled: Some(fill) }
                        if surface == note.surface && fill.seed == note.seed
                )
            {
                copy.refresh = Refresh::Changed {
                    surface: Some(note.surface),
                    filled: Some(Fill {
                        seed: note.seed,
                        serial,
                    }),
                };
            }
            if copy.rows_written == RowsWritten::Dirty {
                copy.rows_written = RowsWritten::Submitted {
                    serial,
                    writeback: true,
                };
            }
        }
    }

    /// The copies between an extended-range IOSurface texture's device
    /// copy and its planes' rows: the first plane's and the second's.
    pub(in crate::metal::device) fn device_copy_rows(&self, id: TextureId) -> [Option<RowCopy>; 2] {
        let mut refreshes = [None; 2];
        for (slot, copy) in self
            .resources
            .aligned_copies
            .get(&id.0)
            .into_iter()
            .flatten()
            .filter(|copy| copy.device)
            .enumerate()
            .take(2)
        {
            refreshes[slot] = Some(copy.rows);
        }
        refreshes
    }

    /// Writes `region` of an aligned copy's texture from tightly packed
    /// `bytes` into its rows, which the next commit copies into it.
    /// `Ok(false)` for a texture without an aligned copy.
    pub(super) fn write_aligned_rows(
        &mut self,
        id: TextureId,
        region: &BufferImageCopy,
        source: &super::SourceRows<'_>,
    ) -> Result<bool> {
        let bytes = source.packed();
        let Some((memory, rows)) = self.aligned_rows(id, region, bytes.len())? else {
            return Ok(false);
        };
        for (offset, packed) in rows {
            self.backend.write_memory(memory, offset, &bytes[packed])?;
        }
        // The next command buffer copies the rows again into its copies and
        // those of other textures over the same surface.
        let surfaces: Vec<u32> = self
            .resources
            .aligned_copies
            .get(&id.0)
            .into_iter()
            .flatten()
            .filter_map(|copy| match copy.refresh {
                Refresh::Changed { surface, .. } => surface,
                Refresh::Always => None,
            })
            .collect();
        for (texture, copies) in &mut self.resources.aligned_copies {
            for copy in copies {
                let over = match copy.refresh {
                    Refresh::Changed { surface, .. } => {
                        *texture == id.0 || surface.is_some_and(|known| surfaces.contains(&known))
                    }
                    Refresh::Always => false,
                };
                if over {
                    copy.rows_written = RowsWritten::Dirty;
                }
            }
        }
        Ok(true)
    }

    /// Reads `region` of an aligned copy's texture into tightly packed
    /// `bytes` from its rows. `Ok(false)` for a texture without an aligned
    /// copy.
    pub(super) fn read_aligned_rows(
        &mut self,
        id: TextureId,
        region: &BufferImageCopy,
        bytes: &mut [u8],
    ) -> Result<bool> {
        let Some((memory, rows)) = self.aligned_rows(id, region, bytes.len())? else {
            return Ok(false);
        };
        for (offset, packed) in rows {
            self.backend
                .read_memory(memory, offset, &mut bytes[packed])?;
        }
        Ok(true)
    }

    /// The rows' memory and each row of `region` in it, with its bytes in
    /// a packed copy of `length` bytes; `None` for a texture without an
    /// aligned copy. Only formats whose texels the rows hold as the image
    /// does are copied.
    #[allow(clippy::type_complexity)]
    fn aligned_rows(
        &self,
        id: TextureId,
        region: &BufferImageCopy,
        length: usize,
    ) -> Result<Option<(Memory, Vec<(u64, core::ops::Range<usize>)>)>> {
        if !self.resources.aligned_copies.contains_key(&id.0) {
            return Ok(None);
        }
        let texture = self.resources.textures.get(id.0)?;
        let copy = self
            .resources
            .aligned_copies
            .get(&id.0)
            .and_then(|copies| {
                copies
                    .iter()
                    .find(|copy| Some(copy.rows.image) == texture.image)
            })
            .ok_or(Error::Invalid(
                "the texture's image is not its aligned copy",
            ))?;
        if !matches!(
            texture.descriptor.pixel_format.describe().encoding(),
            Encoding::Exact
        ) {
            return Err(Error::Unsupported(
                "CPU copies of converted formats in rows the GPU cannot address in place",
            ));
        }
        let [x, y, _] = region.offset;
        let [width, height, depth] = region.extent;
        let (x, y) = (
            u64::try_from(x).map_err(|_| Error::Invalid("negative region origin"))?,
            u64::try_from(y).map_err(|_| Error::Invalid("negative region origin"))?,
        );
        let row_bytes = u64::from(width) * copy.texel_bytes;
        let rows = u64::from(height) * u64::from(depth.max(1));
        let packed = row_bytes
            .checked_mul(rows)
            .and_then(|bytes| usize::try_from(bytes).ok())
            .ok_or(Error::Invalid("the region overflows"))?;
        if packed > length {
            return Err(Error::Invalid("the bytes end before the region"));
        }
        let ranges = (0..u64::from(height))
            .map(|row| {
                let offset = copy.place + (y + row) * copy.bytes_per_row + x * copy.texel_bytes;
                let start = (row * row_bytes) as usize;
                (offset, start..start + row_bytes as usize)
            })
            .collect();
        Ok(Some((copy.rows_memory, ranges)))
    }
}

#[cfg(test)]
mod tests;
