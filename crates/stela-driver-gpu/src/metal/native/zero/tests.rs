use super::{
    BufferFill, Chunk, FILL_ALIGN, Fill, Unzeroed, ViewRange, Zeroing, first_writes, split,
};
use crate::metal::{
    native::blocks::{Blocks, Candidate, Needs, Place, Purpose, Resident, Source, Tiling},
    pass::ClearValue,
    vulkan::{
        AttachmentLoadOp, AttachmentStoreOp, Format, ImageAspects, ImageCreate, ImageTiling,
        ImageType, ImageUsage, SampleCounts,
        command::{Attachment, BufferImageCopy, Command, ImageCopy, Rendering, Subresource},
        object::{Buffer, Image, ImageInfo, ImageView, SubresourceRange},
    },
};
use alloc::{collections::BTreeMap, vec, vec::Vec};
use ash::vk::{self, Handle};

const MIB: u64 = 1 << 20;
const BLOCK: u64 = 16 * MIB;

/// Memory as bytes: a new allocation holds what VRAM the kernel does not
/// clear holds, never zero.
#[derive(Default)]
struct Bytes {
    memories: BTreeMap<u32, Vec<u8>>,
    next: u32,
}

impl Source for Bytes {
    type Memory = u32;
    type Error = ();

    fn allocate(&mut self, _: u32, size: u64, _: Purpose) -> Result<u32, ()> {
        self.next += 1;
        self.memories.insert(self.next, vec![0xee; size as usize]);
        Ok(self.next)
    }

    fn free(&mut self, memory: u32) {
        self.memories.remove(&memory);
    }
}

/// One client's view of the device's blocks, as the native backend hands
/// them out: a buffer's place is filled with zero before the next
/// submission, through the fill buffer over its block.
struct Device {
    blocks: Blocks<u32>,
    bytes: Bytes,
    zeroing: Zeroing,
}

impl Device {
    fn new() -> Self {
        Self {
            blocks: Blocks::new(1024),
            bytes: Bytes::default(),
            zeroing: Zeroing::new(1 << 32, |_| {}),
        }
    }

    fn place(&mut self, size: u64, tiling: Tiling) -> Place {
        let needs = Needs {
            size,
            alignment: 256,
            tiling,
            own: false,
        };
        let candidate = Candidate {
            memory_type: 0,
            block_bytes: BLOCK,
            placed_bytes: BLOCK / 2,
            atom: 1,
        };
        let resident = self
            .blocks
            .allocate(&mut self.bytes, needs, false, &[candidate]);
        let Ok(Resident::Placed(place)) = resident else {
            panic!("not placed: {resident:?}");
        };
        let memory = self.blocks.memory(place.block).unwrap().0;
        let raw = u64::from(memory);
        self.zeroing.insert_chunks(
            raw,
            vec![Chunk {
                buffer: vk::Buffer::from_raw(raw << 8),
                start: 0,
                len: BLOCK,
            }],
        );
        place
    }

    fn new_buffer(&mut self, size: u64) -> Place {
        let place = self.place(size, Tiling::Linear);
        let memory = self.blocks.memory(place.block).unwrap().0;
        self.zeroing.fill(
            vk::DeviceMemory::from_raw(u64::from(memory)),
            place.offset,
            place.size,
        );
        place
    }

    fn bytes(&mut self, place: Place) -> &mut [u8] {
        let memory = self.blocks.memory(place.block).unwrap().0;
        let bytes = self.bytes.memories.get_mut(&memory).unwrap();
        &mut bytes[place.offset as usize..(place.offset + place.size) as usize]
    }

    /// Runs the next submission's zero fills.
    fn submit(&mut self) {
        let pending = core::mem::take(&mut self.zeroing.pending);
        for fill in self.zeroing.buffer_fills(&pending) {
            let memory = (fill.buffer.as_raw() >> 8) as u32;
            let bytes = self.bytes.memories.get_mut(&memory).unwrap();
            bytes[fill.offset as usize..(fill.offset + fill.size) as usize].fill(0);
        }
    }
}

fn info(format: Format, extent: [u32; 3], levels: u32, layers: u32) -> ImageInfo {
    ImageInfo {
        flags: ImageCreate::EMPTY,
        image_type: if extent[2] > 1 {
            ImageType::D3
        } else {
            ImageType::D2
        },
        format,
        extent,
        mip_levels: levels,
        array_layers: layers,
        samples: SampleCounts::C1,
        tiling: ImageTiling::Optimal,
        usage: ImageUsage::TRANSFER_DST,
        view_formats: Vec::new(),
        linear: None,
    }
}

