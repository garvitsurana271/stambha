//! Records a [`Segment`]'s commands into a primary command buffer.
use super::{
    NativeBackend, failure, handle,
    objects::{self, extent, offset, stages, subresource},
    zero::BufferFill,
};
use crate::metal::{
    binding::{
        AccumulateArguments, AverageArguments, ComposeArguments, PushConstants, ReorderArguments,
        ResolveArguments, SelectArguments, TexelArguments,
    },
    command_buffer::Segment,
    error::{Error, Result},
    pass::ClearValue,
    pipeline::MAX_COLOR_ATTACHMENTS,
    pixel_format::BlockKernel,
    vulkan::{
        Access, StencilOp,
        command::{Attachment, Barrier, Command, DepthStencil, Rendering, VertexBuffer},
    },
};
use alloc::vec::Vec;
use ash::{ext, vk};
use core::sync::atomic::{AtomicU32, Ordering};

/// A clear of an image's stale subresources to zero.
#[derive(Clone)]
pub(super) struct Clear {
    pub image: vk::Image,
    pub aspects: vk::ImageAspectFlags,
    pub ranges: Vec<vk::ImageSubresourceRange>,
}

/// What a submission zeroes before its commands.
#[derive(Clone, Default)]
pub(super) struct Zero {
    pub fills: Vec<BufferFill>,
    pub clears: Vec<Clear>,
}

/// Records `segment` into `buffer`, first moving `adopt` (new images) from
/// `UNDEFINED` to `GENERAL`, then zeroing what `zero` names.
pub(super) fn segment(
    backend: &NativeBackend,
    buffer: vk::CommandBuffer,
    adopt: &[(vk::Image, vk::ImageAspectFlags)],
    zero: &Zero,
    segment: &Segment,
) -> Result<()> {
    // Below Vulkan 1.3 the dynamic-state and vertex-buffer commands exist
    // only under their EXT names: load those tables for this segment (the
    // snapshot's features say the extensions were offered).
    let ext = if backend.snapshot.identity.api_version < vk::API_VERSION_1_3 {
        (
            backend.snapshot.features.extended_dynamic_state.then(|| {
                ext::extended_dynamic_state::Device::new(&backend.instance, &backend.device)
            }),
            backend.snapshot.features.extended_dynamic_state2.then(|| {
                ext::extended_dynamic_state2::Device::new(&backend.instance, &backend.device)
            }),
        )
    } else {
        (None, None)
    };
    let recorder = Recorder {
        backend,
        buffer,
        ext,
    };
    let device = &backend.device;
    let begin =
        vk::CommandBufferBeginInfo::default().flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT);
    // SAFETY: the buffer was just allocated from the backend's pool.
    unsafe { device.begin_command_buffer(buffer, &begin) }.map_err(failure)?;
    recorder.adopt(adopt);
    recorder.zero(zero);
    recorder.bind_heap();
    segment
        .commands
        .iter()
        .try_for_each(|command| recorder.command(command))?;
    // SAFETY: the buffer is in the recording state.
    unsafe { device.end_command_buffer(buffer) }.map_err(failure)
}

struct Recorder<'a> {
    backend: &'a NativeBackend,
    buffer: vk::CommandBuffer,
    /// The pre-1.3 EXT dynamic-state tables, loaded for this segment.
    ext: (
        Option<ext::extended_dynamic_state::Device>,
        Option<ext::extended_dynamic_state2::Device>,
    ),
}

/// Stela diagnostics: the IOSurface of the pass being recorded and the seed
/// the guest reported for it, for the hasvk draw trace to name the target.
static DRAW_SURFACE: AtomicU32 = AtomicU32::new(0);
static DRAW_SEED: AtomicU32 = AtomicU32::new(0);

/// Reads the pass target the hasvk draw trace reports: its IOSurface and the
/// seed the guest reported. Diagnostic only; zero while no pass names one.
#[unsafe(no_mangle)]
pub extern "C" fn stela_draw_surface(surface: *mut u32, seed_start: *mut u32, seed_end: *mut u32) {
    let known = DRAW_SURFACE.load(Ordering::Relaxed);
    if !surface.is_null() {
        // SAFETY: the caller passed writable u32 slots.
        unsafe { surface.write(known) };
    }
    let seed = DRAW_SEED.load(Ordering::Relaxed);
    if !seed_start.is_null() {
        // SAFETY: as above.
        unsafe { seed_start.write(seed) };
    }
    if !seed_end.is_null() {
        let latest = crate::metal::device::pass_times::seed_of_surface(known).unwrap_or(seed);
        // SAFETY: as above.
        unsafe { seed_end.write(latest) };
    }
}

fn clear(value: ClearValue) -> vk::ClearValue {
    match value {
        ClearValue::Float(float32) => vk::ClearValue {
            color: vk::ClearColorValue { float32 },
        },
        ClearValue::Sint(int32) => vk::ClearValue {
            color: vk::ClearColorValue { int32 },
        },
        ClearValue::Uint(uint32) => vk::ClearValue {
            color: vk::ClearColorValue { uint32 },
        },
        ClearValue::DepthStencil { depth, stencil } => vk::ClearValue {
            depth_stencil: vk::ClearDepthStencilValue { depth, stencil },
        },
    }
}

