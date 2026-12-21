//! Commands of `MTLRenderCommandEncoder`.
use super::{
    Payload, SurfaceSeeds, binding, count, depth_stencil_state, grid, index_type, primitive, size,
};
use crate::metal::{
    abi::{
        BarrierScope, CullMode, DepthClipMode, LoadAction, MultisampleDepthResolveFilter,
        MultisampleStencilResolveFilter, RenderStages, StoreAction, StoreActionOptions,
        TriangleFillMode, VisibilityResultMode, VisibilityResultType, Winding,
    },
    command_buffer::{
        CommandBuffer,
        render::{PassBoundary, ScissorRect, Viewport},
    },
    compiler::DEFERRED,
    device::{
        BufferId, ComputePipelineId, CounterBufferId, RenderPipelineId, TextureId,
        queue::{AttachmentRequest, RenderPassRequest},
    },
    error::Error,
    pass::{AttachmentSlot, TileMemory},
    pipeline::MAX_COLOR_ATTACHMENTS,
    pixel_format::Encoding,
    service::{
        Service, boolean, decode, decode_bits,
        pipelines::render_stage,
        wire::{
            self, Fault, Status,
            commands::{
                BeginRender, BlendColor, ColorStoreAction, ColorStoreActionOptions,
                CounterSampleRecord, DepthBias, DrawIndexed, DrawIndexedIndirect, DrawIndirect,
                DrawMesh, DrawMeshIndirect, DrawPatches, DrawPatchesIndirect, DrawPrimitives,
                FactorBuffer, FactorScale, Mode, PassAttachmentRecord, PassBoundaryCode,
                RenderBarrier, RenderCode, ScissorRecord, SetPipeline, SetThreadgroupMemory,
                StageBuffer, StageBufferOffset, StageBytes, StageSampler, StageTexture,
                StencilReference, TileDispatch, TileThreadgroupMemory, VertexBufferStride,
                VertexOffsetStride, ViewMappingRecord, ViewportRecord, VisibilityMode,
            },
        },
    },
    shader::Compiler,
    vulkan::backend::Backend,
};
use alloc::{format, string::String, vec::Vec};
use core::num::NonZeroU64;

/// `MTLRenderStageTile`, whose bindings tile dispatches read.
const TILE_STAGE: u64 = 4;

impl<B: Backend, C: Compiler> Service<B, C> {
    /// The capsule-region draw traces a boot writes: one per distinct draw
    /// that touches it, enough for the toolbar and its controls without
    /// letting a redrawn element fill the ring.
    const CAPSULE_PROBES: u32 = 96;
    /// The other storage-blending draw traces a boot writes.
    const DRAW_PROBES: u32 = 96;

    /// The fragment interface's attachment reads and storage writes of
    /// `pipeline`, as its creation note gave them: zero when unknown.
    fn pipeline_attachment_use(&self, pipeline: u64) -> (u32, u32) {
        let Some(text) = self.pipeline_descriptions.get(&pipeline) else {
            return (0, 0);
        };
        let field = |name: &str| {
            text.find(name)
                .and_then(|at| text[at + name.len()..].split(' ').next())
                .and_then(|hex| u32::from_str_radix(hex, 16).ok())
                .unwrap_or(0)
        };
        (field(" reads=0x"), field(" storage=0x"))
    }