fn color(level: u32, first: u32, count: u32) -> Subresource {
    Subresource {
        aspects: ImageAspects::COLOR,
        mip_level: level,
        base_array_layer: first,
        layer_count: count,
    }
}

#[test]
fn a_freed_range_reads_zero_as_another_client_s_new_buffer() {
    let mut device = Device::new();
    // The first client's buffer, written and freed.
    let first = device.new_buffer(MIB);
    device.submit();
    device.bytes(first).fill(0xa5);
    assert!(device.blocks.release(&mut device.bytes, first));
    // Another client's buffer takes the same range, and a larger one too.
    let second = device.new_buffer(MIB / 2);
    let third = device.new_buffer(3 * MIB);
    assert_eq!(second.offset, first.offset, "first fit reuses the range");
    assert!(device.bytes(second).iter().any(|&byte| byte != 0));
    device.submit();
    assert!(device.bytes(second).iter().all(|&byte| byte == 0));
    assert!(device.bytes(third).iter().all(|&byte| byte == 0));
}

#[test]
fn a_new_block_s_buffer_reads_zero() {
    let mut device = Device::new();
    let place = device.new_buffer(4096);
    assert!(device.bytes(place).iter().all(|&byte| byte == 0xee));
    device.submit();
    assert!(device.bytes(place).iter().all(|&byte| byte == 0));
}

#[test]
fn freeing_memory_drops_its_pending_fills() {
    let mut zeroing = Zeroing::new(1 << 32, |_| {});
    let chunk = Chunk {
        buffer: vk::Buffer::from_raw(70),
        start: 0,
        len: FILL_ALIGN,
    };
    zeroing.insert_chunks(7, vec![chunk]);
    zeroing.insert_chunks(8, Vec::new());
    zeroing.fill(vk::DeviceMemory::from_raw(7), 0, 4096);
    zeroing.fill(vk::DeviceMemory::from_raw(8), 0, 4096);
    assert_eq!(zeroing.release(7), [chunk]);
    assert_eq!(
        zeroing.pending.fills,
        [Fill {
            memory: 8,
            offset: 0,
            size: 4096
        }]
    );
    assert_eq!(zeroing.release(7), []);
}

#[test]
fn memory_without_fill_buffers_is_reported_once() {
    use core::sync::atomic::{AtomicUsize, Ordering};
    static REPORTS: AtomicUsize = AtomicUsize::new(0);
    let mut zeroing = Zeroing::new(1 << 32, |_| {
        REPORTS.fetch_add(1, Ordering::Relaxed);
    });
    zeroing.fill(vk::DeviceMemory::from_raw(3), 0, 4096);
    zeroing.fill(vk::DeviceMemory::from_raw(4), 0, 4096);
    assert!(zeroing.pending.fills.is_empty());
    assert_eq!(REPORTS.load(Ordering::Relaxed), 1);
}

#[test]
fn fills_split_across_chunks_and_cover_the_whole_range() {
    let chunks = [
        Chunk {
            buffer: vk::Buffer::from_raw(1),
            start: 0,
            len: 4 * FILL_ALIGN,
        },
        Chunk {
            buffer: vk::Buffer::from_raw(2),
            start: 4 * FILL_ALIGN,
            len: 2 * FILL_ALIGN,
        },
    ];
    let fill = Fill {
        memory: 9,
        offset: 3 * FILL_ALIGN,
        size: 2 * FILL_ALIGN + 6,
    };
    assert_eq!(
        split(&fill, &chunks),
        [
            BufferFill {
                buffer: vk::Buffer::from_raw(1),
                offset: 3 * FILL_ALIGN,
                size: FILL_ALIGN,
            },
            BufferFill {
                buffer: vk::Buffer::from_raw(2),
                offset: 0,
                size: FILL_ALIGN + 8,
            },
        ]
    );
}

#[test]
fn dedicated_buffers_fill_whole_through_themselves() {
    let mut zeroing = Zeroing::new(1 << 32, |_| {});
    zeroing.pending.buffers.push(vk::Buffer::from_raw(5));
    let pending = core::mem::take(&mut zeroing.pending);
    assert_eq!(
        zeroing.buffer_fills(&pending),
        [BufferFill {
            buffer: vk::Buffer::from_raw(5),
            offset: 0,
            size: vk::WHOLE_SIZE,
        }]
    );
}