fn viewport(viewport: &crate::metal::vulkan::command::Viewport) -> vk::Viewport {
    vk::Viewport {
        x: viewport.x,
        y: viewport.y,
        width: viewport.width,
        height: viewport.height,
        min_depth: viewport.min_depth,
        max_depth: viewport.max_depth,
    }
}

fn scissor(rect: &crate::metal::vulkan::command::Rect) -> vk::Rect2D {
    vk::Rect2D {
        offset: vk::Offset2D {
            x: rect.offset[0],
            y: rect.offset[1],
        },
        extent: vk::Extent2D {
            width: rect.extent[0],
            height: rect.extent[1],
        },
    }
}

/// `slots` converted, in `inline` when they fit, as a pass's color
/// attachments do (Metal's plans keep every slot, holes too), else in
/// `heap`: a pass allocates nothing for them.
fn converted<'a, S, T: Copy, const N: usize>(
    slots: &[S],
    inline: &'a mut [T; N],
    heap: &'a mut Vec<T>,
    convert: impl Fn(&S) -> T,
) -> &'a [T] {
    if slots.len() <= N {
        for (into, slot) in inline.iter_mut().zip(slots) {
            *into = convert(slot);
        }
        &inline[..slots.len()]
    } else {
        heap.extend(slots.iter().map(convert));
        heap
    }
}

fn attachment(attachment: &Attachment) -> vk::RenderingAttachmentInfo<'static> {
    let info = vk::RenderingAttachmentInfo::default()
        .image_view(handle(attachment.view.0))
        .image_layout(vk::ImageLayout::GENERAL)
        .load_op(vk::AttachmentLoadOp::from_raw(
            attachment.load_op.raw() as i32
        ))
        .store_op(vk::AttachmentStoreOp::from_raw(
            attachment.store_op.raw() as i32
        ))
        .clear_value(clear(attachment.clear));
    match attachment.resolve {
        None => info,
        Some((mode, view)) => info
            .resolve_mode(vk::ResolveModeFlags::from_raw(mode.bits()))
            .resolve_image_view(handle(view.0))
            .resolve_image_layout(vk::ImageLayout::GENERAL),
    }
}

fn access(access: Access) -> vk::AccessFlags2 {
    vk::AccessFlags2::from_raw(access.bits())
}

fn stencil_op(op: StencilOp) -> vk::StencilOp {
    vk::StencilOp::from_raw(op.raw() as i32)
}

fn compare_op(op: crate::metal::vulkan::CompareOp) -> vk::CompareOp {
    vk::CompareOp::from_raw(op.raw() as i32)
}

fn unsupported<'a, T>(fns: Option<&'a T>, name: &'static str) -> Result<&'a T> {
    fns.ok_or(Error::Unsupported(name))
}

