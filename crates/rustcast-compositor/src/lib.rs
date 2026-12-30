//! Dedicated `wgpu` WGSL GPU dual-canvas scene compositor for VantaCast.
//! Uploads each capture/overlay texture to VRAM ONCE and composites independently onto:
//! - Landscape 16:9 canvas (Twitch / YouTube / Kick)
//! - Vertical 9:16 canvas (TikTok Live)
//!
//! Supports aspect-preserving Cover/Contain framing, GPU crop, zoom, pan, rounded corners, and alpha blending.

pub mod readback;

pub use readback::{CanvasReadback, Nv12CanvasReadback, aligned_bytes_per_row, strip_row_padding};

use bytemuck::{Pod, Zeroable};
use rustcast_core::{CanvasTarget, Layer, LayerKind, Scene};
use std::collections::HashMap;
use std::path::Path;
use thiserror::Error;

const SHADER_SRC: &str = include_str!("compositor.wgsl");

#[derive(Debug, Error)]
pub enum CompositorError {
    #[error("failed to load image overlay '{path}': {reason}")]
    ImageLoad { path: String, reason: String },
}

fn target_slot_index(target: CanvasTarget) -> usize {
    match target {
        CanvasTarget::Landscape => 0,
        CanvasTarget::Vertical => 1,
    }
}

/// GPU uniform matching `LayerUniform` in `compositor.wgsl` (80 bytes, 16-byte aligned).
#[repr(C)]
#[derive(Debug, Clone, Copy, Pod, Zeroable)]
pub struct LayerUniform {
    pub rect: [f32; 4],
    pub uv_rect: [f32; 4],
    pub uv_clip: [f32; 4],
    pub color: [f32; 4],
    pub params: [f32; 4],
}

impl LayerUniform {
    pub fn from_layer(
        layer: &Layer,
        target: CanvasTarget,
        canvas_size: [u32; 2],
        tex_size: Option<[u32; 2]>,
    ) -> Self {
        let t = layer.transform_for(target);
        let cw = (canvas_size[0].max(1) as f32) * t.width.max(0.001);
        let ch = (canvas_size[1].max(1) as f32) * t.height.max(0.001);
        let aspect = (cw / ch).max(0.01);

        let (color, use_tex) = match &layer.kind {
            LayerKind::SolidColor { rgba } => (*rgba, 0.0),
            LayerKind::DisplayCapture { .. }
            | LayerKind::WindowCapture { .. }
            | LayerKind::ImageOverlay { .. }
            | LayerKind::TextOverlay { .. }
            | LayerKind::WebOverlay { .. } => {
                if tex_size.is_some() {
                    ([1.0, 1.0, 1.0, 1.0], 1.0)
                } else {
                    // Subtle obsidian placeholder card before first frame arrives
                    ([0.07, 0.09, 0.13, 0.72], 0.0)
                }
            }
        };

        let (uv_rect, uv_clip) = if let Some(ts) = tex_size {
            t.compute_uv_rect(ts, [cw, ch])
        } else {
            ([0.0, 0.0, 1.0, 1.0], [0.0, 0.0, 1.0, 1.0])
        };

        Self {
            rect: [t.x, t.y, t.width, t.height],
            uv_rect,
            uv_clip,
            color,
            params: [use_tex, t.corner_radius, aspect, t.opacity],
        }
    }
}

struct LayerGpuSlot {
    texture: wgpu::Texture,
    size: [u32; 2],
    // Separate uniform + bind group per canvas target (Landscape=0, Vertical=1)
    // so both canvases can composite in a single GPU submission without races.
    uniform_bufs: [wgpu::Buffer; 2],
    bind_groups: [wgpu::BindGroup; 2],
}

struct SolidGpuSlot {
    uniform_bufs: [wgpu::Buffer; 2],
    bind_groups: [wgpu::BindGroup; 2],
}

struct CanvasSurface {
    texture: wgpu::Texture,
    view: wgpu::TextureView,
    size: [u32; 2],
}

/// Pure GPU multi-layer dual-canvas scene compositor targeting independent offscreen
/// `Rgba8Unorm` textures for Landscape (16:9) and Vertical (9:16) output.
pub struct GpuCompositor {
    pipeline: wgpu::RenderPipeline,
    bind_group_layout: wgpu::BindGroupLayout,
    sampler: wgpu::Sampler,
    fallback_view: wgpu::TextureView,
    surfaces: [CanvasSurface; 2],
    layer_slots: HashMap<u64, LayerGpuSlot>,
    solid_slots: HashMap<u64, SolidGpuSlot>,
    /// Reusable per-canvas draw lists so `render_canvases`/`encode_canvases` do 0 heap allocations/frame!
    draw_orders: [Vec<(u64, bool)>; 2],
}