/// A private texture in a freed range is cleared whole when the next
/// submission reads it first.
#[test]
fn a_private_texture_in_a_freed_range_is_cleared_before_a_read() {
    let mut device = Device::new();
    let buffer = device.new_buffer(MIB);
    device.submit();
    device.bytes(buffer).fill(0xa5);
    device.blocks.release(&mut device.bytes, buffer);
    let place = device.place(64 * 64 * 4, Tiling::Optimal);
    assert!(device.bytes(place).iter().any(|&byte| byte != 0));
    let image = Unzeroed::new(&info(Format::R8G8B8A8Unorm, [64, 64, 1], 3, 2));
    let mut images = BTreeMap::from([(5, image)]);
    let read = [Command::CopyImageToBuffer {
        src: Image(5),
        dst: Buffer(1),
        region: copy(color(0, 0, 1), [64, 64, 1]),
    }];
    first_writes(&read, &BTreeMap::new(), &mut images);
    assert!(images[&5].all_stale());
    assert_eq!(images[&5].stale_runs().len(), 3, "every level, both layers");
}

fn copy(subresource: Subresource, extent: [u32; 3]) -> BufferImageCopy {
    BufferImageCopy {
        buffer_offset: 0,
        buffer_row_length: 0,
        buffer_image_height: 0,
        subresource,
        offset: [0; 3],
        extent,
    }
}

/// Shared and managed textures the host copies to: a partial write or a
/// read zeroes the subresources it reaches first; a whole write needs none.
#[test]
fn host_copies_zero_what_they_do_not_write_whole() {
    let mut image = Unzeroed::new(&info(Format::R8G8B8A8Unorm, [16, 8, 1], 2, 2));
    assert!(image.whole(color(0, 0, 2), [0; 3], [16, 8, 1]));
    assert!(!image.whole(color(0, 0, 1), [0; 3], [8, 8, 1]));
    image.write(color(0, 0, 1), [0; 3], [16, 8, 1]);
    assert_eq!(image.stale_in(color(0, 0, 2)), [(0, 1)]);
    assert_eq!(image.stale_in(color(1, 0, 2)), [(1, 0), (1, 1)]);
    image.written(1, 0);
    assert_eq!(image.stale_in(color(1, 0, 1)), []);
    assert_eq!(
        image
            .stale_runs()
            .into_iter()
            .map(|run| (run.level, run.layers))
            .collect::<Vec<_>>(),
        [(0, 1..2), (1, 1..2)]
    );
}

fn attachment(view: u64, load_op: AttachmentLoadOp, store_op: AttachmentStoreOp) -> Attachment {
    Attachment {
        view: ImageView(view),
        resolve: None,
        load_op,
        store_op,
        clear: ClearValue::Float([0.0; 4]),
    }
}

fn rendering(extent: [u32; 2], color: Vec<Option<Attachment>>) -> Rendering {
    Rendering {
        extent,
        layer_count: 1,
        color,
        depth: None,
        stencil: None,
        note: 0,
    }
}

fn view(image: u64, aspects: ImageAspects, level: u32) -> ViewRange {
    ViewRange {
        image,
        range: SubresourceRange {
            aspects,
            base_mip_level: level,
            level_count: 1,
            base_array_layer: 0,
            layer_count: 1,
        },
    }
}

/// A recycled render target whose first use is a pass that clears and
/// stores it whole needs no clear of its own.
#[test]
fn a_leading_clear_pass_overwrites_its_attachments() {
    let views = BTreeMap::from([
        (10, view(1, ImageAspects::COLOR, 0)),
        (11, view(2, ImageAspects::COLOR, 0)),
        (12, view(3, ImageAspects::COLOR, 0)),
        (13, view(4, ImageAspects::COLOR, 0)),
    ]);
    let target = || Unzeroed::new(&info(Format::R8G8B8A8Unorm, [32, 16, 1], 1, 1));
    let mut images: BTreeMap<_, _> = (1..=4).map(|image| (image, target())).collect();
    let pass = rendering(
        [32, 16],
        vec![
            Some(attachment(
                10,
                AttachmentLoadOp::Clear,
                AttachmentStoreOp::Store,
            )),
            Some(attachment(
                11,
                AttachmentLoadOp::Load,
                AttachmentStoreOp::Store,
            )),
            Some(attachment(
                12,
                AttachmentLoadOp::DontCare,
                AttachmentStoreOp::Store,
            )),
            Some(attachment(
                13,
                AttachmentLoadOp::Clear,
                AttachmentStoreOp::DontCare,
            )),
        ],
    );
    first_writes(&[Command::BeginRendering(pass)], &views, &mut images);
    assert!(images[&1].stale_runs().is_empty(), "cleared and stored");
    for image in 2..=4 {
        assert!(images[&image].all_stale(), "image {image} may expose bytes");
    }
}