impl Recorder<'_> {
    fn device(&self) -> &ash::Device {
        &self.backend.device
    }

    fn adopt(&self, images: &[(vk::Image, vk::ImageAspectFlags)]) {
        if images.is_empty() {
            return;
        }
        let barriers: Vec<_> = images
            .iter()
            .map(|&(image, aspects)| {
                vk::ImageMemoryBarrier2::default()
                    .dst_stage_mask(vk::PipelineStageFlags2::ALL_COMMANDS)
                    .dst_access_mask(vk::AccessFlags2::MEMORY_READ | vk::AccessFlags2::MEMORY_WRITE)
                    .old_layout(vk::ImageLayout::UNDEFINED)
                    .new_layout(vk::ImageLayout::GENERAL)
                    .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                    .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                    .image(image)
                    .subresource_range(objects::whole(aspects))
            })
            .collect();
        let dependency = vk::DependencyInfo::default().image_memory_barriers(&barriers);
        // SAFETY: the images are alive and no earlier command used them.
        unsafe {
            self.device()
                .cmd_pipeline_barrier2(self.buffer, &dependency)
        };
    }

    /// Fills `zero`'s buffer ranges and clears its image subresources to
    /// zero, ordered after all earlier work and before every later command.
    /// Zero bits are zero in every color format's clear type, so one value
    /// clears any of them.
    fn zero(&self, zero: &Zero) {
        if zero.fills.is_empty() && zero.clears.is_empty() {
            return;
        }
        let device = self.device();
        let barrier = |src_stage, src_access, dst_stage, dst_access| {
            let memory = [vk::MemoryBarrier2::default()
                .src_stage_mask(src_stage)
                .src_access_mask(src_access)
                .dst_stage_mask(dst_stage)
                .dst_access_mask(dst_access)];
            let dependency = vk::DependencyInfo::default().memory_barriers(&memory);
            // SAFETY: the buffer is recording.
            unsafe { device.cmd_pipeline_barrier2(self.buffer, &dependency) };
        };
        barrier(
            vk::PipelineStageFlags2::ALL_COMMANDS,
            vk::AccessFlags2::MEMORY_WRITE,
            vk::PipelineStageFlags2::ALL_TRANSFER,
            vk::AccessFlags2::TRANSFER_WRITE,
        );
        for fill in &zero.fills {
            // SAFETY: the buffer is alive and was created with transfer-
            // destination usage; offset and size are words in it.
            unsafe {
                device.cmd_fill_buffer(self.buffer, fill.buffer, fill.offset, fill.size, 0);
            }
        }
        let depth_stencil = vk::ImageAspectFlags::DEPTH | vk::ImageAspectFlags::STENCIL;
        for clear in &zero.clears {
            let (image, aspects, ranges) = (clear.image, clear.aspects, clear.ranges.as_slice());
            // SAFETY: the image is alive, in GENERAL, and was created with
            // transfer-destination usage, as every texture image is.
            unsafe {
                if aspects.intersects(depth_stencil) {
                    let value = vk::ClearDepthStencilValue {
                        depth: 0.0,
                        stencil: 0,
                    };
                    device.cmd_clear_depth_stencil_image(
                        self.buffer,
                        image,
                        vk::ImageLayout::GENERAL,
                        &value,
                        ranges,
                    );
                } else {
                    let value = vk::ClearColorValue { uint32: [0; 4] };
                    device.cmd_clear_color_image(
                        self.buffer,
                        image,
                        vk::ImageLayout::GENERAL,
                        &value,
                        ranges,
                    );
                }
            }
        }
        barrier(
            vk::PipelineStageFlags2::ALL_TRANSFER,
            vk::AccessFlags2::TRANSFER_WRITE,
            vk::PipelineStageFlags2::ALL_COMMANDS,
            vk::AccessFlags2::MEMORY_READ | vk::AccessFlags2::MEMORY_WRITE,
        );
    }

    fn bind_heap(&self) {
        let sets = [self.backend.heap.set];
        for point in [
            vk::PipelineBindPoint::GRAPHICS,
            vk::PipelineBindPoint::COMPUTE,
        ] {
            // SAFETY: the heap set matches set 0 of the pipeline layout.
            unsafe {
                self.device().cmd_bind_descriptor_sets(
                    self.buffer,
                    point,
                    self.backend.layout,
                    0,
                    &sets,
                    &[],
                );
            }
        }
    }

    fn push_constants(&self, constants: &PushConstants) {
        // SAFETY: the range is the layout's single push-constant range.
        unsafe {
            self.device().cmd_push_constants(
                self.buffer,
                self.backend.layout,
                vk::ShaderStageFlags::ALL,
                0,
                &constants.encode(),
            );
        }
    }

    fn barrier(&self, barrier: &Barrier, flags: vk::DependencyFlags) {
        let barriers = [vk::MemoryBarrier2::default()
            .src_stage_mask(stages(barrier.src_stages))
            .src_access_mask(access(barrier.src_access))
            .dst_stage_mask(stages(barrier.dst_stages))
            .dst_access_mask(access(barrier.dst_access))];
        let dependency = vk::DependencyInfo::default()
            .dependency_flags(flags)
            .memory_barriers(&barriers);
        // SAFETY: a global memory barrier outside a render pass or inside
        // one the Metal layer split for it, or a by-region barrier among
        // framebuffer-space stages within a pass instance.
        unsafe {
            self.device()
                .cmd_pipeline_barrier2(self.buffer, &dependency)
        };
    }

    fn begin_rendering(&self, rendering: &Rendering) {
        let (surface, seed) = rendering.surface.unwrap_or((0, 0));
        DRAW_SURFACE.store(surface, Ordering::Relaxed);
        DRAW_SEED.store(seed, Ordering::Relaxed);
        let mut inline = [vk::RenderingAttachmentInfo::default(); MAX_COLOR_ATTACHMENTS];
        let mut heap = Vec::new();
        let colors = converted(&rendering.color, &mut inline, &mut heap, |slot| {
            slot.as_ref().map_or_else(Default::default, attachment)
        });
        let depth = rendering.depth.as_ref().map(attachment);
        let stencil = rendering.stencil.as_ref().map(attachment);
        let [width, height] = rendering.extent;
        let mut info = vk::RenderingInfo::default()
            .render_area(vk::Rect2D {
                offset: vk::Offset2D::default(),
                extent: vk::Extent2D { width, height },
            })
            .layer_count(rendering.layer_count)
            .color_attachments(colors);
        if let Some(depth) = depth.as_ref() {
            info = info.depth_attachment(depth);
        }
        if let Some(stencil) = stencil.as_ref() {
            info = info.stencil_attachment(stencil);
        }
        // SAFETY: every view is alive and in `GENERAL`.
        unsafe { self.device().cmd_begin_rendering(self.buffer, &info) };
    }

    fn depth_stencil(&self, state: &DepthStencil) {
        let device = self.device();
        let buffer = self.buffer;
        let faces = [vk::StencilFaceFlags::FRONT, vk::StencilFaceFlags::BACK];
        // Below Vulkan 1.3 these states' commands exist only as their
        // EXT_extended_dynamic_state names (see `command`).
        let ext = (self.backend.snapshot.identity.api_version < vk::API_VERSION_1_3)
            .then(|| self.ext.0.as_ref())
            .flatten();
        // SAFETY: each state is dynamic in every graphics pipeline.
        unsafe {
            match ext {
                Some(ext) => {
                    ext.cmd_set_depth_test_enable(buffer, state.depth_test);
                    ext.cmd_set_depth_write_enable(buffer, state.depth_write);
                    ext.cmd_set_depth_compare_op(buffer, compare_op(state.depth_compare));
                    ext.cmd_set_stencil_test_enable(buffer, state.stencil_test);
                }
                None if self.backend.snapshot.identity.api_version >= vk::API_VERSION_1_3 => {
                    device.cmd_set_depth_test_enable(buffer, state.depth_test);
                    device.cmd_set_depth_write_enable(buffer, state.depth_write);
                    device.cmd_set_depth_compare_op(buffer, compare_op(state.depth_compare));
                    device.cmd_set_stencil_test_enable(buffer, state.stencil_test);
                }
                None => {}
            }
            for (face, (fail, pass, depth_fail, compare, compare_mask, write_mask)) in
                faces.into_iter().zip(state.faces)
            {
                match ext {
                    Some(ext) => {
                        ext.cmd_set_stencil_op(
                            buffer,
                            face,
                            stencil_op(fail),
                            stencil_op(pass),
                            stencil_op(depth_fail),
                            compare_op(compare),
                        );
                    }
                    None if self.backend.snapshot.identity.api_version >= vk::API_VERSION_1_3 => {
                        device.cmd_set_stencil_op(
                            buffer,
                            face,
                            stencil_op(fail),
                            stencil_op(pass),
                            stencil_op(depth_fail),
                            compare_op(compare),
                        );
                    }
                    None => {}
                }
                device.cmd_set_stencil_compare_mask(buffer, face, compare_mask);
                device.cmd_set_stencil_write_mask(buffer, face, write_mask);
            }
        }
    }

    /// Binds runs of buffers that all set, or all keep, their strides:
    /// `pStrides` covers every buffer of a call or none.
    fn bind_vertex_buffers(&self, first: u32, buffers: &[VertexBuffer]) -> Result<()> {
        // vkCmdBindVertexBuffers2 is core in Vulkan 1.3 and EXT in
        // VK_EXT_extended_dynamic_state below it: pick by version, and
        // refuse rather than call a missing core entry point.
        let core = self.backend.snapshot.identity.api_version >= vk::API_VERSION_1_3;
        let ext = self.ext.0.as_ref();
        if !core && ext.is_none() {
            return Err(Error::Unsupported(
                "vertex buffers without Vulkan 1.3 or VK_EXT_extended_dynamic_state",
            ));
        }
        if let [vertex] = buffers {
            let handles = [handle(vertex.buffer.0)];
            let offsets = [vertex.offset];
            let sizes = [vertex.size];
            let strides = vertex.stride.as_ref().map(core::slice::from_ref);
            // SAFETY: the buffer is alive with vertex-buffer usage.
            unsafe {
                match ext {
                    Some(ext) if !core => {
                        ext.cmd_bind_vertex_buffers2(
                            self.buffer,
                            first,
                            &handles,
                            &offsets,
                            Some(&sizes),
                            strides,
                        );
                    }
                    _ => {
                        self.device().cmd_bind_vertex_buffers2(
                            self.buffer,
                            first,
                            &handles,
                            &offsets,
                            Some(&sizes),
                            strides,
                        );
                    }
                }
            }
            return Ok(());
        }
        let mut binding = first;
        for run in buffers.chunk_by(|a, b| a.stride.is_some() == b.stride.is_some()) {
            let handles: Vec<vk::Buffer> =
                run.iter().map(|vertex| handle(vertex.buffer.0)).collect();
            let offsets: Vec<u64> = run.iter().map(|vertex| vertex.offset).collect();
            let sizes: Vec<u64> = run.iter().map(|vertex| vertex.size).collect();
            let strides: Option<Vec<u64>> = run.iter().map(|vertex| vertex.stride).collect();
            // SAFETY: the buffers are alive with vertex-buffer usage.
            unsafe {
                match ext {
                    Some(ext) if !core => {
                        ext.cmd_bind_vertex_buffers2(
                            self.buffer,
                            binding,
                            &handles,
                            &offsets,
                            Some(&sizes),
                            strides.as_deref(),
                        );
                    }
                    _ => {
                        self.device().cmd_bind_vertex_buffers2(
                            self.buffer,
                            binding,
                            &handles,
                            &offsets,
                            Some(&sizes),
                            strides.as_deref(),
                        );
                    }
                }
            }
            binding += run.len() as u32;
        }
        Ok(())
    }

    /// Dispatches an internal kernel over `threads` with `arguments` in the
    /// push constants.
    fn internal(
        &self,
        pipeline: vk::Pipeline,
        arguments: u64,
        threads: u32,
        workgroup: u32,
    ) -> Result<()> {
        // The kernel reaches `arguments` through a buffer device address.
        // Without the feature no upload has one (it is zero or its offset),
        // so refuse before the dispatch rather than run it on a bad address.
        // A zero-thread dispatch runs nothing, so it needs no address.
        if threads > 0 && !self.backend.snapshot.features.buffer_device_address {
            return Err(Error::Unsupported(
                "internal kernels reach their arguments by buffer device address",
            ));
        }
        // SAFETY: the internal pipeline uses the device's pipeline layout.
        unsafe {
            self.device()
                .cmd_bind_pipeline(self.buffer, vk::PipelineBindPoint::COMPUTE, pipeline);
        }
        self.push_constants(&PushConstants {
            arguments,
            ..PushConstants::default()
        });
        let groups = threads.div_ceil(workgroup);
        // SAFETY: the kernel reads only `arguments` and the addresses in it.
        unsafe { self.device().cmd_dispatch(self.buffer, groups, 1, 1) };
        Ok(())
    }

    fn command(&self, command: &Command) -> Result<()> {
        let device = self.device();
        let buffer = self.buffer;
        let fns = &self.backend.fns;
        // Below Vulkan 1.3 the dynamic-state commands exist only under
        // their EXT names: a device admitted through those features (a
        // 1.2 hasvk) has no core entry points to call.
        let core_dynamic = self.backend.snapshot.identity.api_version >= vk::API_VERSION_1_3;
        // SAFETY: for every call below, the Metal layer records commands valid
        // for the device's features over live objects, and each dynamic
        // state it sets is dynamic in the bound pipeline.
        unsafe {
            match command {
                Command::Barrier(barrier) => self.barrier(barrier, vk::DependencyFlags::empty()),
                Command::RegionBarrier(barrier) => {
                    self.barrier(barrier, vk::DependencyFlags::BY_REGION)
                }
                Command::BeginRendering(rendering) => self.begin_rendering(rendering),
                Command::EndRendering => {
                    device.cmd_end_rendering(buffer);
                    DRAW_SURFACE.store(0, Ordering::Relaxed);
                    DRAW_SEED.store(0, Ordering::Relaxed);
                }
                &Command::BindPipeline {
                    bind_point,
                    pipeline,
                } => device.cmd_bind_pipeline(
                    buffer,
                    vk::PipelineBindPoint::from_raw(bind_point.raw() as i32),
                    handle(pipeline.0),
                ),
                Command::PushConstants(constants) => self.push_constants(constants),
                Command::SetViewport(set) => {
                    if core_dynamic {
                        device.cmd_set_viewport_with_count(buffer, &[viewport(set)]);
                    } else if let Some(state) = self.ext.0.as_ref() {
                        state.cmd_set_viewport_with_count(buffer, &[viewport(set)]);
                    } else {
                        return Err(Error::Unsupported(
                            "viewport state without Vulkan 1.3 or VK_EXT_extended_dynamic_state",
                        ));
                    }
                }
                Command::SetViewports(viewports) => {
                    let viewports: Vec<_> = viewports.iter().map(viewport).collect();
                    if core_dynamic {
                        device.cmd_set_viewport_with_count(buffer, &viewports);
                    } else if let Some(state) = self.ext.0.as_ref() {
                        state.cmd_set_viewport_with_count(buffer, &viewports);
                    } else {
                        return Err(Error::Unsupported(
                            "viewport state without Vulkan 1.3 or VK_EXT_extended_dynamic_state",
                        ));
                    }
                }
                Command::SetScissor(rect) => {
                    if core_dynamic {
                        device.cmd_set_scissor_with_count(buffer, &[scissor(rect)]);
                    } else if let Some(state) = self.ext.0.as_ref() {
                        state.cmd_set_scissor_with_count(buffer, &[scissor(rect)]);
                    } else {
                        return Err(Error::Unsupported(
                            "scissor state without Vulkan 1.3 or VK_EXT_extended_dynamic_state",
                        ));
                    }
                }
                Command::SetScissors(rects) => {
                    let rects: Vec<_> = rects.iter().map(scissor).collect();
                    if core_dynamic {
                        device.cmd_set_scissor_with_count(buffer, &rects);
                    } else if let Some(state) = self.ext.0.as_ref() {
                        state.cmd_set_scissor_with_count(buffer, &rects);
                    } else {
                        return Err(Error::Unsupported(
                            "scissor state without Vulkan 1.3 or VK_EXT_extended_dynamic_state",
                        ));
                    }
                }
                &Command::SetDepthBias {
                    enable,
                    constant,
                    clamp,
                    slope,
                } => {
                    if core_dynamic {
                        device.cmd_set_depth_bias_enable(buffer, enable);
                    } else if let Some(state2) = self.ext.1.as_ref() {
                        state2.cmd_set_depth_bias_enable(buffer, enable);
                    }
                    if let Some(bias) = fns.depth_bias.as_ref() {
                        let info = vk::DepthBiasInfoEXT::default()
                            .depth_bias_constant_factor(constant)
                            .depth_bias_clamp(clamp)
                            .depth_bias_slope_factor(slope);
                        (bias.fp().cmd_set_depth_bias2_ext)(buffer, &info);
                    } else if enable {
                        // Gen7.5 has no VK_EXT_depth_bias_control, and the
                        // core call's floats cannot cross to Mesa on this
                        // target (see the `depth_bias` bridge in native.rs):
                        // refuse an enabled bias rather than record a wrong
                        // one. A disabled bias was recorded above and needs
                        // no value command (clear-only passes emit this).
                        return Err(Error::Unsupported(
                            "depth bias without VK_EXT_depth_bias_control",
                        ));
                    }
                }
                Command::SetBlendConstants(constants) => {
                    device.cmd_set_blend_constants(buffer, constants);
                }
                &Command::SetStencilReference { front, back } => {
                    device.cmd_set_stencil_reference(buffer, vk::StencilFaceFlags::FRONT, front);
                    device.cmd_set_stencil_reference(buffer, vk::StencilFaceFlags::BACK, back);
                }
                Command::SetDepthStencil(state) => self.depth_stencil(state),
                Command::SetCullMode(mode) => {
                    if core_dynamic {
                        device.cmd_set_cull_mode(buffer, vk::CullModeFlags::from_raw(mode.bits()));
                    } else if let Some(state) = self.ext.0.as_ref() {
                        state.cmd_set_cull_mode(buffer, vk::CullModeFlags::from_raw(mode.bits()));
                    }
                }
                Command::SetFrontFace(face) => {
                    if core_dynamic {
                        device
                            .cmd_set_front_face(buffer, vk::FrontFace::from_raw(face.raw() as i32));
                    } else if let Some(state) = self.ext.0.as_ref() {
                        state
                            .cmd_set_front_face(buffer, vk::FrontFace::from_raw(face.raw() as i32));
                    }
                }
                Command::SetPrimitiveTopology(topology) => {
                    if core_dynamic {
                        device.cmd_set_primitive_topology(
                            buffer,
                            vk::PrimitiveTopology::from_raw(topology.raw() as i32),
                        );
                    } else if let Some(state) = self.ext.0.as_ref() {
                        state.cmd_set_primitive_topology(
                            buffer,
                            vk::PrimitiveTopology::from_raw(topology.raw() as i32),
                        );
                    }
                }
                &Command::SetPrimitiveRestart(enable) => {
                    if core_dynamic {
                        device.cmd_set_primitive_restart_enable(buffer, enable);
                    } else if let Some(state2) = self.ext.1.as_ref() {
                        state2.cmd_set_primitive_restart_enable(buffer, enable);
                    }
                }
                &Command::SetRasterizerDiscard(enable) => {
                    if core_dynamic {
                        device.cmd_set_rasterizer_discard_enable(buffer, enable);
                    } else if let Some(state2) = self.ext.1.as_ref() {
                        state2.cmd_set_rasterizer_discard_enable(buffer, enable);
                    }
                }
                Command::SetPolygonMode(mode) => {
                    // Gen7.5 has no VK_EXT_extended_dynamic_state3. The
                    // pipeline's rasterizer state already names its polygon
                    // mode, so a dynamic line mode is a hint this device drops
                    // rather than a reason to refuse the whole command buffer.
                    if let Some(state3) = fns.dynamic_state3.as_ref() {
                        state3.cmd_set_polygon_mode(
                            buffer,
                            vk::PolygonMode::from_raw(mode.raw() as i32),
                        );
                    }
                }
                &Command::SetDepthClamp(clamp) => {
                    // Same extension: without it the pipeline's static depth
                    // clamp and clip state stands; Metal's clamp-everything
                    // rule cannot be applied dynamically.
                    if let Some(state3) = fns.dynamic_state3.as_ref() {
                        // Metal clamps every fragment's depth, a shader's output
                        // too, to the viewport's range in both clip modes, which
                        // Vulkan does only with depth clamp on; the mode only
                        // chooses whether primitives are also clipped.
                        state3.cmd_set_depth_clamp_enable(buffer, true);
                        state3.cmd_set_depth_clip_enable(buffer, !clamp);
                    }
                }
                Command::SetSampleLocations { samples, locations } => {
                    if let Some(state3) = fns.dynamic_state3.as_ref() {
                        state3.cmd_set_sample_locations_enable(buffer, !locations.is_empty());
                        if !locations.is_empty() {
                            if let Some(sample_locations) = fns.sample_locations.as_ref() {
                                let locations: Vec<_> = locations
                                    .iter()
                                    .map(|&[x, y]| vk::SampleLocationEXT { x, y })
                                    .collect();
                                let info = vk::SampleLocationsInfoEXT::default()
                                    .sample_locations_per_pixel(vk::SampleCountFlags::from_raw(
                                        samples.bits(),
                                    ))
                                    .sample_location_grid_size(vk::Extent2D {
                                        width: 1,
                                        height: 1,
                                    })
                                    .sample_locations(&locations);
                                sample_locations.cmd_set_sample_locations(buffer, &info);
                            }
                        }
                    }
                }
                Command::BindVertexBuffers { first, buffers } => {
                    self.bind_vertex_buffers(*first, buffers)?;
                }
                &Command::BindIndexBuffer {
                    buffer: index,
                    offset,
                    index_type,
                } => device.cmd_bind_index_buffer(
                    buffer,
                    handle(index.0),
                    offset,
                    vk::IndexType::from_raw(index_type.raw() as i32),
                ),
                &Command::Draw {
                    vertex_count,
                    instance_count,
                    first_vertex,
                    first_instance,
                } => device.cmd_draw(
                    buffer,
                    vertex_count,
                    instance_count,
                    first_vertex,
                    first_instance,
                ),
                &Command::DrawIndexed {
                    index_count,
                    instance_count,
                    first_index,
                    vertex_offset,
                    first_instance,
                } => device.cmd_draw_indexed(
                    buffer,
                    index_count,
                    instance_count,
                    first_index,
                    vertex_offset,
                    first_instance,
                ),
                &Command::DrawIndirect {
                    buffer: arguments,
                    offset,
                } => device.cmd_draw_indirect(
                    buffer,
                    handle(arguments.0),
                    offset,
                    1,
                    size_of::<vk::DrawIndirectCommand>() as u32,
                ),
                &Command::DrawIndexedIndirect {
                    buffer: arguments,
                    offset,
                } => device.cmd_draw_indexed_indirect(
                    buffer,
                    handle(arguments.0),
                    offset,
                    1,
                    size_of::<vk::DrawIndexedIndirectCommand>() as u32,
                ),
                &Command::DrawMeshTasks([x, y, z]) => {
                    unsupported(fns.mesh.as_ref(), "mesh shaders")?
                        .cmd_draw_mesh_tasks(buffer, x, y, z);
                }
                &Command::DrawMeshTasksIndirect {
                    buffer: arguments,
                    offset,
                } => unsupported(fns.mesh.as_ref(), "mesh shaders")?.cmd_draw_mesh_tasks_indirect(
                    buffer,
                    handle(arguments.0),
                    offset,
                    1,
                    size_of::<vk::DrawMeshTasksIndirectCommandEXT>() as u32,
                ),
                &Command::Dispatch([x, y, z]) => device.cmd_dispatch(buffer, x, y, z),
                &Command::DispatchIndirect {
                    buffer: arguments,
                    offset,
                } => device.cmd_dispatch_indirect(buffer, handle(arguments.0), offset),
                Command::CopyBuffer { src, dst, region } => {
                    let region = vk::BufferCopy2::default()
                        .src_offset(region.src_offset)
                        .dst_offset(region.dst_offset)
                        .size(region.size);
                    let info = vk::CopyBufferInfo2::default()
                        .src_buffer(handle(src.0))
                        .dst_buffer(handle(dst.0))
                        .regions(core::slice::from_ref(&region));
                    device.cmd_copy_buffer2(buffer, &info);
                }
                Command::CopyBufferRegions { src, dst, regions } => {
                    let regions: Vec<_> = regions
                        .iter()
                        .map(|region| {
                            vk::BufferCopy2::default()
                                .src_offset(region.src_offset)
                                .dst_offset(region.dst_offset)
                                .size(region.size)
                        })
                        .collect();
                    let info = vk::CopyBufferInfo2::default()
                        .src_buffer(handle(src.0))
                        .dst_buffer(handle(dst.0))
                        .regions(&regions);
                    device.cmd_copy_buffer2(buffer, &info);
                }
                Command::CopyBufferToImage { src, dst, region } => {
                    let region = buffer_image(region);
                    let info = vk::CopyBufferToImageInfo2::default()
                        .src_buffer(handle(src.0))
                        .dst_image(handle(dst.0))
                        .dst_image_layout(vk::ImageLayout::GENERAL)
                        .regions(core::slice::from_ref(&region));
                    device.cmd_copy_buffer_to_image2(buffer, &info);
                }
                Command::CopyImageToBuffer { src, dst, region } => {
                    let region = buffer_image(region);
                    let info = vk::CopyImageToBufferInfo2::default()
                        .src_image(handle(src.0))
                        .src_image_layout(vk::ImageLayout::GENERAL)
                        .dst_buffer(handle(dst.0))
                        .regions(core::slice::from_ref(&region));
                    device.cmd_copy_image_to_buffer2(buffer, &info);
                }
                Command::CopyImage { src, dst, regions } => {
                    let regions: Vec<_> = regions
                        .iter()
                        .map(|region| {
                            vk::ImageCopy2::default()
                                .src_subresource(subresource(region.src))
                                .src_offset(offset(region.src_offset))
                                .dst_subresource(subresource(region.dst))
                                .dst_offset(offset(region.dst_offset))
                                .extent(extent(region.extent))
                        })
                        .collect();
                    let info = vk::CopyImageInfo2::default()
                        .src_image(handle(src.0))
                        .src_image_layout(vk::ImageLayout::GENERAL)
                        .dst_image(handle(dst.0))
                        .dst_image_layout(vk::ImageLayout::GENERAL)
                        .regions(&regions);
                    device.cmd_copy_image2(buffer, &info);
                }
                Command::BlitImage {
                    src,
                    dst,
                    regions,
                    filter,
                } => {
                    let regions: Vec<_> = regions
                        .iter()
                        .map(|region| {
                            vk::ImageBlit2::default()
                                .src_subresource(subresource(region.src))
                                .src_offsets(region.src_bounds.map(offset))
                                .dst_subresource(subresource(region.dst))
                                .dst_offsets(region.dst_bounds.map(offset))
                        })
                        .collect();
                    let info = vk::BlitImageInfo2::default()
                        .src_image(handle(src.0))
                        .src_image_layout(vk::ImageLayout::GENERAL)
                        .dst_image(handle(dst.0))
                        .dst_image_layout(vk::ImageLayout::GENERAL)
                        .regions(&regions)
                        .filter(vk::Filter::from_raw(filter.raw() as i32));
                    device.cmd_blit_image2(buffer, &info);
                }
                &Command::ClearColorImage { image, value } => {
                    let range = vk::ImageSubresourceRange::default()
                        .aspect_mask(vk::ImageAspectFlags::COLOR)
                        .level_count(1)
                        .layer_count(1);
                    // A color clear value's union member is the color one.
                    let color = clear(value).color;
                    device.cmd_clear_color_image(
                        buffer,
                        handle(image.0),
                        vk::ImageLayout::GENERAL,
                        &color,
                        &[range],
                    );
                }
                &Command::FillBuffer {
                    buffer: target,
                    offset,
                    size,
                    data,
                } => device.cmd_fill_buffer(buffer, handle(target.0), offset, size, data),
                &Command::ResetQueryPool { pool, first, count } => {
                    device.cmd_reset_query_pool(buffer, handle(pool.0), first, count);
                }
                &Command::BeginQuery {
                    pool,
                    query,
                    precise,
                } => {
                    let flags = if precise {
                        vk::QueryControlFlags::PRECISE
                    } else {
                        vk::QueryControlFlags::empty()
                    };
                    device.cmd_begin_query(buffer, handle(pool.0), query, flags);
                }
                &Command::EndQuery { pool, query } => {
                    device.cmd_end_query(buffer, handle(pool.0), query);
                }
                &Command::WriteTimestamp { pool, query, stage } => {
                    device.cmd_write_timestamp2(buffer, stages(stage), handle(pool.0), query);
                }
                &Command::CopyQueryResults {
                    pool,
                    first,
                    count,
                    dst,
                    offset,
                    stride,
                    wait,
                } => {
                    let mut flags = vk::QueryResultFlags::TYPE_64;
                    if wait {
                        flags |= vk::QueryResultFlags::WAIT;
                    }
                    device.cmd_copy_query_pool_results(
                        buffer,
                        handle(pool.0),
                        first,
                        count,
                        handle(dst.0),
                        offset,
                        stride,
                        flags,
                    );
                }
                &Command::AccumulateResults { arguments, runs } => self.internal(
                    self.backend.accumulate,
                    arguments,
                    runs,
                    AccumulateArguments::WORKGROUP_SIZE,
                )?,
                &Command::SelectCommands { arguments, count } => self.internal(
                    self.backend.select,
                    arguments,
                    count,
                    SelectArguments::WORKGROUP_SIZE,
                )?,
                &Command::ResolveDraws { arguments, count } => self.internal(
                    self.backend.resolve_draws,
                    arguments,
                    count,
                    ResolveArguments::WORKGROUP_SIZE,
                )?,
                &Command::ResolveDispatches { arguments, count } => self.internal(
                    self.backend.resolve_dispatches,
                    arguments,
                    count,
                    ResolveArguments::WORKGROUP_SIZE,
                )?,
                &Command::StoreTexels { arguments, count } => self.internal(
                    self.backend.store_texels,
                    arguments,
                    count,
                    TexelArguments::WORKGROUP_SIZE,
                )?,
                &Command::LoadTexels { arguments, count } => self.internal(
                    self.backend.load_texels,
                    arguments,
                    count,
                    TexelArguments::WORKGROUP_SIZE,
                )?,
                &Command::DecodeBlocks {
                    kernel: BlockKernel::Etc,
                    arguments,
                    count,
                } => self.internal(
                    self.backend.decode_etc,
                    arguments,
                    count,
                    TexelArguments::WORKGROUP_SIZE,
                )?,
                &Command::DecodeBlocks {
                    kernel: BlockKernel::Pvrtc,
                    arguments,
                    count,
                } => self.internal(
                    self.backend.decode_pvrtc,
                    arguments,
                    count,
                    TexelArguments::WORKGROUP_SIZE,
                )?,
                &Command::DecodeBlocks {
                    kernel: BlockKernel::Astc,
                    arguments,
                    count,
                } => self.internal(
                    self.backend.decode_astc,
                    arguments,
                    count,
                    TexelArguments::WORKGROUP_SIZE,
                )?,
                &Command::ReorderBlocks { arguments, count } => self.internal(
                    self.backend.reorder_blocks,
                    arguments,
                    count,
                    ReorderArguments::WORKGROUP_SIZE,
                )?,
                &Command::Compose { arguments, count } => self.internal(
                    self.backend.compose,
                    arguments,
                    count,
                    ComposeArguments::WORKGROUP_SIZE,
                )?,
                &Command::AverageSamples { arguments, count } => self.internal(
                    self.backend.average_samples,
                    arguments,
                    count,
                    AverageArguments::WORKGROUP_SIZE,
                )?,
                &Command::BeginConditionalRendering {
                    buffer: flags,
                    offset,
                } => {
                    let info = vk::ConditionalRenderingBeginInfoEXT::default()
                        .buffer(handle(flags.0))
                        .offset(offset);
                    (fns.conditional.fp().cmd_begin_conditional_rendering_ext)(buffer, &info);
                }
                Command::EndConditionalRendering => {
                    (fns.conditional.fp().cmd_end_conditional_rendering_ext)(buffer);
                }
                Command::ExecuteGeneratedCommands(commands) => {
                    self.backend.generated().execute(buffer, commands);
                }
            }
        }
        Ok(())
    }
}