    pub(super) fn render(
        &mut self,
        connection: NonZeroU64,
        commands: &mut CommandBuffer,
        surface_seeds: &SurfaceSeeds,
        code: RenderCode,
        payload: Payload,
    ) -> Result<(), Fault> {
        // A draw names the pass it writes and where: the patches of a pass
        // that no draw covers show which draw was expected to.
        let draws = matches!(
            code,
            RenderCode::DrawPrimitives
                | RenderCode::DrawIndexed
                | RenderCode::DrawIndirect
                | RenderCode::DrawIndexedIndirect
                | RenderCode::DrawPatches
                | RenderCode::DrawPatchesIndirect
                | RenderCode::DrawMeshThreadgroups
                | RenderCode::DrawMeshThreads
                | RenderCode::DrawMeshIndirect
        );
        match code {
            RenderCode::Begin => {
                self.xr10_pass = None;
                self.noted = None;
                let (record, data) = payload.split::<BeginRender>()?;
                let request = self.render_pass(connection, &record, data.bytes(), surface_seeds)?;
                self.note_pass_targets(&request);
                self.note_extended_pass(&request);
                if let Err(error) = self.device.begin_render(commands, &request) {
                    // A deferral is no refusal: the call is answered
                    // `Pending` and the pass begins when it runs again.
                    if error != DEFERRED {
                        self.noted = Some(self.describe_pass(&request, error));
                    }
                    return Err(error.into());
                }
            }
            RenderCode::SetPipeline => {
                let SetPipeline { pipeline } = payload.record()?;
                let pipeline = self.object::<RenderPipelineId>(connection, pipeline)?;
                let state = self.device.render_pipeline_state(pipeline)?;
                self.pass_pipeline = Some(state.id);
                // The first pipeline a two-plane extended-range pass binds
                // says which blend path its draws take, which a pass that
                // clears the backdrop shows only here. Its creation line
                // names the same id with the blend and storage state.
                let draw = self.xr10_pass.clone().map(|pass| (state.id, pass));
                commands.set_render_pipeline_state(state)?;
                if let Some((id, pass)) = draw {
                    match self.noted.as_mut() {
                        Some(noted) if noted.starts_with("PASS XR10") => {
                            if !noted.contains(" draw=") {
                                let _ =
                                    core::fmt::Write::write_fmt(noted, format_args!(" draw={id}"));
                            }
                        }
                        Some(_) => {}
                        None => self.noted = Some(format!("DRAW XR10 pipeline={id} {pass}")),
                    }
                }
            }
            RenderCode::SetBuffer => {
                let StageBuffer {
                    stage,
                    buffer,
                    offset,
                    index,
                } = payload.record()?;
                let buffer = self.optional_buffer(connection, buffer)?;
                if stage == TILE_STAGE {
                    commands.set_tile_buffer(buffer, offset, binding(index)?)?;
                } else {
                    commands.set_render_buffer(
                        render_stage(stage)?,
                        buffer,
                        offset,
                        binding(index)?,
                    )?;
                }
            }
            RenderCode::SetBufferOffset => {
                let StageBufferOffset {
                    stage,
                    offset,
                    index,
                } = payload.record()?;
                if stage == TILE_STAGE {
                    commands.set_tile_buffer_offset(offset, binding(index)?)?;
                } else {
                    commands.set_render_buffer_offset(
                        render_stage(stage)?,
                        offset,
                        binding(index)?,
                    )?;
                }
            }
            RenderCode::SetBytes => {
                let (StageBytes { stage, index }, bytes) = payload.split()?;
                let resolver = &mut self.device.resolver();
                if stage == TILE_STAGE {
                    commands.set_tile_bytes(resolver, bytes.bytes(), binding(index)?)?;
                } else {
                    commands.set_render_bytes(
                        resolver,
                        render_stage(stage)?,
                        bytes.bytes(),
                        binding(index)?,
                    )?;
                }
            }
            RenderCode::SetTexture => {
                let StageTexture {
                    stage,
                    texture,
                    index,
                } = payload.record()?;
                self.note_bound(connection, commands, texture)?;
                if texture != 0 {
                    let id = self.object::<TextureId>(connection, texture)?;
                    self.device.note_sampled(id);
                }
                let texture = self.texture_id(connection, texture)?;
                if stage == TILE_STAGE {
                    commands.set_tile_texture(texture, binding(index)?)?;
                } else {
                    commands.set_render_texture(render_stage(stage)?, texture, binding(index)?)?;
                }
            }
            RenderCode::SetSampler => {
                let request: StageSampler = payload.record()?;
                let sampler = self.sampler_id(connection, request.sampler)?;
                let clamp = boolean(request.clamped)?.then_some((request.lod_min, request.lod_max));
                let resolver = &mut self.device.resolver();
                if request.stage == TILE_STAGE {
                    commands.set_tile_sampler(resolver, sampler, clamp, binding(request.index)?)?;
                } else {
                    commands.set_render_sampler(
                        resolver,
                        render_stage(request.stage)?,
                        sampler,
                        clamp,
                        binding(request.index)?,
                    )?;
                }
            }
            RenderCode::SetVertexBufferStride => {
                let request: VertexBufferStride = payload.record()?;
                let buffer = self.buffer_ref(connection, request.buffer)?;
                commands.set_vertex_buffer_with_stride(
                    buffer,
                    request.offset,
                    request.stride,
                    binding(request.index)?,
                )?;
            }
            RenderCode::SetVertexBufferOffsetStride => {
                let request: VertexOffsetStride = payload.record()?;
                commands.set_vertex_buffer_offset_with_stride(
                    request.offset,
                    request.stride,
                    binding(request.index)?,
                )?;
            }
            RenderCode::SetViewports => {
                let viewports: Vec<Viewport> = payload
                    .list::<ViewportRecord>()?
                    .into_iter()
                    .map(|record| Viewport {
                        origin_x: record.origin_x,
                        origin_y: record.origin_y,
                        width: record.width,
                        height: record.height,
                        znear: record.znear,
                        zfar: record.zfar,
                    })
                    .collect();
                commands.set_viewports(&viewports)?;
            }
            RenderCode::SetScissorRects => {
                let rects: Vec<ScissorRect> = payload
                    .list::<ScissorRecord>()?
                    .into_iter()
                    .map(|record| ScissorRect {
                        x: record.x,
                        y: record.y,
                        width: record.width,
                        height: record.height,
                    })
                    .collect();
                self.pass_scissors = rects
                    .iter()
                    .map(|rect| {
                        [
                            u32::try_from(rect.x).unwrap_or(u32::MAX),
                            u32::try_from(rect.y).unwrap_or(u32::MAX),
                            u32::try_from(rect.width).unwrap_or(u32::MAX),
                            u32::try_from(rect.height).unwrap_or(u32::MAX),
                        ]
                    })
                    .collect();
                commands.set_scissor_rects(&rects)?;
            }
            RenderCode::SetCullMode => {
                let Mode { mode } = payload.record()?;
                commands.set_cull_mode(decode(CullMode::from_raw, mode, "cull mode")?)?;
            }
            RenderCode::SetFrontFacingWinding => {
                let Mode { mode } = payload.record()?;
                commands.set_front_facing_winding(decode(Winding::from_raw, mode, "winding")?)?;
            }
            RenderCode::SetDepthBias => {
                let DepthBias {
                    constant,
                    slope,
                    clamp,
                    reserved: _,
                } = payload.record()?;
                commands.set_depth_bias(constant, slope, clamp)?;
            }
            RenderCode::SetDepthStencilState => {
                let state = depth_stencil_state(&payload.record()?)?;
                commands.set_depth_stencil_state(Some(&state))?;
            }
            RenderCode::SetTilePipeline => {
                let SetPipeline { pipeline } = payload.record()?;
                let pipeline = self.object::<ComputePipelineId>(connection, pipeline)?;
                let (state, target) = self.device.tile_pipeline_state(pipeline)?;
                commands.set_tile_pipeline_state(state, target)?;
            }
            RenderCode::SetTileThreadgroupMemory => {
                let TileThreadgroupMemory {
                    length,
                    offset,
                    index,
                } = payload.record()?;
                commands.set_tile_threadgroup_memory(length, offset, binding(index)?)?;
            }
            RenderCode::DispatchThreadsPerTile => {
                let TileDispatch { threads } = payload.record()?;
                commands.dispatch_threads_per_tile(&mut self.device.resolver(), size(threads))?;
            }
            RenderCode::SetObjectThreadgroupMemory => {
                let SetThreadgroupMemory { length, index } = payload.record()?;
                commands.set_object_threadgroup_memory_length(length, binding(index)?)?;
            }
            RenderCode::SetStencilReference => {
                let StencilReference { front, back } = payload.record()?;
                commands.set_stencil_reference_values(front, back)?;
            }
            RenderCode::SetBlendColor => {
                let BlendColor { color } = payload.record()?;
                commands.set_blend_color(color)?;
            }
            RenderCode::SetTriangleFillMode => {
                let Mode { mode } = payload.record()?;
                let mode = decode(TriangleFillMode::from_raw, mode, "triangle fill mode")?;
                commands.set_triangle_fill_mode(mode)?;
            }
            RenderCode::SetDepthClipMode => {
                let Mode { mode } = payload.record()?;
                commands.set_depth_clip_mode(decode(
                    DepthClipMode::from_raw,
                    mode,
                    "clip mode",
                )?)?;
            }
            RenderCode::SetVertexAmplification => {
                let mappings: Vec<(u32, u32)> = payload
                    .list::<ViewMappingRecord>()?
                    .into_iter()
                    .map(|mapping| {
                        (
                            mapping.viewport_array_index_offset,
                            mapping.render_target_array_index_offset,
                        )
                    })
                    .collect();
                commands.set_vertex_amplification(&mappings)?;
            }
            RenderCode::SetVisibilityResultMode => {
                let VisibilityMode { mode, offset } = payload.record()?;
                let mode = decode(VisibilityResultMode::from_raw, mode, "visibility mode")?;
                commands.set_visibility_result_mode(mode, offset)?;
            }
            RenderCode::SetColorStoreAction => {
                let ColorStoreAction { action, index } = payload.record()?;
                let index = usize::try_from(index)
                    .map_err(|_| Fault::malformed("color index").value(index))?;
                commands.set_store_action(AttachmentSlot::Color(index), store_action(action)?)?;
            }
            RenderCode::SetDepthStoreAction => {
                let Mode { mode } = payload.record()?;
                commands.set_store_action(AttachmentSlot::Depth, store_action(mode)?)?;
            }
            RenderCode::SetStencilStoreAction => {
                let Mode { mode } = payload.record()?;
                commands.set_store_action(AttachmentSlot::Stencil, store_action(mode)?)?;
            }
            RenderCode::SetColorStoreActionOptions => {
                let ColorStoreActionOptions { options, index } = payload.record()?;
                let index = usize::try_from(index)
                    .map_err(|_| Fault::malformed("color index").value(index))?;
                commands.set_store_action_options(
                    AttachmentSlot::Color(index),
                    store_options(options)?,
                )?;
            }
            RenderCode::SetDepthStoreActionOptions => {
                let Mode { mode } = payload.record()?;
                commands.set_store_action_options(AttachmentSlot::Depth, store_options(mode)?)?;
            }
            RenderCode::SetStencilStoreActionOptions => {
                let Mode { mode } = payload.record()?;
                commands.set_store_action_options(AttachmentSlot::Stencil, store_options(mode)?)?;
            }
            RenderCode::MemoryBarrier => {
                let RenderBarrier {
                    scope,
                    after,
                    before,
                } = payload.record()?;
                let scope = decode_bits(BarrierScope::from_bits, scope, "barrier scope")?;
                let stages = |raw| decode_bits(RenderStages::from_bits, raw, "render stages");
                commands.render_memory_barrier(
                    &mut self.device.resolver(),
                    scope,
                    stages(after)?,
                    stages(before)?,
                )?;
            }
            RenderCode::DrawPrimitives => {
                let draw: DrawPrimitives = payload.record()?;
                commands.draw_primitives(
                    &mut self.device.resolver(),
                    primitive(draw.primitive)?,
                    count(draw.vertex_start)?,
                    count(draw.vertex_count)?,
                    count(draw.instance_count)?,
                    count(draw.base_instance)?,
                )?;
            }
            RenderCode::DrawIndexed => {
                let draw: DrawIndexed = payload.record()?;
                let index_buffer = self.buffer_ref(connection, draw.index_buffer)?;
                let base_vertex = i32::try_from(draw.base_vertex).map_err(|_| {
                    Fault::new(Status::Invalid, "the base vertex exceeds 32 bits")
                        .signed(draw.base_vertex)
                })?;
                commands.draw_indexed_primitives(
                    &mut self.device.resolver(),
                    primitive(draw.primitive)?,
                    count(draw.index_count)?,
                    index_type(draw.index_type)?,
                    index_buffer,
                    draw.index_buffer_offset,
                    count(draw.instance_count)?,
                    base_vertex,
                    count(draw.base_instance)?,
                )?;
            }
            RenderCode::DrawIndirect => {
                let draw: DrawIndirect = payload.record()?;
                let indirect = self.buffer_ref(connection, draw.buffer)?;
                commands.draw_primitives_indirect(
                    &mut self.device.resolver(),
                    primitive(draw.primitive)?,
                    indirect,
                    draw.offset,
                )?;
            }
            RenderCode::DrawIndexedIndirect => {
                let draw: DrawIndexedIndirect = payload.record()?;
                let index_buffer = self.buffer_ref(connection, draw.index_buffer)?;
                let indirect = self.buffer_ref(connection, draw.buffer)?;
                commands.draw_indexed_primitives_indirect(
                    &mut self.device.resolver(),
                    primitive(draw.primitive)?,
                    index_type(draw.index_type)?,
                    index_buffer,
                    draw.index_buffer_offset,
                    indirect,
                    draw.offset,
                )?;
            }
            RenderCode::SetTessellationFactorBuffer => {
                let FactorBuffer {
                    buffer,
                    offset,
                    instance_stride,
                } = payload.record()?;
                let buffer = self.optional_buffer(connection, buffer)?;
                commands.set_tessellation_factor_buffer(buffer, offset, instance_stride)?;
            }
            RenderCode::SetTessellationFactorScale => {
                let FactorScale { scale, reserved: _ } = payload.record()?;
                commands.set_tessellation_factor_scale(scale)?;
            }
            RenderCode::DrawPatches => {
                let draw: DrawPatches = payload.record()?;
                let source = self.patch_source(connection, &draw.source)?;
                commands.draw_patches(
                    &mut self.device.resolver(),
                    &source,
                    count(draw.patch_start)?,
                    count(draw.patch_count)?,
                    count(draw.instance_count)?,
                    count(draw.base_instance)?,
                )?;
            }
            RenderCode::DrawPatchesIndirect => {
                let draw: DrawPatchesIndirect = payload.record()?;
                let source = self.patch_source(connection, &draw.source)?;
                let indirect = self.buffer_ref(connection, draw.buffer)?;
                commands.draw_patches_indirect(
                    &mut self.device.resolver(),
                    &source,
                    indirect,
                    draw.offset,
                )?;
            }
            RenderCode::DrawMeshThreadgroups => {
                let draw: DrawMesh = payload.record()?;
                commands.draw_mesh_threadgroups(
                    &mut self.device.resolver(),
                    grid(draw.size)?,
                    grid(draw.object_threads)?,
                    grid(draw.mesh_threads)?,
                )?;
            }
            RenderCode::DrawMeshThreads => {
                let draw: DrawMesh = payload.record()?;
                commands.draw_mesh_threads(
                    &mut self.device.resolver(),
                    grid(draw.size)?,
                    grid(draw.object_threads)?,
                    grid(draw.mesh_threads)?,
                )?;
            }
            RenderCode::DrawMeshIndirect => {
                let draw: DrawMeshIndirect = payload.record()?;
                let indirect = self.buffer_ref(connection, draw.buffer)?;
                commands.draw_mesh_threadgroups_indirect(
                    &mut self.device.resolver(),
                    indirect,
                    draw.offset,
                    grid(draw.object_threads)?,
                    grid(draw.mesh_threads)?,
                )?;
            }
        }
        if draws {
            self.note_draw();
        }
        Ok(())
    }

