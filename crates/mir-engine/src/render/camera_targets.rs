//! Persistent bounded camera images. Each view is rendered into a separate output;
//! compositing clips to its rectangle. The other image in each pair is the previous
//! completed frame and can be sampled by viewport textures without a feedback loop.
use super::{FrameStats, RenderMode, Renderer, draw_list};
use crate::{Scene, camera::{View, MAX_SCREEN_CAMERAS}};
use uuid::Uuid;
use wgpu::*;

struct Image {
    texture: Texture,
    view: TextureView,
    nearest: BindGroup,
    linear: BindGroup,
}

impl Image {
    fn new(renderer: &Renderer) -> Self {
        let texture = renderer.device.create_texture(&TextureDescriptor {
            label: Some("MIR camera viewport image"),
            size: Extent3d {
                width: renderer.config.width,
                height: renderer.config.height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: TextureDimension::D2,
            format: renderer.config.format,
            usage: TextureUsages::RENDER_ATTACHMENT | TextureUsages::TEXTURE_BINDING
                | if cfg!(all(target_os = "macos", target_arch = "aarch64", feature = "zero-alloc")) {
                    TextureUsages::COPY_SRC | TextureUsages::COPY_DST
                } else { TextureUsages::empty() },
            view_formats: &[],
        });
        let view = texture.create_view(&TextureViewDescriptor::default());
        let group = |sampler: &Sampler| renderer.device.create_bind_group(&BindGroupDescriptor {
            label: Some("MIR sampled viewport"),
            layout: &renderer.texture_layout,
            entries: &[
                BindGroupEntry { binding: 0, resource: BindingResource::TextureView(&view) },
                BindGroupEntry { binding: 1, resource: BindingResource::Sampler(sampler) },
                BindGroupEntry { binding: 2, resource: BindingResource::TextureView(&renderer.white.parameter_view) },
                BindGroupEntry { binding: 3, resource: BindingResource::TextureView(&renderer.white.parameter_view) },
                BindGroupEntry { binding: 4, resource: BindingResource::TextureView(&renderer.white.view) },
                BindGroupEntry { binding: 5, resource: BindingResource::TextureView(&renderer.white.parameter_view) },
            ],
        });
        let nearest = group(&renderer.sampler);
        let linear = group(&renderer.transport_sampler);
        Self { texture, view, nearest, linear }
    }
}

struct Slot {
    images: [Image; 2],
    read: usize,
    camera: Option<Uuid>,
    rect: [u32; 4],
    initialized: bool,
}

#[derive(Default)]
pub(super) struct CameraTargets {
    #[cfg(all(target_os = "macos", target_arch = "aarch64", feature = "zero-alloc"))]
    pub(super) overlay: Option<super::motion::overlay::Overlay>,
    slots: Vec<Slot>,
    pipeline: Option<RenderPipeline>,
    /// Slots used by the current view list; reserved slots do not publish an asset.
    active: usize,
}

impl CameraTargets {
    pub(super) fn clear(&mut self) {
        #[cfg(all(target_os = "macos", target_arch = "aarch64", feature = "zero-alloc"))]
        { self.overlay = None; }
        self.active = 0;
        for slot in &mut self.slots {
            slot.camera = None;
            slot.initialized = false;
        }
    }

    pub(super) fn active(&self) -> bool {
        self.active != 0
    }

    fn lookup(&self, camera: Uuid) -> Option<&Slot> {
        self.slots[..self.active].iter()
            .find(|slot| slot.camera == Some(camera) && slot.initialized)
    }

    pub(super) fn binding(&self, camera: Uuid, smooth: bool) -> Option<&BindGroup> {
        let slot = self.lookup(camera)?;
        let image = &slot.images[slot.read];
        Some(if smooth { &image.linear } else { &image.nearest })
    }
}

impl Renderer {
    /// A resize invalidates the previous frame's images, but the next draw
    /// still has the same bounded number of viewport slots.
    pub(super) fn resize_camera_targets(&mut self) {
        self.camera_targets.clear();
        for index in 0..self.camera_targets.slots.len() {
            self.camera_targets.slots[index].images = [Image::new(self), Image::new(self)];
        }
    }

