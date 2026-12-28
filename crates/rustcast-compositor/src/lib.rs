//! Dedicated `wgpu` WGSL GPU scene compositor for RustCast.
//! Composites multiple display/window capture layers, image overlays, and solid backdrops
//! directly on the GPU in a single render pass with rounded corners and alpha blending.

pub mod readback;

pub use readback::{CanvasReadback, aligned_bytes_per_row, strip_row_padding};

use bytemuck::{Pod, Zeroable};
use rustcast_core::{Layer, LayerKind, Scene};
use std::collections::HashMap;
use std::path::Path;
use thiserror::Error;

const SHADER_SRC: &str = include_str!("compositor.wgsl");

#[derive(Debug, Error)]
pub enum CompositorError {
    #[error("failed to load image overlay '{path}': {reason}")]
    ImageLoad { path: String, reason: String },
}

/// GPU uniform matching `LayerUniform` in `compositor.wgsl` (48 bytes, 16-byte aligned).
#[repr(C)]
#[derive(Debug, Clone, Copy, Pod, Zeroable)]
pub struct LayerUniform {
    pub rect: [f32; 4],
    pub color: [f32; 4],
    pub params: [f32; 4],
}

impl LayerUniform {
    pub fn from_layer(layer: &Layer, canvas_size: [u32; 2], has_texture: bool) -> Self {
        let t = layer.transform;
        let cw = (canvas_size[0].max(1) as f32) * t.width.max(0.001);
        let ch = (canvas_size[1].max(1) as f32) * t.height.max(0.001);
        let aspect = (cw / ch).max(0.01);

        let (color, use_tex) = match &layer.kind {
            LayerKind::SolidColor { rgba } => (*rgba, 0.0),
            LayerKind::DisplayCapture { .. }
            | LayerKind::WindowCapture { .. }
            | LayerKind::ImageOverlay { .. }
            | LayerKind::WebOverlay { .. } => {
                if has_texture {
                    ([1.0, 1.0, 1.0, 1.0], 1.0)
                } else {
                    // Subtle obsidian placeholder card before first frame arrives
                    ([0.07, 0.09, 0.13, 0.72], 0.0)
                }
            }
        };

        Self {
            rect: [t.x, t.y, t.width, t.height],
            color,
            params: [use_tex, t.corner_radius, aspect, t.opacity],
        }
    }
}

struct LayerGpuSlot {
    texture: wgpu::Texture,
    size: [u32; 2],
    uniform_buf: wgpu::Buffer,
    bind_group: wgpu::BindGroup,
}

/// Pure GPU multi-layer scene compositor targeting an offscreen `Rgba8Unorm` canvas texture.
pub struct GpuCompositor {
    pipeline: wgpu::RenderPipeline,
    bind_group_layout: wgpu::BindGroupLayout,
    sampler: wgpu::Sampler,
    fallback_view: wgpu::TextureView,
    output_texture: wgpu::Texture,
    output_view: wgpu::TextureView,
    canvas_size: [u32; 2],
    layer_slots: HashMap<u64, LayerGpuSlot>,
    solid_slots: HashMap<u64, (wgpu::Buffer, wgpu::BindGroup)>,
}

impl GpuCompositor {
    pub fn new(device: &wgpu::Device, queue: &wgpu::Queue, canvas_size: [u32; 2]) -> Self {
        let canvas_size = [canvas_size[0].max(16), canvas_size[1].max(16)];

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

        let output_texture = create_rgba_texture(device, "rustcast_canvas_output", canvas_size, true);
        let output_view = output_texture.create_view(&wgpu::TextureViewDescriptor::default());

        Self {
            pipeline,
            bind_group_layout,
            sampler,
            fallback_view,
            output_texture,
            output_view,
            canvas_size,
            layer_slots: HashMap::new(),
            solid_slots: HashMap::new(),
        }
    }

    pub fn canvas_size(&self) -> [u32; 2] {
        self.canvas_size
    }

    pub fn output_view(&self) -> &wgpu::TextureView {
        &self.output_view
    }

    pub fn output_texture(&self) -> &wgpu::Texture {
        &self.output_texture
    }

    /// Resizes the offscreen canvas (e.g., switching 16:9 <-> 9:16). Returns true if reallocated.
    pub fn resize_canvas(&mut self, device: &wgpu::Device, new_size: [u32; 2]) -> bool {
        let clamped = [new_size[0].max(16), new_size[1].max(16)];
        if clamped == self.canvas_size {
            return false;
        }
        self.canvas_size = clamped;
        self.output_texture = create_rgba_texture(device, "rustcast_canvas_output", clamped, true);
        self.output_view = self
            .output_texture
            .create_view(&wgpu::TextureViewDescriptor::default());
        true
    }