    /// The `MTLRenderPassDescriptor` of `record` and its data: sample
    /// positions, then counter samples.
    fn render_pass(
        &self,
        connection: NonZeroU64,
        record: &BeginRender,
        data: &[u8],
        surface_seeds: &SurfaceSeeds,
    ) -> Result<RenderPassRequest, Fault> {
        let positions = record.sample_position_count as usize * size_of::<[f32; 2]>();
        let (positions, samples) = data.split_at_checked(positions).ok_or(Fault::MALFORMED)?;
        let samples = wire::read_array::<CounterSampleRecord>(samples)?;
        if samples.len() != record.counter_sample_count as usize {
            return Err(Fault::MALFORMED);
        }
        let mut color_attachments = [None; MAX_COLOR_ATTACHMENTS];
        for (slot, color) in color_attachments.iter_mut().zip(&record.color_attachments) {
            let mut attachment = color.attachment;
            let seed = surface_seeds
                .get(&(attachment.texture, attachment.surface))
                .copied()
                .unwrap_or(attachment.seed);
            attachment.seed = self
                .device
                .surface_seed(connection.get(), attachment.surface, seed);
            *slot = self.attachment(connection, &attachment, color.clear_color)?;
        }
        let fresh_attachment = |record: &PassAttachmentRecord| {
            let mut record = *record;
            let seed = surface_seeds
                .get(&(record.texture, record.surface))
                .copied()
                .unwrap_or(record.seed);
            record.seed = self
                .device
                .surface_seed(connection.get(), record.surface, seed);
            record
        };
        let depth_record = &record.depth_attachment;
        let stencil_record = &record.stencil_attachment;
        let depth = fresh_attachment(&depth_record.attachment);
        let stencil = fresh_attachment(&stencil_record.attachment);
        Ok(RenderPassRequest {
            color_attachments,
            depth_attachment: self.attachment(
                connection,
                &depth,
                record.depth_attachment.clear_depth,
            )?,
            depth_resolve_filter: decode(
                MultisampleDepthResolveFilter::from_raw,
                depth_record.resolve_filter,
                "depth resolve filter",
            )?,
            stencil_attachment: self.attachment(
                connection,
                &stencil,
                record.stencil_attachment.clear_stencil,
            )?,
            stencil_resolve_filter: decode(
                MultisampleStencilResolveFilter::from_raw,
                stencil_record.resolve_filter,
                "stencil resolve filter",
            )?,
            visibility_result_buffer: (record.visibility_result_buffer != 0)
                .then(|| self.object::<BufferId>(connection, record.visibility_result_buffer))
                .transpose()?,
            visibility_result_type: decode(
                VisibilityResultType::from_raw,
                record.visibility_result_type,
                "visibility result type",
            )?,
            render_target_array_length: record.render_target_array_length,
            render_target_width: record.render_target_width,
            render_target_height: record.render_target_height,
            default_raster_sample_count: record.default_raster_sample_count,
            tile_memory: TileMemory {
                width: record.tile_width,
                height: record.tile_height,
                threadgroup_memory_length: record.threadgroup_memory_length,
                imageblock_sample_length: record.imageblock_sample_length,
            },
            sample_positions: wire::read_array(positions)?,
            rasterization_rate_map: boolean(record.rasterization_rate_map)?,
            counter_samples: samples
                .iter()
                .map(|sample| self.counter_sample(connection, sample))
                .collect::<Result<_, _>>()?,
        })
    }