    /// Allocated backing pixels of the bounded double-buffered camera outputs.
    /// Zero when no camera output resources have been prepared.
    pub fn camera_output_pixels(&self) -> u64 {
        self.camera_targets.slots.len() as u64 * 2 * u64::from(self.config.width) * u64::from(self.config.height)
    }

    pub(super) fn ensure_camera_targets(&mut self, count: usize) -> Result<(), String> {
        if count > MAX_SCREEN_CAMERAS {
            return Err("Too many camera output targets".into());
        }
        if count == 0 { return Ok(()); }
        if self.camera_targets.pipeline.is_none() {
            self.camera_targets.pipeline = Some(self.compile_camera_composition(super::FULLSCREEN_SHADER));
        }
        if self.camera_targets.slots.capacity() < count {
            self.camera_targets.slots.reserve_exact(MAX_SCREEN_CAMERAS - self.camera_targets.slots.len());
        }
        while self.camera_targets.slots.len() < count {
            let images = [Image::new(self), Image::new(self)];
            self.camera_targets.slots.push(Slot {
                images, read: 0, camera: None, rect: [0; 4], initialized: false,
            });
        }
        Ok(())
    }

    pub(super) fn compile_camera_composition(&self, fullscreen: &str) -> RenderPipeline {
        let shader = self.device.create_shader_module(ShaderModuleDescriptor {
            label: Some("MIR camera composition"),
            source: ShaderSource::Wgsl(format!(
                "{fullscreen}\n@fragment fn copy_pixel(input: Vertex) -> @location(0) vec4<f32> {{\n    return textureLoad(source, vec2<i32>(input.pos.xy), 0);\n}}"
            ).into()),
        });
        let layout = self.device.create_pipeline_layout(&PipelineLayoutDescriptor {
            label: Some("MIR camera composition"),
            bind_group_layouts: &[&self.texture_layout],
            push_constant_ranges: &[],
        });
        self.device.create_render_pipeline(&RenderPipelineDescriptor {
            label: Some("MIR camera composition"),
            layout: Some(&layout),
            vertex: VertexState {
                module: &shader, entry_point: Some("vs"),
                buffers: &[], compilation_options: Default::default(),
            },
            primitive: Default::default(),
            depth_stencil: None,
            multisample: Default::default(),
            fragment: Some(FragmentState {
                module: &shader, entry_point: Some("copy_pixel"),
                targets: &[Some(self.config.format.into())],
                compilation_options: Default::default(),
            }),
            multiview: None,
            cache: None,
        })
    }

    #[cfg(all(feature = "shader-hot-reload", not(target_arch = "wasm32")))]
    pub(super) fn replace_composition_pipeline(&mut self, pipeline: RenderPipeline) {
        self.camera_targets.pipeline = Some(pipeline);
    }

    // These methods publish the previous complete viewport image, independent of
    // the camera currently recording its write target.
    pub(super) fn viewport_texture_info(&self, id: Uuid) -> Option<draw_list::TextureInfo> {
        let slot = self.camera_targets.lookup(id)?;
        let [_, _, width, height] = slot.rect;
        (width > 0 && height > 0).then_some(draw_list::TextureInfo { size: [width, height], placed: None })
    }

    pub(super) fn viewport_uv(&self, id: Uuid) -> Option<[f32; 4]> {
        let slot = self.camera_targets.lookup(id)?;
        let [x, y, width, height] = slot.rect;
        let w = self.config.width as f32;
        let h = self.config.height as f32;
        Some([x as f32 / w, y as f32 / h, (x + width) as f32 / w, (y + height) as f32 / h])
    }