#[test]
fn a_clear_pass_over_part_of_a_level_or_after_a_draw_overwrites_nothing() {
    let views = BTreeMap::from([(10, view(1, ImageAspects::COLOR, 0))]);
    let target = Unzeroed::new(&info(Format::R8G8B8A8Unorm, [32, 16, 1], 1, 1));
    let cleared = || {
        rendering(
            [32, 16],
            vec![Some(attachment(
                10,
                AttachmentLoadOp::Clear,
                AttachmentStoreOp::Store,
            ))],
        )
    };
    let mut images = BTreeMap::from([(1, target.clone())]);
    let mut part = cleared();
    part.extent = [16, 16];
    first_writes(&[Command::BeginRendering(part)], &views, &mut images);
    assert!(images[&1].all_stale());

    let mut images = BTreeMap::from([(1, target)]);
    let commands = [
        Command::Dispatch([1, 1, 1]),
        Command::BeginRendering(cleared()),
    ];
    first_writes(&commands, &views, &mut images);
    assert!(images[&1].all_stale(), "the dispatch may read the target");
}

#[test]
fn a_depth_stencil_target_needs_both_aspects_cleared() {
    let views = BTreeMap::from([
        (10, view(1, ImageAspects::DEPTH, 0)),
        (11, view(1, ImageAspects::STENCIL, 0)),
    ]);
    let target = Unzeroed::new(&info(Format::D32SfloatS8Uint, [8, 8, 1], 1, 1));
    let clear = |view| attachment(view, AttachmentLoadOp::Clear, AttachmentStoreOp::Store);
    let mut depth_only = rendering([8, 8], Vec::new());
    depth_only.depth = Some(clear(10));
    let mut images = BTreeMap::from([(1, target.clone())]);
    first_writes(
        &[Command::BeginRendering(depth_only.clone())],
        &views,
        &mut images,
    );
    assert!(images[&1].all_stale());

    let mut both = depth_only;
    both.stencil = Some(clear(11));
    let mut images = BTreeMap::from([(1, target)]);
    first_writes(&[Command::BeginRendering(both)], &views, &mut images);
    assert!(images[&1].stale_runs().is_empty());
}

#[test]
fn whole_copies_overwrite_and_a_read_first_keeps_the_clear() {
    let mut images = BTreeMap::from([
        (
            1,
            Unzeroed::new(&info(Format::R8G8B8A8Unorm, [16, 16, 1], 2, 1)),
        ),
        (
            2,
            Unzeroed::new(&info(Format::R8G8B8A8Unorm, [16, 16, 1], 1, 1)),
        ),
    ]);
    let commands = [
        // Level 0 whole, level 1 in part.
        Command::CopyBufferToImage {
            src: Buffer(9),
            dst: Image(1),
            region: copy(color(0, 0, 1), [16, 16, 1]),
        },
        Command::CopyBufferToImage {
            src: Buffer(9),
            dst: Image(1),
            region: copy(color(1, 0, 1), [4, 8, 1]),
        },
        // Image 2 is read, then written whole.
        Command::CopyImage {
            src: Image(2),
            dst: Image(2),
            regions: vec![ImageCopy {
                src: color(0, 0, 1),
                src_offset: [0; 3],
                dst: color(0, 0, 1),
                dst_offset: [0; 3],
                extent: [16, 16, 1],
            }],
        },
    ];
    first_writes(&commands, &BTreeMap::new(), &mut images);
    assert_eq!(
        images[&1]
            .stale_runs()
            .into_iter()
            .map(|run| run.level)
            .collect::<Vec<_>>(),
        [1]
    );
    assert!(images[&2].all_stale());
}