    /// The color attachments of `request`, named for the platform's log,
    /// and what a draw into the pass names of it: its first attachment's
    /// extent, whether any follows the guest's IOSurface, and the pipeline
    /// and scissor the draw uses.
    fn note_pass_targets(&mut self, request: &RenderPassRequest) {
        use core::fmt::Write;
        self.pass_targets = None;
        self.pass_extent = [0, 0];
        self.pass_surface = false;
        self.pass_pipeline = None;
        self.pass_scissors.clear();
        let mut text = String::new();
        let mut any = false;
        for (index, attachment) in request.color_attachments.iter().enumerate() {
            let Some(attachment) = attachment else {
                continue;
            };
            let Ok(descriptor) = self.device.texture_descriptor(attachment.texture) else {
                continue;
            };
            if !any {
                self.pass_extent = [
                    u32::try_from(descriptor.width).unwrap_or(u32::MAX),
                    u32::try_from(descriptor.height).unwrap_or(u32::MAX),
                ];
            }
            let surface = attachment.surface.is_some();
            self.pass_surface |= surface;
            let _ = write!(
                text,
                " c{index}=[{:?} {}x{} samples={} load={:?} store={:?} surface={}]",
                descriptor.pixel_format,
                descriptor.width,
                descriptor.height,
                descriptor.sample_count,
                attachment.load_action,
                attachment.store_action,
                surface as u8
            );
            any = true;
        }
        if any {
            self.pass_targets = Some(text);
        }
    }