    fn initialize_camera_slots(&mut self, views: &[Option<View>; MAX_SCREEN_CAMERAS], count: usize) {
        let mut clear = None;
        #[cfg(all(feature = "render-profiling", not(target_arch = "wasm32")))]
        let mut pass_batch = None;
        for (index, view) in views[..count].iter().flatten().enumerate() {
            // Keep the previous image with the logical camera across changes of draw order.
            if let Some(prior) = self.camera_targets.slots[index..].iter()
                .position(|slot| slot.camera == view.camera_id && slot.initialized)
            {
                self.camera_targets.slots.swap(index, index + prior);
            }
            let rect = view.frame_2d(self.config.width, self.config.height).rect;
            let slot = &mut self.camera_targets.slots[index];
            if !slot.initialized || slot.camera != view.camera_id || slot.rect != rect {
                slot.camera = view.camera_id;
                slot.rect = rect;
                slot.initialized = true;
                // First sample or a resized/moved viewport has no previous image.
                let encoder = clear.get_or_insert_with(|| {
                    #[cfg(all(feature = "render-profiling", not(target_arch = "wasm32")))]
                    {
                        pass_batch = self.profiler.as_mut()
                            .and_then(|profiler| profiler.begin(self.presented_frames + 1, None));
                    }
                    self.device.create_command_encoder(
                        &CommandEncoderDescriptor { label: Some("MIR initialize camera images") }
                    )
                });
                let pass = encoder.begin_render_pass(&RenderPassDescriptor {
                    label: Some("MIR clear new viewport"),
                    color_attachments: &[Some(RenderPassColorAttachment {
                        view: &slot.images[slot.read].view,
                        resolve_target: None,
                        ops: Operations { load: LoadOp::Clear(Color::BLACK), store: StoreOp::Store },
                    })],
                    depth_stencil_attachment: None,
                    timestamp_writes: pass_timestamps!(pass_batch.as_ref(), "MIR clear new viewport", None),
                    occlusion_query_set: None,
                });
                drop(pass);
            }
        }
        for slot in &mut self.camera_targets.slots[count..] {
            slot.camera = None;
            slot.initialized = false;
        }
        self.camera_targets.active = count;
        if let Some(encoder) = clear {
            #[cfg(all(feature = "render-profiling", not(target_arch = "wasm32")))]
            let mut encoder = encoder;
            #[cfg(all(feature = "render-profiling", not(target_arch = "wasm32")))]
            if let Some(batch) = &pass_batch {
                batch.resolve_inline(&mut encoder);
            }
            self.submit_frame(encoder);
            #[cfg(all(feature = "render-profiling", not(target_arch = "wasm32")))]
            if let Some(batch) = pass_batch {
                self.profiler.as_mut().unwrap().submitted(batch, &self.queue);
            }
        }
    }

    #[cfg(all(target_os = "macos", target_arch = "aarch64", feature = "zero-alloc"))]
    pub(super) fn prepare_overlay(&mut self, scene: &Scene, view: &View) -> Result<(),String> {
        if self.camera_targets.active == 2 {
            let slots = &self.camera_targets.slots;
            let a = &slots[0];
            let b = &slots[1];
            self.camera_targets.overlay = super::motion::overlay::Overlay::prepare(self, scene, view,
                &a.images[a.read].texture, &b.images[b.read].texture, &b.images[1-b.read].texture)?;
        }
        Ok(())
    }

