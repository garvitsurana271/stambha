use super::*;
use crate::metal::{
    abi::{
        CpuCacheMode, HazardTrackingMode, LoadAction, MultisampleDepthResolveFilter,
        MultisampleStencilResolveFilter, ResourceOptions, StorageMode, StoreAction,
        StoreActionOptions, SwizzleChannels, TextureType, VisibilityResultType,
    },
    command_buffer::blit::Region,
    device::{
        BufferId,
        fixture::{TestDevice, device},
        queue::{AttachmentRequest, RenderPassRequest},
        resources::Strides,
    },
    pipeline::MAX_COLOR_ATTACHMENTS,
    pixel_format::PixelFormat,
    resource::TextureDescriptor,
};

fn shared() -> ResourceOptions {
    ResourceOptions {
        cpu_cache_mode: CpuCacheMode::DefaultCache,
        storage_mode: StorageMode::Shared,
        hazard_tracking_mode: HazardTrackingMode::Default,
    }
}

fn descriptor(
    pixel_format: PixelFormat,
    width: u64,
    height: u64,
    usage: TextureUsage,
) -> TextureDescriptor {
    TextureDescriptor {
        texture_type: TextureType::D2,
        pixel_format,
        width,
        height,
        depth: 1,
        mipmap_level_count: 1,
        sample_count: 1,
        array_length: 1,
        options: shared(),
        usage,
        swizzle: SwizzleChannels::IDENTITY,
    }
}