    /// Names the draw just encoded, once for each pipeline and scissor into
    /// a pass: every draw into a followed surface, and any draw small enough
    /// to be an element of the interface, whose rounded corners no larger
    /// draw explains.
    fn note_draw(&mut self) {
        let (Some(targets), Some(pipeline)) = (self.pass_targets.clone(), self.pass_pipeline)
        else {
            return;
        };
        let [width, height] = self.pass_extent;
        let whole = [0, 0, width, height];
        let rects: Vec<[u32; 4]> = if self.pass_scissors.is_empty() {
            alloc::vec![whole]
        } else {
            self.pass_scissors.clone()
        };
        for &[x, y, width, height] in &rects {
            // A pass into a surface the guest shows is always named; an
            // offscreen one only where the draw is small or a thin strip,
            // as an interface's elements are, so a game's thousands of
            // full-screen draws do not flood the log.
            let element = (width <= 1024 && height <= 1024) || height <= 128;
            if !self.pass_surface && !element {
                continue;
            }
            let text =
                format!("DRAW pipeline={pipeline}{targets} scissor=[{x},{y} {width}x{height}]");
            if self.draws.len() < 128 && !self.draws.contains(&text) {
                self.draws.push(text);
            }
            // A probe watches the control the guest drew rounded: any draw
            // whose scissor touches the toolbar band, whatever the pass (the
            // layer may render offscreen first), and a small element draw.
            // A full-extent scissor names no region.
            let capsule = x < 1405
                && x.saturating_add(width) > 1245
                && y < 44
                && y.saturating_add(height) > 8
                && height <= 256;
            let small = width <= 320 && height <= 96;
            if capsule || small {
                // A draw whose fragment function reads or writes its
                // attachment as storage is the one whose destination alpha
                // can matter; a plain small draw costs a line each and names
                // nothing. The capsule band is always named, capped per boot.
                let (reads, stored) = self.pipeline_attachment_use(pipeline);
                let limit = if capsule {
                    Self::CAPSULE_PROBES
                } else {
                    Self::DRAW_PROBES
                };
                let named = if capsule {
                    self.capsule_probes
                } else {
                    self.draw_probes
                };
                if (capsule || reads != 0 || stored != 0) && named < limit {
                    let probe = format!(
                        "PROBE DRAW pipeline={pipeline} scissor=[{x},{y} {width}x{height}] \
                         capsule={} small={} reads=0x{reads:x} storage=0x{stored:x}",
                        capsule as u8, small as u8
                    );
                    if self.probe(probe) {
                        if capsule {
                            self.capsule_probes += 1;
                        } else {
                            self.draw_probes += 1;
                        }
                    }
                }
            }
        }
    }