fn buffer_image(
    region: &crate::metal::vulkan::command::BufferImageCopy,
) -> vk::BufferImageCopy2<'static> {
    vk::BufferImageCopy2::default()
        .buffer_offset(region.buffer_offset)
        .buffer_row_length(region.buffer_row_length)
        .buffer_image_height(region.buffer_image_height)
        .image_subresource(subresource(region.subresource))
        .image_offset(offset(region.offset))
        .image_extent(extent(region.extent))
}

#[cfg(test)]
mod tests {
    use super::converted;
    use alloc::vec::Vec;

    /// Slots that fit convert in place; more than fit convert into the
    /// heap; none convert to none.
    #[test]
    fn color_slots_convert_in_place_when_they_fit() {
        let double = |slot: &Option<u32>| slot.map_or(0, |value| value * 2);
        let (mut inline, mut heap) = ([0; 4], Vec::new());
        let slots = [Some(1), None, Some(3)];
        assert_eq!(converted(&slots, &mut inline, &mut heap, double), [2, 0, 6]);
        assert!(heap.capacity() == 0);
        let (mut inline, mut heap) = ([0; 2], Vec::new());
        assert_eq!(converted(&slots, &mut inline, &mut heap, double), [2, 0, 6]);
        let (mut inline, mut heap) = ([0; 2], Vec::new());
        assert!(converted(&[], &mut inline, &mut heap, double).is_empty());
    }
}