    pub(super) fn render_composite(
        &mut self,
        scene: &Scene,
        primary: &View,
        selected: Option<Uuid>,
        mode: RenderMode<'_>,
    ) -> Result<(), super::FrameError> {
        #[cfg(all(target_os = "macos", target_arch = "aarch64", feature = "zero-alloc"))]
        if self.camera_targets.overlay.is_some() {
            if matches!(mode, RenderMode::Game { .. }) && selected.is_none() && self.surface.is_none()
                && self.capture_path.is_none() && self.frame_image.is_none() && !self.is_device_lost()
                && matches!(self.timing_mode, super::TimingMode::Disabled)
                && self.bundle_compilation == super::draw_bundle::Compilation::Resident
                && let Some(cache) = &mut self.camera_targets.overlay
                && let Some((stats, output)) = cache.draw(scene, primary, &self.queue, &self.textures)
            {
                self.frame_stats = stats;
                self.caption_output = Some(output);
                self.presented_frames = self.presented_frames.saturating_add(1);
                self.moving_frames = self.moving_frames.saturating_add(1);
                return Ok(());
            }
            // A changed view or a missed particle can change capture history.
            if let Some(cache) = self.camera_targets.overlay.take()
                && let Some(slot) = self.camera_targets.slots.first()
            {
                cache.publish(&self.queue, &slot.images[slot.read].texture);
            }
            self.caption_output = None;
        }
        let mut views: [Option<View>; MAX_SCREEN_CAMERAS] = std::array::from_fn(|_| None);
        let mut first = primary.clone();
        first.overlays.fill(None);
        views[0] = Some(first);
        let mut count = 1;
        for overlay in primary.overlays.iter().flatten() {
            views[count] = Some(overlay.view());
            count += 1;
        }
        self.ensure_camera_targets(count)?;
        self.initialize_camera_slots(&views, count);

        let Some(frame) = (match &self.surface {
            Some(surface) => self.acquire(surface)?.map(Some),
            None => Some(None),
        }) else { return Ok(()); };
        self.surface_image_valid = false;
        self.presented_solid_frame = None;

        let plan = self.graph_cache.composition(super::graph::CompositionKey {
            views: count as u8,
            copy_to_output: self.frame_image.is_some(),
        })?;
        #[cfg(all(feature = "render-profiling", not(target_arch = "wasm32")))]
        let mut diagnostics = self.diagnostic_frame.as_ref()
            .map(|_| super::profiling::RenderView::plan(&plan, None, true));
        let mut steps = plan.steps.iter();
        let mut stats = FrameStats::default();
        for step in steps.by_ref() {
            let index = match step.kind {
                super::graph::PassKind::View(index) => usize::from(index),
                super::graph::PassKind::Compose => break,
                _ => unreachable!("camera composition requires views before composition"),
            };
            let view = views[index].as_ref().unwrap();
            let slot = &self.camera_targets.slots[index];
            let image = &slot.images[1 - slot.read];
            let texture = image.texture.clone();
            let target = image.view.clone();
            let submode = match mode {
                RenderMode::Game { quad_slot, .. } => RenderMode::Game { quad_slot, retain_matching_pixels: false },
                RenderMode::Editor { hidden } => RenderMode::Editor { hidden },
            };
            self.render_single(scene, view, selected, submode, Some((&texture, &target)))?;
            stats.world_draws = stats.world_draws.saturating_add(self.frame_stats.world_draws);
            stats.reflection_draws = stats.reflection_draws.saturating_add(self.frame_stats.reflection_draws);
            stats.hud_draws = stats.hud_draws.saturating_add(self.frame_stats.hud_draws);
            stats.quads = stats.quads.saturating_add(self.frame_stats.quads);
            stats.world_texture_bindings = stats.world_texture_bindings.saturating_add(self.frame_stats.world_texture_bindings);
            stats.bindless_draws = stats.bindless_draws.saturating_add(self.frame_stats.bindless_draws);
        }
        let surface_view = frame.as_ref().filter(|_| self.frame_image.is_none()).map(|frame| {
            #[cfg(feature = "zero-alloc")]
            if cfg!(target_os = "macos") && self.adapter_backend == Backend::Metal {
                return frame.color_attachment();
            }
            self.surface_texture_view(frame)
        });
        let output = frame.as_ref().map(|frame| &frame.texture)
            .or(self.offscreen.as_ref()).ok_or("No camera composition target")?;
        let target = self.frame_image.as_ref().map(|image| &image.view)
            .or(surface_view.as_ref()).or(self.offscreen_view.as_ref())
            .ok_or("No camera composition view")?;
        #[cfg(all(feature = "render-profiling", not(target_arch = "wasm32")))]
        let encode = profile_region!(self, "MIR encode camera composition");
        #[cfg(all(feature = "render-profiling", not(target_arch = "wasm32")))]
        let mut pass_batch = self.profiler.as_mut()
            .and_then(|profiler| profiler.begin(self.presented_frames + 1, None));
        #[cfg(all(feature = "render-profiling", not(target_arch = "wasm32")))]
        if let Some(batch) = &mut pass_batch && let Some(frame) = &self.diagnostic_frame {
            batch.view = Some(frame.views.len());
            batch.step.set(Some(count));
        }
        let mut encoder = self.frame_encoder("MIR camera composition");
        #[cfg(all(feature = "render-profiling", not(target_arch = "wasm32")))]
        let compose_start = diagnostics.as_ref().map(|_| std::time::Instant::now());
        {
            let clear = Color {
                r: if scene.monochrome_materials { 0.032 } else { 0.026 },
                g: 0.032,
                b: if scene.monochrome_materials { 0.032 } else { 0.045 },
                a: 1.,
            };
            let mut pass = encoder.begin_render_pass(&RenderPassDescriptor {
                label: Some("MIR camera composition"),
                color_attachments: &[Some(RenderPassColorAttachment {
                    view: target, resolve_target: None,
                    ops: Operations { load: LoadOp::Clear(clear), store: StoreOp::Store },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: pass_timestamps!(pass_batch.as_ref(), "MIR camera composition", None),
                occlusion_query_set: None,
            });
            pass.set_pipeline(self.camera_targets.pipeline.as_ref().unwrap());
            for (index, view) in views[..count].iter().flatten().enumerate() {
                let [x, y, w, h] = view.frame_2d(self.config.width, self.config.height).clip;
                if w == 0 || h == 0 { continue; }
                let slot = &self.camera_targets.slots[index];
                pass.set_scissor_rect(x, y, w, h);
                pass.set_bind_group(0, &slot.images[1 - slot.read].nearest, &[]);
                pass.draw(0..3, 0..1);
            }
        }
        #[cfg(all(feature = "render-profiling", not(target_arch = "wasm32")))]
        if let Some(start) = compose_start {
            diagnostics.as_mut().unwrap().passes[count].cpu_ms = Some(start.elapsed().as_secs_f64() * 1000.);
        }
        if let Some(step) = steps.next() {
            debug_assert_eq!(step.kind, super::graph::PassKind::PresentCopy);
            #[cfg(all(feature = "render-profiling", not(target_arch = "wasm32")))]
            let copy_start = diagnostics.as_ref().map(|_| std::time::Instant::now());
            self.frame_image.as_ref().unwrap().copy_to(&mut encoder, output);
            #[cfg(all(feature = "render-profiling", not(target_arch = "wasm32")))]
            if let Some(start) = copy_start {
                diagnostics.as_mut().unwrap().passes[count + 1].cpu_ms = Some(start.elapsed().as_secs_f64() * 1000.);
            }
        }
        #[cfg(all(feature = "render-profiling", not(target_arch = "wasm32")))]
        if let Some(mut view) = diagnostics {
            view.gpu_pending = pass_batch.as_ref().is_some_and(|batch| batch.readback_bytes() != 0);
            self.diagnostic_frame.as_mut().unwrap().views.push(view);
        }
        #[cfg(all(feature = "render-profiling", not(target_arch = "wasm32")))]
        if let Some(batch) = &pass_batch {
            batch.resolve_inline(&mut encoder);
        }
        #[cfg(all(feature = "render-profiling", not(target_arch = "wasm32")))]
        finish_region!(self, encode, encode);
        #[cfg(all(feature = "render-profiling", not(target_arch = "wasm32")))]
        let submit = profile_region!(self, "MIR submit camera composition");
        let submission = self.submit_frame(encoder);
        #[cfg(all(feature = "render-profiling", not(target_arch = "wasm32")))]
        {
            finish_region!(self, submit, submit);
            if let Some(batch) = pass_batch {
                self.profiler.as_mut().unwrap().submitted(batch, &self.queue);
            }
        }
        if let Some(path) = self.capture_path.take() {
            self.save_png(output, &path)?;
        }
        self.finish_frame(frame, submission)?;
        for slot in &mut self.camera_targets.slots[..count] {
            slot.read = 1 - slot.read;
        }
        self.frame_stats = stats;
        Ok(())
    }
}