    /// Uploads raw RGBA8 pixels for a specific layer directly to its GPU texture.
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
            let uniform_buf = create_uniform_buffer(device);
            let bind_group =
                create_bind_group(device, &self.bind_group_layout, &uniform_buf, &view, &self.sampler);
            self.layer_slots.insert(
                layer_id,
                LayerGpuSlot {
                    texture,
                    size: [width, height],
                    uniform_buf,
                    bind_group,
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
        let img = image::open(path).map_err(|e| CompositorError::ImageLoad {
            path: path.display().to_string(),
            reason: e.to_string(),
        })?;
        let rgba = img.to_rgba8();
        let (w, h) = rgba.dimensions();
        self.upload_layer_rgba(device, queue, layer_id, w, h, rgba.as_raw());
        Ok([w, h])
    }

    pub fn remove_layer_texture(&mut self, layer_id: u64) {
        self.layer_slots.remove(&layer_id);
        self.solid_slots.remove(&layer_id);
    }

    /// Composites all visible layers in `scene` onto `output_texture` in a single GPU render pass.
    pub fn render_scene(&mut self, device: &wgpu::Device, queue: &wgpu::Queue, scene: &Scene) {
        // Prepare uniform buffers for every visible layer before opening the render pass.
        let mut draw_order: Vec<(u64, bool)> = Vec::with_capacity(scene.layers.len());
        for layer in &scene.layers {
            if !layer.visible || layer.transform.opacity <= 0.001 {
                continue;
            }
            let has_tex = self.layer_slots.contains_key(&layer.id);
            let uniform = LayerUniform::from_layer(layer, self.canvas_size, has_tex);
            let bytes = bytemuck::bytes_of(&uniform);

            if has_tex {
                if let Some(slot) = self.layer_slots.get(&layer.id) {
                    queue.write_buffer(&slot.uniform_buf, 0, bytes);
                    draw_order.push((layer.id, true));
                }
            } else {
                let entry = self.solid_slots.entry(layer.id).or_insert_with(|| {
                    let buf = create_uniform_buffer(device);
                    let bg = create_bind_group(
                        device,
                        &self.bind_group_layout,
                        &buf,
                        &self.fallback_view,
                        &self.sampler,
                    );
                    (buf, bg)
                });
                queue.write_buffer(&entry.0, 0, bytes);
                draw_order.push((layer.id, false));
            }
        }

        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("rustcast_compositor_encoder"),
        });

        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("rustcast_compositor_pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &self.output_view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color {
                            r: 0.023,
                            g: 0.031,
                            b: 0.043,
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
            for (layer_id, is_textured) in &draw_order {
                let bg = if *is_textured {
                    self.layer_slots.get(layer_id).map(|s| &s.bind_group)
                } else {
                    self.solid_slots.get(layer_id).map(|(_, bg)| bg)
                };
                if let Some(bind_group) = bg {
                    pass.set_bind_group(0, bind_group, &[]);
                    pass.draw(0..6, 0..1);
                }
            }
        }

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
    fn layer_uniform_matches_wgsl_48_byte_alignment() {
        assert_eq!(std::mem::size_of::<LayerUniform>(), 48);
    }

    #[test]
    fn layer_uniform_sets_texture_and_solid_flags_accurately() {
        let solid = Layer {
            id: 1,
            name: "BG".to_owned(),
            kind: LayerKind::SolidColor {
                rgba: [0.2, 0.3, 0.4, 1.0],
            },
            transform: LayerTransform::fullscreen(),
            visible: true,
            locked: false,
        };
        let u_solid = LayerUniform::from_layer(&solid, [1920, 1080], false);
        assert_eq!(u_solid.params[0], 0.0);
        assert_eq!(u_solid.color, [0.2, 0.3, 0.4, 1.0]);

        let display = Layer {
            id: 2,
            name: "Monitor".to_owned(),
            kind: LayerKind::DisplayCapture { monitor_index: 0 },
            transform: LayerTransform::fullscreen(),
            visible: true,
            locked: false,
        };
        let u_tex = LayerUniform::from_layer(&display, [1920, 1080], true);
        assert_eq!(u_tex.params[0], 1.0);
        assert!((u_tex.params[2] - (1920.0 / 1080.0)).abs() < 0.01);
    }
}