impl GpuCompositor {
    pub fn new(device: &wgpu::Device, queue: &wgpu::Queue, landscape_size: [u32; 2]) -> Self {
        Self::new_dual(device, queue, landscape_size, [1080, 1920])
    }

    pub fn new_dual(
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        landscape_size: [u32; 2],
        vertical_size: [u32; 2],
    ) -> Self {
        let l_size = [landscape_size[0].max(16), landscape_size[1].max(16)];
        let v_size = [vertical_size[0].max(16), vertical_size[1].max(16)];

        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("rustcast_compositor_wgsl"),
            source: wgpu::ShaderSource::Wgsl(SHADER_SRC.into()),
        });

        let bind_group_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("rustcast_compositor_bgl"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 2,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
            ],
        });

        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("rustcast_compositor_pl"),
            bind_group_layouts: &[Some(&bind_group_layout)],
            immediate_size: 0,
        });

        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("rustcast_compositor_pipeline"),
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs_main"),
                buffers: &[],
                compilation_options: Default::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs_main"),
                targets: &[Some(wgpu::ColorTargetState {
                    format: wgpu::TextureFormat::Rgba8Unorm,
                    blend: Some(wgpu::BlendState::ALPHA_BLENDING),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
                compilation_options: Default::default(),
            }),
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            multiview_mask: None,
            cache: None,
        });

        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("rustcast_compositor_sampler"),
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            mipmap_filter: wgpu::MipmapFilterMode::Nearest,
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            ..Default::default()
        });

        // 1x1 white fallback texture for solid-color layers
        let fallback_tex = create_rgba_texture(device, "rustcast_fallback_1x1", [1, 1], false);
        queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &fallback_tex,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            &[255u8, 255, 255, 255],
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(4),
                rows_per_image: Some(1),
            },
            wgpu::Extent3d {
                width: 1,
                height: 1,
                depth_or_array_layers: 1,
            },
        );
        let fallback_view = fallback_tex.create_view(&wgpu::TextureViewDescriptor::default());

        let l_tex = create_rgba_texture(device, "rustcast_canvas_landscape", l_size, true);
        let l_view = l_tex.create_view(&wgpu::TextureViewDescriptor::default());
        let v_tex = create_rgba_texture(device, "rustcast_canvas_vertical", v_size, true);
        let v_view = v_tex.create_view(&wgpu::TextureViewDescriptor::default());

        Self {
            pipeline,
            bind_group_layout,
            sampler,
            fallback_view,
            surfaces: [
                CanvasSurface {
                    texture: l_tex,
                    view: l_view,
                    size: l_size,
                },
                CanvasSurface {
                    texture: v_tex,
                    view: v_view,
                    size: v_size,
                },
            ],
            layer_slots: HashMap::new(),
            solid_slots: HashMap::new(),
            draw_orders: [Vec::with_capacity(16), Vec::with_capacity(16)],
        }
    }

    pub fn canvas_size_for(&self, target: CanvasTarget) -> [u32; 2] {
        self.surfaces[target_slot_index(target)].size
    }

    pub fn output_view_for(&self, target: CanvasTarget) -> &wgpu::TextureView {
        &self.surfaces[target_slot_index(target)].view
    }

    pub fn output_texture_for(&self, target: CanvasTarget) -> &wgpu::Texture {
        &self.surfaces[target_slot_index(target)].texture
    }

    /// Resizes a specific offscreen canvas (`Landscape` or `Vertical`). Returns true if reallocated.
    pub fn resize_canvas_for(
        &mut self,
        device: &wgpu::Device,
        target: CanvasTarget,
        new_size: [u32; 2],
    ) -> bool {
        let idx = target_slot_index(target);
        let clamped = [new_size[0].max(16), new_size[1].max(16)];
        if clamped == self.surfaces[idx].size {
            return false;
        }
        let label = match target {
            CanvasTarget::Landscape => "rustcast_canvas_landscape",
            CanvasTarget::Vertical => "rustcast_canvas_vertical",
        };
        let texture = create_rgba_texture(device, label, clamped, true);
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        self.surfaces[idx] = CanvasSurface {
            texture,
            view,
            size: clamped,
        };
        true
    }

    /// Uploads raw RGBA8 pixels for a specific layer directly to its shared GPU texture (once for both canvases!).
    pub fn upload_layer_rgba(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        layer_id: u64,
        width: u32,
        height: u32,
        rgba: &[u8],
    ) {
        if width == 0 || height == 0 || rgba.len() != (width as usize) * (height as usize) * 4 {
            return;
        }

        let needs_alloc = self
            .layer_slots
            .get(&layer_id)
            .map(|s| s.size != [width, height])
            .unwrap_or(true);

        if needs_alloc {
            let texture = create_rgba_texture(device, "rustcast_layer_tex", [width, height], false);
            let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
            let ub0 = create_uniform_buffer(device);
            let ub1 = create_uniform_buffer(device);
            let bg0 = create_bind_group(device, &self.bind_group_layout, &ub0, &view, &self.sampler);
            let bg1 = create_bind_group(device, &self.bind_group_layout, &ub1, &view, &self.sampler);
            self.layer_slots.insert(
                layer_id,
                LayerGpuSlot {
                    texture,
                    size: [width, height],
                    uniform_bufs: [ub0, ub1],
                    bind_groups: [bg0, bg1],
                },
            );
        }

        if let Some(slot) = self.layer_slots.get(&layer_id) {
            queue.write_texture(
                wgpu::TexelCopyTextureInfo {
                    texture: &slot.texture,
                    mip_level: 0,
                    origin: wgpu::Origin3d::ZERO,
                    aspect: wgpu::TextureAspect::All,
                },
                rgba,
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(width * 4),
                    rows_per_image: Some(height),
                },
                wgpu::Extent3d {
                    width,
                    height,
                    depth_or_array_layers: 1,
                },
            );
        }
    }

    /// Decodes a PNG/JPEG/WebP overlay image from disk and uploads it to the layer's GPU texture.
    pub fn load_image_layer(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        layer_id: u64,
        path: &Path,
    ) -> Result<[u32; 2], CompositorError> {
        let (w, h, _) = self.load_image_layer_rgba(device, queue, layer_id, path)?;
        Ok([w, h])
    }

    /// Decodes a PNG/JPEG/WebP overlay image from disk, uploads it to the wgpu compositor,
    /// and returns `(width, height, rgba_bytes)` so GPU-Direct VPE encoders can cache it in VRAM.
    pub fn load_image_layer_rgba(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        layer_id: u64,
        path: &Path,
    ) -> Result<(u32, u32, Vec<u8>), CompositorError> {
        let img = image::open(path).map_err(|e| CompositorError::ImageLoad {
            path: path.display().to_string(),
            reason: e.to_string(),
        })?;
        let rgba = img.to_rgba8();
        let (w, h) = rgba.dimensions();
        let raw = rgba.into_raw();
        self.upload_layer_rgba(device, queue, layer_id, w, h, &raw);
        Ok((w, h, raw))
    }

    pub fn remove_layer_texture(&mut self, layer_id: u64) {
        self.layer_slots.remove(&layer_id);
        self.solid_slots.remove(&layer_id);
    }

    /// Composites `scene` onto the selected canvas targets (`render_landscape`, `render_vertical`)
    /// into the caller's `CommandEncoder` (allowing GPU NV12 compute + readback to share ONE submission!).
    pub fn encode_canvases(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        encoder: &mut wgpu::CommandEncoder,
        scene: &Scene,
        render_landscape: bool,
        render_vertical: bool,
    ) {
        if !render_landscape && !render_vertical {
            return;
        }

        let targets: [Option<CanvasTarget>; 2] = [
            render_landscape.then_some(CanvasTarget::Landscape),
            render_vertical.then_some(CanvasTarget::Vertical),
        ];

        for target in targets.into_iter().flatten() {
            let slot_idx = target_slot_index(target);
            let canvas_size = self.surfaces[slot_idx].size;
            let draw_order = &mut self.draw_orders[slot_idx];
            draw_order.clear();

            for layer in &scene.layers {
                let t = layer.transform_for(target);
                if !layer.visible_for(target) || t.opacity <= 0.001 {
                    continue;
                }
                let tex_size = self.layer_slots.get(&layer.id).map(|s| s.size);
                let uniform = LayerUniform::from_layer(layer, target, canvas_size, tex_size);
                let bytes = bytemuck::bytes_of(&uniform);

                if tex_size.is_some() {
                    if let Some(slot) = self.layer_slots.get(&layer.id) {
                        queue.write_buffer(&slot.uniform_bufs[slot_idx], 0, bytes);
                        draw_order.push((layer.id, true));
                    }
                } else {
                    let entry = self.solid_slots.entry(layer.id).or_insert_with(|| {
                        let ub0 = create_uniform_buffer(device);
                        let ub1 = create_uniform_buffer(device);
                        let bg0 = create_bind_group(
                            device,
                            &self.bind_group_layout,
                            &ub0,
                            &self.fallback_view,
                            &self.sampler,
                        );
                        let bg1 = create_bind_group(
                            device,
                            &self.bind_group_layout,
                            &ub1,
                            &self.fallback_view,
                            &self.sampler,
                        );
                        SolidGpuSlot {
                            uniform_bufs: [ub0, ub1],
                            bind_groups: [bg0, bg1],
                        }
                    });
                    queue.write_buffer(&entry.uniform_bufs[slot_idx], 0, bytes);
                    draw_order.push((layer.id, false));
                }
            }
        }

        for target in targets.into_iter().flatten() {
            let slot_idx = target_slot_index(target);
            let draw_order = &self.draw_orders[slot_idx];
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("rustcast_compositor_pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &self.surfaces[slot_idx].view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color {
                            r: 0.004,
                            g: 0.004,
                            b: 0.004,
                            a: 1.0,
                        }),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });

            pass.set_pipeline(&self.pipeline);
            for &(layer_id, is_textured) in draw_order {
                let bg = if is_textured {
                    self.layer_slots
                        .get(&layer_id)
                        .map(|s| &s.bind_groups[slot_idx])
                } else {
                    self.solid_slots
                        .get(&layer_id)
                        .map(|s| &s.bind_groups[slot_idx])
                };
                if let Some(bind_group) = bg {
                    pass.set_bind_group(0, bind_group, &[]);
                    pass.draw(0..6, 0..1);
                }
            }
        }
    }

    /// Composites `scene` onto the selected canvas targets in a standalone GPU submission.
    pub fn render_canvases(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        scene: &Scene,
        render_landscape: bool,
        render_vertical: bool,
    ) {
        if !render_landscape && !render_vertical {
            return;
        }
        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("rustcast_dual_compositor_encoder"),
        });
        self.encode_canvases(
            device,
            queue,
            &mut encoder,
            scene,
            render_landscape,
            render_vertical,
        );
        queue.submit(std::iter::once(encoder.finish()));
    }
}