    /// A pass into a two-plane extended-range color attachment, for the
    /// platform's log: its format and extent, whether it loads or clears
    /// the attachment, where it stores it and whether the guest named its
    /// IOSurface. A loading pass decodes the planes into its working image;
    /// a clear one starts from the clear value.
    fn note_extended_pass(&mut self, request: &RenderPassRequest) {
        use core::fmt::Write;
        let mut text = String::new();
        let mut any = false;
        for (index, attachment) in request.color_attachments.iter().enumerate() {
            let Some(attachment) = attachment else {
                continue;
            };
            let Ok(descriptor) = self.device.texture_descriptor(attachment.texture) else {
                continue;
            };
            if !matches!(
                descriptor.pixel_format.describe().encoding(),
                Encoding::ExtendedRange(_)
            ) {
                continue;
            }
            let _ = write!(
                text,
                " color{index}=[{:?} {}x{} samples={} load={:?} store={:?} surface={}",
                descriptor.pixel_format,
                descriptor.width,
                descriptor.height,
                descriptor.sample_count,
                attachment.load_action,
                attachment.store_action,
                attachment.surface.is_some() as u8
            );
            if attachment.load_action == LoadAction::Clear {
                let [red, green, blue, alpha] = attachment.clear;
                let _ = write!(text, " clear=[{red:.3},{green:.3},{blue:.3},{alpha:.3}]");
            }
            text.push(']');
            any = true;
        }
        if any {
            self.xr10_pass = Some(text.clone());
            if self.noted.is_none() {
                self.noted = Some(format!("PASS XR10{text}"));
            }
        }
    }