fn pass(texture: TextureId, load_action: LoadAction) -> RenderPassRequest {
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
        clear: [0.0; 4],
        surface: None,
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

/// The copies between rows and aligned copies in the last submission's
/// first segment, in order: `true` into the copy, `false` back into the
/// rows, with each region's offset, row length and extent.
fn row_copies(device: &mut TestDevice) -> Vec<(bool, u64, u32, [u32; 3])> {
    device
        .backend()
        .submissions
        .last()
        .unwrap()
        .iter()
        .flat_map(|segment| segment.commands.iter())
        .filter_map(|command| match command {
            Command::CopyBufferToImage { region, .. } => Some((
                true,
                region.buffer_offset,
                region.buffer_row_length,
                region.extent,
            )),
            Command::CopyImageToBuffer { region, .. } => Some((
                false,
                region.buffer_offset,
                region.buffer_row_length,
                region.extent,
            )),
            _ => None,
        })
        .collect()
}

fn commit_empty(device: &mut TestDevice) {
    let commands = device.new_command_buffer();
    device.commit(commands).unwrap();
}

fn commit_pass(device: &mut TestDevice, texture: TextureId, load: LoadAction) {
    let mut commands = device.new_command_buffer();
    device
        .begin_render(&mut commands, &pass(texture, load))
        .unwrap();
    commands.end_encoding(&mut device.resolver()).unwrap();
    device.commit(commands).unwrap();
}

fn buffer(device: &mut TestDevice, length: u64) -> BufferId {
    device.new_buffer(length, shared()).unwrap()
}

fn video_frame(device: &mut TestDevice) -> TextureId {
    let buffer = buffer(device, 4 << 20);
    let surface = descriptor(
        PixelFormat::Ycbcr8_420_2p,
        1920,
        1080,
        TextureUsage::SHADER_READ,
    );
    let planes = [
        PlaneLayout {
            offset: 0,
            bytes_per_row: 1920,
        },
        PlaneLayout {
            offset: 2 << 20,
            bytes_per_row: 1920,
        },
    ];
    device
        .new_two_plane_texture(buffer, &surface, planes, u32::from_be_bytes(*b"420v"))
        .unwrap()
}

#[test]
fn a_held_seed_report_does_not_make_a_video_frame_current() {
    let mut device = device();
    let frame = video_frame(&mut device);
    let note = SurfaceNote {
        texture: Some(frame),
        surface: 42,
        seed: 1,
    };
    let event = device.new_event().unwrap();
    let semaphore = device.event_semaphore(event).unwrap();
    let mut waiting = device.new_command_buffer();
    waiting
        .encode_wait_for_event(&mut device.resolver(), semaphore, 1)
        .unwrap();
    waiting.seeds.push(note);
    device.commit_on(1, 1, waiting).unwrap();
    assert!(device.backend().submissions.is_empty());

    // A different Metal queue can sample it indirectly before the first runs.
    let mut reading = device.new_command_buffer();
    reading.seeds.push(note);
    device.commit_on(1, 2, reading).unwrap();
    assert_eq!(row_copies(&mut device).len(), 2);

    device.set_signaled_value(event, 1).unwrap();
    assert_eq!(device.backend().submissions.len(), 2);
    assert!(row_copies(&mut device).is_empty(), "already uploaded");

    // A new seed on the waiting queue uploads after its wait, when no other
    // queue has copied it first.
    let mut waiting = device.new_command_buffer();
    waiting
        .encode_wait_for_event(&mut device.resolver(), semaphore, 2)
        .unwrap();
    waiting.seeds.push(SurfaceNote { seed: 2, ..note });
    device.commit_on(1, 1, waiting).unwrap();
    assert_eq!(device.backend().submissions.len(), 2);
    device.set_signaled_value(event, 2).unwrap();
    assert_eq!(
        device.backend().submissions.last().unwrap()[0].waits,
        [(semaphore, 2)]
    );
    assert_eq!(row_copies(&mut device).len(), 2);
}

/// A writer held behind an event may submit after another queue registers
/// and fills an alias over its surface. Its tail, planned at commit, did not
/// name that alias; it refreshes it from the rows after its writeback so a
/// later same-seed read does not keep the alias's stale image.
#[test]
fn a_held_writer_refreshes_an_alias_registered_before_it_submits() {
    use crate::metal::device::fixture::{MockBackend, device_on};
    use core::sync::atomic::AtomicU32;
    let mut backend = MockBackend::new();
    backend.marker = Some(alloc::boxed::Box::new(AtomicU32::new(0)));
    let mut device = device_on(backend);
    let buffer = buffer(&mut device, 1 << 16);
    let usage = TextureUsage::SHADER_READ | TextureUsage::RENDER_TARGET;
    let odd = descriptor(PixelFormat::Bgra8Unorm, 1004, 10, usage);
    let copy = (0, 1004, [1004, 10, 1]);
    let writer = device
        .new_texture_from_buffer(buffer, &odd, copy.0, 4016)
        .unwrap();
    let note = |texture| SurfaceNote {
        texture: Some(texture),
        surface: 5,
        seed: 1,
    };
    // Report the writer once so its copy is filled at the seed.
    let mut commands = device.new_command_buffer();
    commands.surfaces.push(note(writer));
    device.commit(commands).unwrap();
    assert_eq!(row_copies(&mut device), [(true, copy.0, copy.1, copy.2)]);

    let event = device.new_event().unwrap();
    let semaphore = device.event_semaphore(event).unwrap();
    let mut commands = device.new_command_buffer();
    commands
        .encode_wait_for_event(&mut device.resolver(), semaphore, 1)
        .unwrap();
    device
        .begin_render(&mut commands, &pass(writer, LoadAction::Load))
        .unwrap();
    commands.end_encoding(&mut device.resolver()).unwrap();
    commands.surfaces.push(note(writer));
    device.commit_on(1, 1, commands).unwrap();
    assert_eq!(device.backend().submissions.len(), 1, "the writer is held");

    // Another queue registers and fills an alias while the writer waits.
    let alias = device
        .new_texture_from_buffer(buffer, &odd, copy.0, 4016)
        .unwrap();
    let mut commands = device.new_command_buffer();
    commands.surfaces.push(note(alias));
    device.commit_on(1, 2, commands).unwrap();
    assert_eq!(row_copies(&mut device), [(true, copy.0, copy.1, copy.2)]);

    // Releasing the writer copies its image back into the rows, then
    // refreshes the alias from them before the command buffer completes.
    device.set_signaled_value(event, 1).unwrap();
    assert_eq!(
        row_copies(&mut device),
        [
            (false, copy.0, copy.1, copy.2),
            (true, copy.0, copy.1, copy.2),
        ]
    );
    // The completion marker follows the refreshed alias, so a host reading
    // it cannot take the writebacks as complete before the refresh ran.
    let alias_image = device.resources.aligned_copies[&alias.0][0].rows.image;
    let commands = &device.backend().submissions.last().unwrap()[0].commands;
    let mark = commands
        .iter()
        .position(|command| matches!(command, Command::FillBuffer { .. }))
        .expect("the completion marker writes its serial");
    assert!(
        commands[..mark].iter().any(|command| matches!(
            command,
            Command::CopyBufferToImage { dst, .. } if *dst == alias_image
        )),
        "the alias refresh precedes the completion marker and targets the alias"
    );
    // At the same seed the alias now holds the rows: it copies nothing.
    let mut commands = device.new_command_buffer();
    commands.surfaces.push(note(alias));
    device.commit_on(1, 2, commands).unwrap();
    assert!(row_copies(&mut device).is_empty());
    device.destroy_texture(alias).unwrap();
    device.destroy_texture(writer).unwrap();
}

/// Deferred aligned uploads are inserted after the spans are shaped; their
/// copies still count in the span's texels and name it as a transfer.
#[test]
fn deferred_aligned_uploads_are_attributed_to_the_profile() {
    let mut device = device();
    device.set_pass_profile(true);
    let buffer = buffer(&mut device, 1 << 16);
    let odd = descriptor(PixelFormat::R8Unorm, 40, 3, TextureUsage::SHADER_READ);
    let texture = device
        .new_texture_from_buffer(buffer, &odd, 16, 48)
        .unwrap();
    let mut commands = device.new_command_buffer();
    commands.surfaces.push(SurfaceNote {
        texture: Some(texture),
        surface: 3,
        seed: 1,
    });
    let serial = device.commit(commands).unwrap();
    device.backend().queries_ready = true;
    device.backend().finish();
    assert_eq!(device.poll(), Ok(serial));
    let passes = device.take_pass_times().unwrap();
    assert_eq!(
        (passes.copies.total, passes.copied_texels.total),
        (1, 40 * 3)
    );
    let entry = passes.entries.get("transfer:-").expect("upload span");
    assert_eq!((entry.count, entry.texels), (1, 40 * 3));
    assert_eq!(passes.entries.len(), 1);
}

#[test]
fn a_refused_upload_does_not_make_a_video_frame_current() {
    let mut device = device();
    let frame = video_frame(&mut device);
    let note = SurfaceNote {
        texture: Some(frame),
        surface: 42,
        seed: 1,
    };
    let mut failed = device.new_command_buffer();
    failed.seeds.push(note);
    device.backend().submit_error = Some(Error::OutOfMemory);
    assert_eq!(device.commit(failed), Err(Error::OutOfMemory));

    let mut retry = device.new_command_buffer();
    retry.seeds.push(note);
    device.commit(retry).unwrap();
    assert_eq!(row_copies(&mut device).len(), 2);
}

#[test]
fn an_upload_rejected_after_submission_is_retried() {
    let mut device = device();
    device.backend().background_refusals = true;
    let note = SurfaceNote {
        texture: Some(video_frame(&mut device)),
        surface: 42,
        seed: 1,
    };
    let mut failed = device.new_command_buffer();
    failed.seeds.push(note);
    device.backend().refuse_next = Some(Error::OutOfMemory);
    let serial = device.commit(failed).unwrap();

    // A later command buffer cannot publish a seed based on an upload that
    // may fail, even before the device hears which submission was refused.
    let mut reading = device.new_command_buffer();
    reading.seeds.push(note);
    let next = device.commit(reading).unwrap();
    assert_eq!(row_copies(&mut device).len(), 2);

    device.backend().finish();
    assert_eq!(device.poll(), Ok(next));
    assert_eq!(
        device.take_submit_failure(0, serial),
        Some(Error::OutOfMemory)
    );
    let mut retry = device.new_command_buffer();
    retry.seeds.push(note);
    let retried = device.commit(retry).unwrap();
    assert_eq!(row_copies(&mut device).len(), 2);

    device.backend().finish();
    assert_eq!(device.poll(), Ok(retried));
    let mut reading = device.new_command_buffer();
    reading.seeds.push(note);
    device.commit(reading).unwrap();
    assert!(row_copies(&mut device).is_empty(), "confirmed upload");
}

/// WindowServer's '&b38' screen surfaces of a 3440 or 1680 wide screen,
/// over unified memory: the alpha plane's row is the width in bytes, which
/// an integrated GPU's 256-byte linear rows cannot take. The texture is
/// made, its alpha plane an aligned copy every commit refreshes from the
/// rows and a pass's encode of the planes refreshes again; the color
/// plane's rows fit and stay in place.
#[test]
fn screen_surfaces_of_odd_widths_sample_their_alpha_through_an_aligned_copy() {
    for (width, height, alpha_offset) in
        [(3440u32, 1440u32, 20_076_544u64), (1680, 1050, 7_227_392)]
    {
        let mut device = device();
        device.capabilities.has_unified_memory = true;
        let length = alpha_offset + u64::from(width) * u64::from(height);
        let buffer = buffer(&mut device, length);
        let planes = [
            PlaneLayout {
                offset: 0,
                bytes_per_row: u64::from(width) * 4,
            },
            PlaneLayout {
                offset: alpha_offset,
                bytes_per_row: u64::from(width),
            },
        ];
        let surface = descriptor(
            PixelFormat::Rgb10A8_2pXr10,
            width.into(),
            height.into(),
            TextureUsage::SHADER_READ | TextureUsage::RENDER_TARGET,
        );
        let texture = device
            .new_extended_plane_texture(buffer, &surface, planes)
            .unwrap();
        assert!(device.has_aligned_copy(texture));
        let alpha = (true, alpha_offset, width, [width, height, 1]);
        commit_empty(&mut device);
        assert_eq!(row_copies(&mut device), [alpha], "{width}");
        // The encode writes the rows: they are copied in again after it,
        // and never back, as the planes are what the pass writes.
        commit_pass(&mut device, texture, LoadAction::Clear);
        assert_eq!(row_copies(&mut device), [alpha, alpha], "{width}");
        device.destroy_texture(texture).unwrap();
        commit_empty(&mut device);
        assert_eq!(row_copies(&mut device), [], "{width}");
    }
}

/// A command buffer split into held segments keeps the upload its first
/// segment submitted for its serial, while retrying an earlier serial's
/// pending upload and refreshing a CPU write made while the work is held.
#[test]
fn a_held_suffix_does_not_refresh_the_upload_its_serial_already_made() {
    let mut device = device();
    device.backend().background_refusals = true;
    let buffer = buffer(&mut device, 1 << 16);
    let odd = descriptor(PixelFormat::R8Unorm, 40, 3, TextureUsage::SHADER_READ);
    let texture = device
        .new_texture_from_buffer(buffer, &odd, 16, 48)
        .unwrap();
    let note = SurfaceNote {
        texture: Some(texture),
        surface: 3,
        seed: 1,
    };
    // Report it once so the copy changes only where used and changed.
    let mut commands = device.new_command_buffer();
    commands.surfaces.push(note);
    device.commit(commands).unwrap();
    let region = Region {
        slice: 0,
        level: 0,
        origin: [0; 3],
        size: [40, 1, 1],
    };
    let tight = Strides {
        bytes_per_row: 40,
        bytes_per_image: 0,
    };
    // The CPU writes the rows while serial 1's work is held.
    device
        .replace_region(texture, &region, &[0; 40], tight)
        .unwrap();
    let (_, fills) = device.aligned_uploads(1, Vec::new());
    assert!(!fills.is_empty());
    device.submitted_aligned_fills(1, fills);
    // The same serial's later segment does not refresh what it uploaded.
    let (uploads, fills) = device.aligned_uploads(1, Vec::new());
    assert!(uploads.is_empty());
    assert!(fills.is_empty());
    // An earlier serial's refill is retried by a serial that has not
    // already uploaded these rows.
    let (uploads, fills) = device.aligned_uploads(2, Vec::new());
    assert!(!uploads.is_empty());
    device.submitted_aligned_fills(2, fills);
    // The same serial's later segment does not upload it again either.
    let (uploads, fills) = device.aligned_uploads(2, Vec::new());
    assert!(uploads.is_empty());
    assert!(fills.is_empty());
    // A CPU write through `write_aligned_rows` while held refreshes it too,
    // even though serial 1 already uploaded the copy before.
    device
        .replace_region(texture, &region, &[1; 40], tight)
        .unwrap();
    let (uploads, _) = device.aligned_uploads(1, Vec::new());
    assert!(!uploads.is_empty());
}

/// A later segment emits no upload or fill for rows submitted by another
/// pending serial, preserving draws the earlier segment may already have made.
#[test]
fn a_held_segment_keeps_rows_submitted_by_another_pending_serial() {
    let mut device = device();
    device.backend().background_refusals = true;
    let buffer = buffer(&mut device, 1 << 16);
    let odd = descriptor(PixelFormat::R8Unorm, 40, 3, TextureUsage::SHADER_READ);
    let texture = device
        .new_texture_from_buffer(buffer, &odd, 16, 48)
        .unwrap();
    let note = SurfaceNote {
        texture: Some(texture),
        surface: 3,
        seed: 1,
    };
    let mut commands = device.new_command_buffer();
    commands.surfaces.push(note);
    device.commit(commands).unwrap();
    device.commit(device.new_command_buffer()).unwrap();
    assert_eq!(device.backend().submissions.len(), 2);
    let region = Region {
        slice: 0,
        level: 0,
        origin: [0; 3],
        size: [40, 1, 1],
    };
    let tight = Strides {
        bytes_per_row: 40,
        bytes_per_image: 0,
    };
    // Serial 1 uploads the CPU-written rows while held.
    device
        .replace_region(texture, &region, &[0; 40], tight)
        .unwrap();
    let (_, fills) = device.aligned_uploads(1, Vec::new());
    assert!(!fills.is_empty());
    device.submitted_aligned_fills(1, fills);
    // A second CPU write, then serial 2's newer upload takes over the rows.
    device
        .replace_region(texture, &region, &[1; 40], tight)
        .unwrap();
    let (_, fills) = device.aligned_uploads(2, Vec::new());
    assert!(!fills.is_empty());
    device.submitted_aligned_fills(2, fills);
    // Serial 1's later segment keeps its own uploaded image intact rather
    // than refreshing rows over draws it may already have made.
    let (uploads, fills) = device.aligned_uploads(1, Vec::new());
    assert!(uploads.is_empty());
    assert!(fills.is_empty());
}

/// A held writer's texture slot may be reused by a new alias over the same
/// surface before the writer submits. The alias does not hold the writer's
/// rows, even though the slot matches, so the tail must refresh its image.
#[test]
fn a_held_writer_refreshes_an_alias_that_reused_its_texture_slot() {
    use crate::metal::device::fixture::{MockBackend, device_on};
    use core::sync::atomic::AtomicU32;
    let mut backend = MockBackend::new();
    backend.marker = Some(alloc::boxed::Box::new(AtomicU32::new(0)));
    let mut device = device_on(backend);
    let buffer = buffer(&mut device, 1 << 16);
    let usage = TextureUsage::SHADER_READ | TextureUsage::RENDER_TARGET;
    let odd = descriptor(PixelFormat::Bgra8Unorm, 1004, 10, usage);
    let copy = (0, 1004, [1004, 10, 1]);
    let writer = device
        .new_texture_from_buffer(buffer, &odd, copy.0, 4016)
        .unwrap();
    let writer_image = device.resources.aligned_copies[&writer.0][0].rows.image;
    let note = |texture| SurfaceNote {
        texture: Some(texture),
        surface: 5,
        seed: 1,
    };
    let mut commands = device.new_command_buffer();
    commands.surfaces.push(note(writer));
    device.commit(commands).unwrap();

    let event = device.new_event().unwrap();
    let semaphore = device.event_semaphore(event).unwrap();
    let mut commands = device.new_command_buffer();
    commands
        .encode_wait_for_event(&mut device.resolver(), semaphore, 1)
        .unwrap();
    device
        .begin_render(&mut commands, &pass(writer, LoadAction::Load))
        .unwrap();
    commands.end_encoding(&mut device.resolver()).unwrap();
    commands.surfaces.push(note(writer));
    device.commit_on(1, 1, commands).unwrap();

    // Destroy the held writer and let a new alias take its freed slot.
    device.destroy_texture(writer).unwrap();
    let alias = device
        .new_texture_from_buffer(buffer, &odd, copy.0, 4016)
        .unwrap();
    assert_eq!(alias, writer);
    let alias_image = device.resources.aligned_copies[&alias.0][0].rows.image;
    assert_ne!(alias_image, writer_image);
    let mut commands = device.new_command_buffer();
    commands.surfaces.push(note(alias));
    device.commit_on(1, 2, commands).unwrap();

    // Releasing the writer copies its rows back, then refreshes the alias's
    // new image even though its texture slot matches the old sole writer.
    device.set_signaled_value(event, 1).unwrap();
    let commands = &device.backend().submissions.last().unwrap()[0].commands;
    let mark = commands
        .iter()
        .position(|command| matches!(command, Command::FillBuffer { .. }))
        .expect("the completion marker writes its serial");
    let writeback = commands
        .iter()
        .position(|command| {
            matches!(
                command,
                Command::CopyImageToBuffer { src, .. } if *src == writer_image
            )
        })
        .expect("the writer's image is copied back to its rows");
    let alias_refresh = commands
        .iter()
        .position(|command| {
            matches!(
                command,
                Command::CopyBufferToImage { dst, .. } if *dst == alias_image
            )
        })
        .expect("the reused alias image is refreshed");
    assert!(
        writeback < alias_refresh,
        "writeback precedes alias refresh"
    );
    assert!(
        alias_refresh < mark,
        "the reused slot's alias is refreshed before the completion marker"
    );
    device.destroy_texture(alias).unwrap();
}

/// A buffer texture whose rows the GPU addresses in place is its linear
/// image, with no copies; one of 1004 BGRA8 pixels a row (4016 bytes) is an
/// aligned copy, refreshed by every commit and copied back by those that
/// write it.
#[test]
fn buffer_textures_of_unaligned_rows_copy_back_what_passes_write() {
    let mut device = device();
    let buffer = buffer(&mut device, 1 << 20);
    let usage = TextureUsage::SHADER_READ | TextureUsage::RENDER_TARGET;
    let fits = descriptor(PixelFormat::Bgra8Unorm, 1000, 10, usage);
    let fitting = device
        .new_texture_from_buffer(buffer, &fits, 0, 4096)
        .unwrap();
    assert!(!device.has_aligned_copy(fitting));
    let odd = descriptor(PixelFormat::Bgra8Unorm, 1004, 10, usage);
    let texture = device
        .new_texture_from_buffer(buffer, &odd, 65_536, 4016)
        .unwrap();
    assert!(device.has_aligned_copy(texture));
    let copy = (65_536, 1004, [1004, 10, 1]);
    commit_empty(&mut device);
    assert_eq!(row_copies(&mut device), [(true, copy.0, copy.1, copy.2)]);
    commit_pass(&mut device, texture, LoadAction::Load);
    assert_eq!(
        row_copies(&mut device),
        [
            (true, copy.0, copy.1, copy.2),
            (false, copy.0, copy.1, copy.2)
        ]
    );
    // A pass on the other texture writes only that one.
    commit_pass(&mut device, fitting, LoadAction::Load);
    assert_eq!(row_copies(&mut device), [(true, copy.0, copy.1, copy.2)]);
    // A pixel is a row's unit; an offset of whole pixels need not fit the
    // GPU's 32 bytes either.
    assert!(
        device
            .new_texture_from_buffer(buffer, &odd, 0, 4018)
            .is_err()
    );
    let offset = device
        .new_texture_from_buffer(buffer, &fits, 4100, 4096)
        .unwrap();
    assert!(device.has_aligned_copy(offset));
}

/// The CPU's copies of an aligned copy's texture go to and from its rows,
/// at their own pitch.
#[test]
fn cpu_copies_of_an_aligned_copy_convert_row_by_row_in_the_rows() {
    let mut device = device();
    let buffer = buffer(&mut device, 1 << 16);
    let odd = descriptor(PixelFormat::R8Unorm, 40, 3, TextureUsage::SHADER_READ);
    let texture = device
        .new_texture_from_buffer(buffer, &odd, 16, 48)
        .unwrap();
    assert!(device.has_aligned_copy(texture));
    let region = Region {
        slice: 0,
        level: 0,
        origin: [2, 1, 0],
        size: [3, 2, 1],
    };
    let tight = Strides {
        bytes_per_row: 3,
        bytes_per_image: 0,
    };
    let written = [1, 2, 3, 4, 5, 6];
    device
        .replace_region(texture, &region, &written, tight)
        .unwrap();
    let memory = device.resources.buffers.get(buffer.0).unwrap().memory;
    let rows: Vec<_> = device
        .backend()
        .writes
        .iter()
        .filter(|(written, ..)| *written == memory)
        .map(|(_, offset, bytes)| (*offset, bytes.clone()))
        .collect();
    // Row 1 starts 16 + 48 bytes in, row 2 48 after it; pixel 2 of each.
    assert_eq!(
        rows,
        [(66, alloc::vec![1, 2, 3]), (114, alloc::vec![4, 5, 6])]
    );
    let mut read = [0; 6];
    device
        .get_bytes(texture, &region, &mut read, tight)
        .unwrap();
    assert_eq!(read, written);
}

/// A two-plane surface whose planes' rows do not fit has an aligned copy
/// of each, refreshed by every commit.
#[test]
fn two_plane_surfaces_copy_each_unaligned_plane() {
    let mut device = device();
    let buffer = buffer(&mut device, 1 << 20);
    let surface = descriptor(
        PixelFormat::Rgb8_420_2p,
        1010,
        10,
        TextureUsage::SHADER_READ,
    );
    let texture = device
        .new_two_plane_texture(
            buffer,
            &surface,
            [
                PlaneLayout {
                    offset: 0,
                    bytes_per_row: 1040,
                },
                PlaneLayout {
                    offset: 1 << 16,
                    bytes_per_row: 1010,
                },
            ],
            0,
        )
        .unwrap();
    commit_empty(&mut device);
    assert_eq!(
        row_copies(&mut device),
        [
            (true, 0, 1040, [1010, 10, 1]),
            (true, 1 << 16, 505, [505, 5, 1])
        ]
    );
    device.destroy_texture(texture).unwrap();
}

/// Every connection's command buffer refreshes an aligned copy from its
/// rows, so the rows' buffer outlives the command buffers of other
/// connections that read it, though the buffer is its own connection's:
/// before, connection 1's release of the texture and then the buffer freed
/// the rows while connection 2's command buffer still copied from them.
#[test]
fn rows_another_connections_work_refreshes_from_outlive_it() {
    use crate::metal::{device::pins::Scope, vulkan::backend::Object};
    let mut device = device();
    let made = device.submitted_serial();
    let buffer = buffer(&mut device, 1 << 20);
    let (memory, ..) = device.buffer_memory(buffer).unwrap();
    let usage = TextureUsage::SHADER_READ;
    let odd = descriptor(PixelFormat::Bgra8Unorm, 1004, 10, usage);
    let texture = device
        .new_texture_from_buffer(buffer, &odd, 65_536, 4016)
        .unwrap();
    assert!(device.has_aligned_copy(texture));
    let commands = device.new_command_buffer();
    let other = device.commit_for(2, commands).unwrap();
    assert_eq!(row_copies(&mut device).len(), 1, "it reads the rows");
    let own = Scope::connection(1, made);
    device
        .release_for(own.clone(), |device| device.destroy_texture(texture))
        .unwrap();
    device
        .release_for(own, |device| device.destroy_buffer(buffer))
        .unwrap();
    assert!(
        !device.backend().destroyed.contains(&Object::Memory(memory)),
        "the rows stay while connection 2's command buffer runs"
    );
    device.backend().finish();
    assert_eq!(device.poll(), Ok(other));
    assert!(device.backend().destroyed.contains(&Object::Memory(memory)));
}

/// A video wallpaper's 10-bit 4:2:0 surface, whose rows the GPU could
/// address in place, is sampled from device memory: both planes' copies are
/// refreshed only by a command buffer that uses the texture or may reach it
/// unnamed (a seed report), only when the surface's seed changed since the
/// last copy, and at the end of a command buffer that wrote the surface
/// through another object. Before, it was sampled
/// from guest RAM: 10.6 ms for one 1280x896 quad over a 3840x2160 surface.
#[test]
fn a_large_sampled_surface_is_copied_only_where_used_and_changed() {
    let mut device = device();
    let buffer = buffer(&mut device, 8 << 20);
    let surface = descriptor(
        PixelFormat::Ycbcr10_420_2p,
        1920,
        1080,
        TextureUsage::SHADER_READ,
    );
    let planes = [
        PlaneLayout {
            offset: 0,
            bytes_per_row: 3840,
        },
        PlaneLayout {
            offset: 4 << 20,
            bytes_per_row: 3840,
        },
    ];
    let texture = device
        .new_two_plane_texture(buffer, &surface, planes, 0)
        .unwrap();
    assert!(device.has_aligned_copy(texture));
    let both = [
        (true, 0, 1920, [1920, 1080, 1]),
        (true, 4 << 20, 960, [960, 540, 1]),
    ];
    let note = |texture, seed| SurfaceNote {
        texture,
        surface: 42,
        seed,
    };
    let commit = |device: &mut TestDevice, notes: &[SurfaceNote], written: &[TextureId]| {
        let mut commands = device.new_command_buffer();
        commands.surfaces.extend_from_slice(notes);
        commands.written.extend_from_slice(written);
        device.commit(commands).unwrap();
        row_copies(device)
    };
    // Not used: nothing is copied.
    assert_eq!(commit(&mut device, &[], &[]), []);
    // Used at seed 7: copied once, then not again while the seed holds.
    assert_eq!(commit(&mut device, &[note(Some(texture), 7)], &[]), both);
    assert_eq!(commit(&mut device, &[note(Some(texture), 7)], &[]), []);
    // The CPU wrote it: a new seed.
    assert_eq!(commit(&mut device, &[note(Some(texture), 8)], &[]), both);
    // The CPU wrote it again, and a command buffer may sample it through an
    // argument buffer: the guest reports the new seed, which copies.
    let seeds = |device: &mut TestDevice, notes: &[SurfaceNote]| {
        let mut commands = device.new_command_buffer();
        commands.seeds.extend_from_slice(notes);
        device.commit(commands).unwrap();
        row_copies(device)
    };
    assert_eq!(seeds(&mut device, &[note(Some(texture), 9)]), both);
    assert_eq!(commit(&mut device, &[note(Some(texture), 9)], &[]), []);
    assert_eq!(commit(&mut device, &[note(Some(texture), 8)], &[]), both);
    // Another texture over the same surface (another connection's, as the
    // surface's ID says) written by a command buffer: its end copies, so a
    // later sample through an argument buffer reads what it wrote.
    let other = device
        .new_texture_from_buffer(
            buffer,
            &descriptor(
                PixelFormat::R16Unorm,
                1920,
                1080,
                TextureUsage::RENDER_TARGET,
            ),
            0,
            3840,
        )
        .unwrap();
    assert_eq!(commit(&mut device, &[note(Some(other), 8)], &[other]), both);
    assert_eq!(commit(&mut device, &[note(Some(texture), 8)], &[]), []);
    // Read, not written, it changes nothing.
    assert_eq!(commit(&mut device, &[note(Some(other), 8)], &[]), []);
    assert_eq!(commit(&mut device, &[note(Some(texture), 8)], &[]), []);
    // A buffer over the surface may be written by any shader.
    assert_eq!(commit(&mut device, &[note(None, 8)], &[]), both);
    assert_eq!(commit(&mut device, &[note(Some(texture), 8)], &[]), []);
    device.destroy_texture(other).unwrap();
    device.destroy_texture(texture).unwrap();
}

/// The lock screen's aerial video frame: a 3840x2160 10-bit 4:2:0 surface
/// of 7680-byte rows, its chroma plane 16 KiB aligned past the luma, in a
/// 27,872,768-byte buffer, as testers' logs show it. A discrete GPU copies
/// every row of both planes at their own offsets. On a unified-memory GPU
/// these rows already fit, so sampling a new frame needs no copies.
#[test]
fn a_4k_ten_bit_video_frame_copies_both_aligned_planes_only_on_a_discrete_gpu() {
    let length = 27_872_768;
    let surface = descriptor(
        PixelFormat::Ycbcr10_420_2p,
        3840,
        2160,
        TextureUsage::SHADER_READ,
    );
    let chroma = 16_596_992;
    let planes = [
        PlaneLayout {
            offset: 0,
            bytes_per_row: 7680,
        },
        PlaneLayout {
            offset: chroma,
            bytes_per_row: 7680,
        },
    ];
    // The last chroma row ends inside the surface.
    assert!(chroma + 7680 * 1080 <= length);
    let copies = [
        (true, 0, 3840, [3840, 2160, 1]),
        (true, chroma, 1920, [1920, 1080, 1]),
    ];
    for (unified, expected) in [(false, copies.as_slice()), (true, &[])] {
        let mut device = device();
        device.capabilities.has_unified_memory = unified;
        let buffer = buffer(&mut device, length);
        let texture = device
            .new_two_plane_texture(buffer, &surface, planes, u32::from_be_bytes(*b"x420"))
            .unwrap();
        assert_eq!(device.has_aligned_copy(texture), !unified);
        let mut commands = device.new_command_buffer();
        commands.surfaces.push(SurfaceNote {
            texture: Some(texture),
            surface: 7,
            seed: 1,
        });
        device.commit(commands).unwrap();
        assert_eq!(row_copies(&mut device), expected);
        device.destroy_texture(texture).unwrap();
    }
}

/// jon's and dev64's lock screens showed the aerial video's lower rows as
/// green blocks while its surfaces were held in use until sampled. A frame
/// named for a new seed while its chroma's middle or last row reads all
/// zero in guest memory is noted, with the command buffers in flight, so
/// the next log tells a frame handed over unwritten from a copy that lost
/// written rows. A written frame, a seed report alone and a seed already
/// copied note nothing; a device notes 16 frames at most.
#[test]
fn a_video_frame_named_with_unwritten_chroma_rows_is_noted() {
    let mut device = device();
    let buffer = buffer(&mut device, 4 << 20);
    let (memory, at, _) = device.buffer_memory(buffer).unwrap();
    let surface = descriptor(
        PixelFormat::Ycbcr8_420_2p,
        1920,
        1080,
        TextureUsage::SHADER_READ,
    );
    let chroma = 2_097_152;
    let planes = [
        PlaneLayout {
            offset: 0,
            bytes_per_row: 1920,
        },
        PlaneLayout {
            offset: chroma,
            bytes_per_row: 1920,
        },
    ];
    let frame = device
        .new_two_plane_texture(buffer, &surface, planes, u32::from_be_bytes(*b"420v"))
        .unwrap();
    assert!(device.has_aligned_copy(frame));
    while device.take_memory_note().is_some() {}
    let note = |seed| SurfaceNote {
        texture: Some(frame),
        surface: 9,
        seed,
    };
    let named = |device: &mut TestDevice, seed| {
        let mut commands = device.new_command_buffer();
        commands.surfaces.push(note(seed));
        device.commit(commands).unwrap();
        device.take_memory_note()
    };
    // Nothing written: both rows read zero.
    let unwritten = named(&mut device, 1).expect("noted");
    assert!(
        unwritten.starts_with(
            "VIDEO FRAME UNWRITTEN surface=9 seed=1 Ycbcr8_420_2p 1920x1080: a command buffer \
             names it with its chroma's middle row zero and last row zero in guest memory, 0 \
             command buffers in flight"
        ),
        "{unwritten}"
    );
    // The decoder wrote every chroma row (neutral grey, 128).
    let chroma_rows = alloc::vec![128u8; 1920 * 540];
    device
        .backend()
        .write_memory(memory, at + chroma, &chroma_rows)
        .unwrap();
    assert_eq!(named(&mut device, 2), None);
    // Its next frame stopped before the last row.
    device
        .backend()
        .write_memory(memory, at + chroma + 1920 * 539, &[0; 1920])
        .unwrap();
    let late = named(&mut device, 3).expect("noted");
    assert!(
        late.contains("seed=3") && late.contains("middle row written and last row zero"),
        "{late}"
    );
    // Not named for a new seed: no look.
    assert_eq!(named(&mut device, 3), None);
    let mut commands = device.new_command_buffer();
    commands.seeds.push(note(4));
    device.commit(commands).unwrap();
    assert_eq!(device.take_memory_note(), None);
    // At most 16 a device.
    let noted = (5..40)
        .filter(|&seed| named(&mut device, seed).is_some())
        .count();
    assert_eq!(noted, 14);
    device.destroy_texture(frame).unwrap();
}

/// A surface below a 1920x1080 frame keeps sampling its rows in
/// place: no copy at all.
#[test]
fn small_surfaces_stay_in_their_rows() {
    let mut device = device();
    let buffer = buffer(&mut device, 8 << 20);
    let planes = [
        PlaneLayout {
            offset: 0,
            bytes_per_row: 1280,
        },
        PlaneLayout {
            offset: 4 << 20,
            bytes_per_row: 1280,
        },
    ];
    let small = descriptor(
        PixelFormat::Ycbcr10_420_2p,
        640,
        360,
        TextureUsage::SHADER_READ,
    );
    let texture = device
        .new_two_plane_texture(buffer, &small, planes, 0)
        .unwrap();
    assert!(!device.has_aligned_copy(texture));
    device.destroy_texture(texture).unwrap();
}

/// A large sampled two-plane surface whose rows the GPU cannot address in
/// place (a 4K video wallpaper's planes on a GPU of 256-byte linear rows)
/// is copied only where used and changed, as one whose rows fit. Before,
/// its copies were refreshed by every command buffer: 10.4 million texels
/// each on the AMD iGPU, about half of its time.
#[test]
fn a_sampled_surface_of_unaligned_rows_is_copied_only_where_used_and_changed() {
    let mut device = device();
    device.capabilities.has_unified_memory = true;
    let buffer = buffer(&mut device, 8 << 20);
    let surface = descriptor(
        PixelFormat::Ycbcr10_420_2p,
        1920,
        1080,
        TextureUsage::SHADER_READ,
    );
    // 1924 and 962 texels a row: no multiple of 32 bytes.
    let planes = [
        PlaneLayout {
            offset: 0,
            bytes_per_row: 3848,
        },
        PlaneLayout {
            offset: 4 << 20,
            bytes_per_row: 3848,
        },
    ];
    let texture = device
        .new_two_plane_texture(buffer, &surface, planes, 0)
        .unwrap();
    assert!(device.has_aligned_copy(texture));
    let both = [
        (true, 0, 1924, [1920, 1080, 1]),
        (true, 4 << 20, 962, [960, 540, 1]),
    ];
    let note = |seed| SurfaceNote {
        texture: Some(texture),
        surface: 7,
        seed,
    };
    let commit = |device: &mut TestDevice, notes: &[SurfaceNote]| {
        let mut commands = device.new_command_buffer();
        commands.surfaces.extend_from_slice(notes);
        device.commit(commands).unwrap();
        row_copies(device)
    };
    assert_eq!(commit(&mut device, &[]), []);
    assert_eq!(commit(&mut device, &[note(3)]), both);
    assert_eq!(commit(&mut device, &[note(3)]), []);
    assert_eq!(commit(&mut device, &[]), []);
    assert_eq!(commit(&mut device, &[note(4)]), both);
    device.destroy_texture(texture).unwrap();
}

/// A screen surface's alpha plane of an odd width over unified memory, an
/// aligned copy: until a command buffer reports the texture, every one
/// refreshes it; once reported, only one that uses it after the surface
/// changed. Its own pass encodes the rows and refreshes the copy after, so
/// the next use copies nothing; the CPU (a new seed) makes the next use
/// copy again, and another texture's write to the surface or a buffer over
/// it the end of the command buffer that writes it.
#[test]
fn a_reported_screen_surface_is_refreshed_only_where_used_and_changed() {
    let (width, height, alpha_offset) = (1680u32, 1050u32, 7_227_392u64);
    let mut device = device();
    device.capabilities.has_unified_memory = true;
    let length = alpha_offset + u64::from(width) * u64::from(height);
    let buffer = buffer(&mut device, length);
    let planes = [
        PlaneLayout {
            offset: 0,
            bytes_per_row: u64::from(width) * 4,
        },
        PlaneLayout {
            offset: alpha_offset,
            bytes_per_row: u64::from(width),
        },
    ];
    let surface = descriptor(
        PixelFormat::Rgb10A8_2pXr10,
        width.into(),
        height.into(),
        TextureUsage::SHADER_READ | TextureUsage::RENDER_TARGET,
    );
    let screen = device
        .new_extended_plane_texture(buffer, &surface, planes)
        .unwrap();
    let alpha = (true, alpha_offset, width, [width, height, 1]);
    let note = |texture, seed| SurfaceNote {
        texture,
        surface: 9,
        seed,
    };
    let commit = |device: &mut TestDevice, notes: &[SurfaceNote], written: &[TextureId]| {
        let mut commands = device.new_command_buffer();
        commands.surfaces.extend_from_slice(notes);
        commands.written.extend_from_slice(written);
        device.commit(commands).unwrap();
        row_copies(device)
    };
    // Unreported: every command buffer refreshes it, as before.
    assert_eq!(commit(&mut device, &[], &[]), [alpha]);
    assert_eq!(commit(&mut device, &[], &[]), [alpha]);
    // Reported: once, then not again while the seed holds, nor by command
    // buffers that do not use it.
    assert_eq!(commit(&mut device, &[note(Some(screen), 1)], &[]), [alpha]);
    assert_eq!(commit(&mut device, &[note(Some(screen), 1)], &[]), []);
    assert_eq!(commit(&mut device, &[], &[]), []);
    // Its own pass: the encode writes the rows and refreshes the copy.
    let mut commands = device.new_command_buffer();
    device
        .begin_render(&mut commands, &pass(screen, LoadAction::Clear))
        .unwrap();
    commands.end_encoding(&mut device.resolver()).unwrap();
    commands.surfaces.push(note(Some(screen), 1));
    device.commit(commands).unwrap();
    assert_eq!(row_copies(&mut device), [alpha]);
    assert_eq!(commit(&mut device, &[note(Some(screen), 1)], &[]), []);
    // The CPU wrote the surface.
    assert_eq!(commit(&mut device, &[note(Some(screen), 2)], &[]), [alpha]);
    // Another texture over the surface written by the GPU.
    let other = device
        .new_texture_from_buffer(
            buffer,
            &descriptor(PixelFormat::R8Unorm, 1024, 16, TextureUsage::RENDER_TARGET),
            alpha_offset,
            u64::from(width),
        )
        .unwrap();
    assert_eq!(
        commit(&mut device, &[note(Some(other), 2)], &[other]).len(),
        3,
        "the other texture's own copy, then both copies after the write"
    );
    assert_eq!(commit(&mut device, &[note(Some(screen), 2)], &[]), []);
    // A buffer over the surface, which any shader may write.
    assert_eq!(commit(&mut device, &[note(None, 2)], &[]).len(), 2);
    assert_eq!(commit(&mut device, &[note(Some(screen), 2)], &[]), []);
    device.destroy_texture(other).unwrap();
    device.destroy_texture(screen).unwrap();
}

/// A reported buffer texture of unaligned rows that a pass writes is copied
/// back into its rows at the end; its copy then holds them, so the next use
/// at the same seed copies nothing in. Written beside another texture over
/// the same surface, which also copies back, both are copied in again once
/// both copied back.
#[test]
fn a_reported_texture_its_command_buffer_wrote_keeps_its_copy() {
    let mut device = device();
    let buffer = buffer(&mut device, 1 << 20);
    let usage = TextureUsage::SHADER_READ | TextureUsage::RENDER_TARGET;
    let odd = descriptor(PixelFormat::Bgra8Unorm, 1004, 10, usage);
    let texture = device
        .new_texture_from_buffer(buffer, &odd, 65_536, 4016)
        .unwrap();
    let copy = (65_536, 1004, [1004, 10, 1]);
    let (into, back) = (
        (true, copy.0, copy.1, copy.2),
        (false, copy.0, copy.1, copy.2),
    );
    let note = |texture| SurfaceNote {
        texture: Some(texture),
        surface: 5,
        seed: 1,
    };
    let write = |device: &mut TestDevice, textures: &[TextureId]| {
        let mut commands = device.new_command_buffer();
        for &texture in textures {
            device
                .begin_render(&mut commands, &pass(texture, LoadAction::Load))
                .unwrap();
            commands.end_encoding(&mut device.resolver()).unwrap();
            commands.surfaces.push(note(texture));
        }
        device.commit(commands).unwrap();
        row_copies(device)
    };
    let read = |device: &mut TestDevice| {
        let mut commands = device.new_command_buffer();
        commands.surfaces.push(note(texture));
        device.commit(commands).unwrap();
        row_copies(device)
    };
    assert_eq!(write(&mut device, &[texture]), [into, back]);
    assert_eq!(read(&mut device), []);
    assert_eq!(write(&mut device, &[texture]), [back]);
    assert_eq!(read(&mut device), []);
    let other = device
        .new_texture_from_buffer(buffer, &odd, 65_536, 4016)
        .unwrap();
    assert_eq!(
        write(&mut device, &[texture, other]),
        [into, back, back, into, into]
    );
    assert_eq!(read(&mut device), []);
    device.destroy_texture(other).unwrap();
    device.destroy_texture(texture).unwrap();
}

/// A rendered screen surface on a GPU of its own memory keeps a device
/// copy of both planes, whatever their rows: no command buffer refreshes
/// it before one uses it. One that writes it unreported fills it first,
/// while nothing filled it yet; a reported use fills it when the seed
/// changed; its own pass's encode writes it with the rows, so nothing is
/// copied after, nor back. The CPU makes the next use copy again, a buffer
/// over the surface the end of the command buffer that may write it.
#[test]
fn a_rendered_screen_surface_keeps_a_device_copy_of_both_planes() {
    let (width, height, alpha_offset) = (1680u32, 1050u32, 7_227_392u64);
    let mut device = device();
    let length = alpha_offset + u64::from(width) * u64::from(height);
    let buffer = buffer(&mut device, length);
    let planes = [
        PlaneLayout {
            offset: 0,
            bytes_per_row: u64::from(width) * 4,
        },
        PlaneLayout {
            offset: alpha_offset,
            bytes_per_row: u64::from(width),
        },
    ];
    let surface = descriptor(
        PixelFormat::Rgb10A8_2pXr10,
        width.into(),
        height.into(),
        TextureUsage::SHADER_READ | TextureUsage::RENDER_TARGET,
    );
    let screen = device
        .new_extended_plane_texture(buffer, &surface, planes)
        .unwrap();
    let both = [
        (true, 0, width, [width, height, 1]),
        (true, alpha_offset, width, [width, height, 1]),
    ];
    let note = |texture, seed| SurfaceNote {
        texture,
        surface: 9,
        seed,
    };
    let commit = |device: &mut TestDevice, notes: &[SurfaceNote], written: &[TextureId]| {
        let mut commands = device.new_command_buffer();
        commands.surfaces.extend_from_slice(notes);
        commands.written.extend_from_slice(written);
        device.commit(commands).unwrap();
        row_copies(device)
    };
    assert_eq!(commit(&mut device, &[], &[]), []);
    // Written unreported, never filled: filled first, every time.
    assert_eq!(commit(&mut device, &[], &[screen]), both);
    assert_eq!(commit(&mut device, &[], &[screen]), both);
    // Reported: once, then not while the seed holds.
    assert_eq!(commit(&mut device, &[note(Some(screen), 1)], &[]), both);
    assert_eq!(commit(&mut device, &[note(Some(screen), 1)], &[]), []);
    // Its own pass, of the surface reported: nothing copied before, after
    // or back.
    let mut request = pass(screen, LoadAction::Load);
    if let Some(color) = &mut request.color_attachments[0] {
        color.surface = Some((9, 1));
    }
    let mut commands = device.new_command_buffer();
    device.begin_render(&mut commands, &request).unwrap();
    commands.end_encoding(&mut device.resolver()).unwrap();
    commands.surfaces.push(note(Some(screen), 1));
    device.commit(commands).unwrap();
    assert_eq!(row_copies(&mut device), []);
    assert_eq!(commit(&mut device, &[note(Some(screen), 1)], &[]), []);
    // The CPU wrote the surface.
    assert_eq!(commit(&mut device, &[note(Some(screen), 2)], &[]), both);
    // A buffer over the surface, which any shader may write.
    assert_eq!(commit(&mut device, &[note(None, 2)], &[]), both);
    assert_eq!(commit(&mut device, &[note(Some(screen), 2)], &[]), []);
    device.destroy_texture(screen).unwrap();
}

/// The service's writes for the CPU (`replaceRegion`) change no seed: the
/// next command buffer refreshes the copies over the rows, whether or not
/// it names the texture, so one sampling it through an argument buffer
/// reads them.
#[test]
fn rows_the_service_writes_for_the_cpu_refresh_the_next_command_buffer() {
    let mut device = device();
    let buffer = buffer(&mut device, 1 << 16);
    let odd = descriptor(PixelFormat::R8Unorm, 40, 3, TextureUsage::SHADER_READ);
    let texture = device
        .new_texture_from_buffer(buffer, &odd, 16, 48)
        .unwrap();
    let copy = [(true, 16, 48, [40, 3, 1])];
    // Reported once: refreshed only where used and changed from then on.
    let mut commands = device.new_command_buffer();
    commands.surfaces.push(SurfaceNote {
        texture: Some(texture),
        surface: 3,
        seed: 1,
    });
    device.commit(commands).unwrap();
    assert_eq!(row_copies(&mut device), copy);
    commit_empty(&mut device);
    assert_eq!(row_copies(&mut device), []);
    let region = Region {
        slice: 0,
        level: 0,
        origin: [0; 3],
        size: [4, 1, 1],
    };
    let tight = Strides {
        bytes_per_row: 4,
        bytes_per_image: 0,
    };
    device
        .replace_region(texture, &region, &[1, 2, 3, 4], tight)
        .unwrap();
    commit_empty(&mut device);
    assert_eq!(row_copies(&mut device), copy);
    commit_empty(&mut device);
    assert_eq!(row_copies(&mut device), []);
    device.destroy_texture(texture).unwrap();
}