fn create_rgba_texture(
    device: &wgpu::Device,
    label: &str,
    size: [u32; 2],
    render_attachment: bool,
) -> wgpu::Texture {
    let mut usage = wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST;
    if render_attachment {
        usage |= wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC;
    }
    device.create_texture(&wgpu::TextureDescriptor {
        label: Some(label),
        size: wgpu::Extent3d {
            width: size[0],
            height: size[1],
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba8Unorm,
        usage,
        view_formats: &[],
    })
}

fn create_uniform_buffer(device: &wgpu::Device) -> wgpu::Buffer {
    device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("rustcast_layer_uniform"),
        size: std::mem::size_of::<LayerUniform>() as u64,
        usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    })
}

fn create_bind_group(
    device: &wgpu::Device,
    layout: &wgpu::BindGroupLayout,
    uniform_buf: &wgpu::Buffer,
    view: &wgpu::TextureView,
    sampler: &wgpu::Sampler,
) -> wgpu::BindGroup {
    device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("rustcast_layer_bg"),
        layout,
        entries: &[
            wgpu::BindGroupEntry {
                binding: 0,
                resource: uniform_buf.as_entire_binding(),
            },
            wgpu::BindGroupEntry {
                binding: 1,
                resource: wgpu::BindingResource::TextureView(view),
            },
            wgpu::BindGroupEntry {
                binding: 2,
                resource: wgpu::BindingResource::Sampler(sampler),
            },
        ],
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustcast_core::LayerTransform;

    #[test]
    fn layer_uniform_matches_wgsl_80_byte_alignment() {
        assert_eq!(std::mem::size_of::<LayerUniform>(), 80);
    }

    #[test]
    fn layer_uniform_computes_aspect_safe_uvs_for_16_by_9_on_9_by_16_vertical() {
        let display = Layer {
            id: 2,
            name: "Monitor".to_owned(),
            kind: LayerKind::DisplayCapture { monitor_index: 0 },
            transform: LayerTransform::fullscreen(),
            vertical_transform: None,
            visible: true,
            visible_vertical: true,
            locked: false,
        };
        let u_land = LayerUniform::from_layer(
            &display,
            CanvasTarget::Landscape,
            [1920, 1080],
            Some([1920, 1080]),
        );
        assert_eq!(u_land.params[0], 1.0);
        assert!((u_land.uv_rect[2] - 1.0).abs() < 0.001);
        assert!((u_land.uv_rect[3] - 1.0).abs() < 0.001);

        // On 9:16 vertical, 1920x1080 source uses centered ~0.3164 horizontal UV span (zero squishing!)
        let u_vert = LayerUniform::from_layer(
            &display,
            CanvasTarget::Vertical,
            [1080, 1920],
            Some([1920, 1080]),
        );
        assert_eq!(u_vert.params[0], 1.0);
        let expected_u_span = (1080.0 / 1920.0) / (1920.0 / 1080.0);
        assert!((u_vert.uv_rect[2] - expected_u_span).abs() < 0.002);
        assert!((u_vert.uv_rect[3] - 1.0).abs() < 0.001);
    }
}