#[test]
fn layer_ranges_past_the_image_are_clamped() {
    let mut image = Unzeroed::new(&info(Format::R8G8B8A8Unorm, [4, 4, 1], 1, 3));
    image.write(color(0, 1, u32::MAX), [0; 3], [4, 4, 1]);
    assert_eq!(image.stale_in(color(0, 0, u32::MAX)), [(0, 0)]);
}

/// The tightly packed bytes of `rows` texel rows from `y`, full width, of a
/// format with `block` (width, height, bytes) blocks.
fn packed(width: u32, y: u32, rows: u32, block: (u32, u32, u64)) -> u64 {
    let (bw, bh, bytes) = block;
    let block_rows = (y + rows).div_ceil(bh) - y / bh;
    u64::from(block_rows) * u64::from(width.div_ceil(bw)) * bytes
}

#[test]
fn small_subresources_zero_in_one_memcpy() {
    use super::{HOST_ZERO_MEMCPY_BYTES, HostZero, host_zero};
    assert_eq!(
        host_zero(1024 * 1024 * 4, [1024, 1024, 1]),
        HostZero::Memcpy { bytes: 4 << 20 }
    );
    assert_eq!(
        host_zero(HOST_ZERO_MEMCPY_BYTES, [2048, 512, 1]),
        HostZero::Memcpy {
            bytes: HOST_ZERO_MEMCPY_BYTES as usize
        }
    );
    // A tall, narrow image whose strip would be no smaller stays whole.
    assert_eq!(
        host_zero(8 << 20, [1 << 16, 32, 1]),
        HostZero::Memcpy { bytes: 8 << 20 }
    );
}

#[test]
fn only_strips_and_small_subresources_use_the_kept_zeros() {
    use super::{HostZero, host_zero};
    // A small whole copy and a large image's strips reuse the kept buffer.
    assert!(host_zero(4 << 20, [1024, 1024, 1]).kept());
    let strips = host_zero(64 << 20, [4096, 4096, 1]);
    assert!(matches!(strips, HostZero::Strips { .. }) && strips.kept());
    // A short, wide image is one whole copy too large to keep: 16384x128
    // RGBA32F, 32 MiB, whose 120-row strip would be no smaller.
    let wide = host_zero(32 << 20, [16384, 128, 1]);
    assert_eq!(wide, HostZero::Memcpy { bytes: 32 << 20 });
    assert!(!wide.kept());
}

#[test]
fn the_kept_zeros_never_grow_past_a_small_subresource() {
    use super::{
        HOST_ZERO_MEMCPY_BYTES, HOST_ZERO_STRIP_BYTES, HOST_ZERO_STRIP_ROWS, HostZero, host_zero,
    };
    // 16384x16384 RGBA32F, 4 GiB: one strip of 120 rows of 256 KiB, plus
    // the tallest block's rows, is 33 MiB, which the copy takes on its own
    // and lets go of after it.
    let wide = host_zero(16384 * 16 * 16384, [16384, 16384, 1]);
    assert_eq!(
        wide,
        HostZero::Strips {
            rows: HOST_ZERO_STRIP_ROWS,
            bytes: 16384 * 16 * 132
        }
    );
    assert!(!wide.kept());
    // Whatever the width, kept strips stay within a tenth over the strip
    // budget (the tallest block's rows on 120 or more), and the kept buffer
    // within a small subresource's whole copy.
    for texel in [1, 4, 8, 16] {
        for width in [1000, 4096, 4099, 8192, 16384] {
            let plan = host_zero(u64::from(width) * texel * 16384, [width, 16384, 1]);
            let HostZero::Strips { bytes, .. } = plan else {
                panic!("{width}x16384 of {texel}: {plan:?}");
            };
            if plan.kept() {
                assert!(bytes as u64 <= HOST_ZERO_STRIP_BYTES * 11 / 10, "{plan:?}");
            }
            assert_eq!(plan.kept(), bytes as u64 <= HOST_ZERO_MEMCPY_BYTES);
        }
    }
}

#[test]
fn a_narrow_image_zeroes_in_strips_of_as_many_rows_as_fit_the_budget() {
    use super::{HostZero, host_zero};
    // 1024x16384 RGBA8: 4 KiB rows, 480 of them under 2 MiB.
    let plan = host_zero(64 << 20, [1024, 16384, 1]);
    assert_eq!(
        plan,
        HostZero::Strips {
            rows: 480,
            bytes: 4096 * 492
        }
    );
    assert!(plan.kept());
}