    /// A refused pass, for the platform's log: why, its color attachments
    /// (each texture and resolve texture as it was made, and the actions)
    /// and its tile memory where the pass sets any.
    fn describe_pass(&self, request: &RenderPassRequest, error: Error) -> String {
        use core::fmt::Write;
        let texture = |id: TextureId| {
            self.device.texture_descriptor(id).map_or_else(
                |_| String::from("?"),
                |d| {
                    format!(
                        "{:?} {}x{}x{} samples={} storage={:?} usage={:?}",
                        d.pixel_format,
                        d.width,
                        d.height,
                        d.depth,
                        d.sample_count,
                        d.options.storage_mode,
                        d.usage
                    )
                },
            )
        };
        let mut text = format!("PASS REFUSED ({})", Fault::from(error));
        for (index, attachment) in request.color_attachments.iter().enumerate() {
            let Some(attachment) = attachment else {
                continue;
            };
            let _ = write!(
                text,
                " color{index}=[{} load={:?} store={:?}",
                texture(attachment.texture),
                attachment.load_action,
                attachment.store_action
            );
            if let Some((resolve, ..)) = attachment.resolve {
                let _ = write!(text, " resolve={}", texture(resolve));
            }
            text.push(']');
        }
        let tile = request.tile_memory;
        if tile != TileMemory::default() {
            let _ = write!(
                text,
                " tile={}x{} threadgroup={} imageblock={}",
                tile.width,
                tile.height,
                tile.threadgroup_memory_length,
                tile.imageblock_sample_length
            );
        }
        text
    }