#[test]
fn a_strip_of_a_3d_image_covers_one_slice_not_its_rows() {
    use super::{HostZero, host_zero};
    // 16384x16x16 RGBA32F, 64 MiB: a strip is one 16-row slice, 4 MiB, plus
    // the tallest block's rows, not 120 rows of 256 KiB.
    let plan = host_zero(16384 * 16 * 16 * 16, [16384, 16, 16]);
    assert_eq!(
        plan,
        HostZero::Strips {
            rows: 120,
            bytes: 16384 * 16 * (16 + 12)
        }
    );
}

#[test]
fn strips_cover_a_slice_on_their_rows_and_the_last_reaches_its_edge() {
    use super::strips;
    assert_eq!(
        strips(120, 300).collect::<Vec<_>>(),
        [(0, 120), (120, 120), (240, 60)]
    );
    assert_eq!(strips(480, 480).collect::<Vec<_>>(), [(0, 480)]);
    assert_eq!(strips(120, 7).collect::<Vec<_>>(), [(0, 7)]);
    assert_eq!(strips(120, 0).count(), 0);
}

#[test]
fn a_64_mib_upload_zeroes_in_strips_of_about_2_mib() {
    use super::{HOST_ZERO_STRIP_ROWS, HostZero, host_zero};
    // 4096x4096 RGBA8: Stela's heap failed this as one 64 MiB buffer.
    let plan = host_zero(64 << 20, [4096, 4096, 1]);
    assert_eq!(
        plan,
        HostZero::Strips {
            rows: HOST_ZERO_STRIP_ROWS,
            bytes: 16384 * 132
        }
    );
}

#[test]
fn every_strip_fits_the_zero_buffer_for_block_formats() {
    use super::{HostZero, host_zero, strips};
    // (block width, height, bytes): RGBA8, RGBA32F, BC1, BC7, ASTC 5x5,
    // 6x6, 10x10 and 12x12, 2-row and 8-row blocks.
    let blocks = [
        (1, 1, 4),
        (1, 1, 16),
        (4, 4, 8),
        (4, 4, 16),
        (5, 5, 16),
        (6, 6, 16),
        (10, 10, 16),
        (12, 12, 16),
        (2, 2, 8),
        (8, 8, 16),
    ];
    for block in blocks {
        for (width, height, depth) in [
            (4096, 4096, 1),
            (4099, 4097, 1),
            (8191, 2053, 1),
            (1027, 1301, 7),
            (16384, 777, 1),
            (16384, 16, 16),
            (4099, 37, 9),
            (1000, 9001, 1),
            (333, 16384, 1),
        ] {
            // A subresource stored tightly: the smallest memcpy size there is.
            let slice = packed(width, 0, height, block);
            let size = slice * u64::from(depth);
            match host_zero(size, [width, height, depth]) {
                HostZero::Memcpy { bytes } => assert!(bytes as u64 >= size),
                HostZero::Strips { rows, bytes } => {
                    assert_eq!(rows % 120, 0);
                    assert_eq!(rows % block.1, 0, "{block:?}");
                    let mut end = 0;
                    for (y, strip) in strips(rows, height) {
                        // Each strip starts on a block row.
                        assert_eq!((y, y % block.1), (end, 0), "{block:?}");
                        let need = packed(width, y, strip, block);
                        assert!(
                            need <= bytes as u64,
                            "{block:?} {width}x{height}x{depth} at row {y}: {need} > {bytes}"
                        );
                        end = y + strip;
                    }
                    assert_eq!(end, height);
                    assert!((bytes as u64) < size);
                }
            }
        }
    }
}

#[test]
fn reserved_zeros_only_grow_and_stay_zero() {
    use super::reserve_zeros;
    let mut zeros = Vec::new();
    reserve_zeros(&mut zeros, 100).unwrap();
    assert_eq!(zeros.len(), 100);
    reserve_zeros(&mut zeros, 10).unwrap();
    assert_eq!(zeros.len(), 100);
    reserve_zeros(&mut zeros, 300).unwrap();
    assert!(zeros.len() == 300 && zeros.iter().all(|&b| b == 0));
    // An impossible size fails instead of aborting.
    assert!(reserve_zeros(&mut zeros, usize::MAX).is_err());
}