    /// An attachment of a pass, or none without a texture.
    fn attachment<Clear>(
        &self,
        connection: NonZeroU64,
        record: &PassAttachmentRecord,
        clear: Clear,
    ) -> Result<Option<AttachmentRequest<Clear>>, Fault> {
        if record.texture == 0 {
            return Ok(None);
        }
        let resolve = (record.resolve_texture != 0)
            .then(|| {
                Ok::<_, Fault>((
                    self.object::<TextureId>(connection, record.resolve_texture)?,
                    record.resolve_level,
                    record.resolve_slice,
                    record.resolve_depth_plane,
                ))
            })
            .transpose()?;
        Ok(Some(AttachmentRequest {
            texture: self.object::<TextureId>(connection, record.texture)?,
            level: record.level,
            slice: record.slice,
            depth_plane: record.depth_plane,
            resolve,
            load_action: decode(LoadAction::from_raw, record.load_action, "load action")?,
            store_action: store_action(record.store_action)?,
            store_action_options: store_options(record.store_action_options)?,
            clear,
            surface: (record.surface != 0).then_some((
                record.surface,
                self.device
                    .surface_seed(connection.get(), record.surface, record.seed),
            )),
        }))
    }

    fn counter_sample(
        &self,
        connection: NonZeroU64,
        record: &CounterSampleRecord,
    ) -> Result<(CounterBufferId, u32, PassBoundary), Fault> {
        let boundary = match decode(PassBoundaryCode::from_raw, record.boundary, "pass boundary")? {
            PassBoundaryCode::StartOfVertex => PassBoundary::StartOfVertex,
            PassBoundaryCode::EndOfVertex => PassBoundary::EndOfVertex,
            PassBoundaryCode::StartOfFragment => PassBoundary::StartOfFragment,
            PassBoundaryCode::EndOfFragment => PassBoundary::EndOfFragment,
        };
        let index = u32::try_from(record.index)
            .map_err(|_| Fault::malformed("sample index").value(record.index))?;
        let buffer = self.object::<CounterBufferId>(connection, record.buffer)?;
        Ok((buffer, index, boundary))
    }
}

fn store_action(raw: u64) -> Result<StoreAction, Fault> {
    decode(StoreAction::from_raw, raw, "store action")
}

fn store_options(raw: u64) -> Result<StoreActionOptions, Fault> {
    decode_bits(StoreActionOptions::from_bits, raw, "store action options")
}
