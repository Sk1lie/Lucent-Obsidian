//! Native real-time DX12 mesh renderer for the built-in "Liquid" monochrome silk ribbon wallpaper
//! (RetroArch Pipeline Ribbon shader with Steam Workshop 3656537021 preset).
//!
//! Renders a 143×143 subdivided plane with 4× MSAA and alpha blending directly on the shared `wgpu` GPU:
//! zero loop seams, zero video memory buffers, zero compression banding, infinite smooth motion.

use bytemuck::{Pod, Zeroable};
use lucent_core::storage::wallpapers::{THUMB_H, THUMB_W};
use lucent_render::Gpu;

use crate::wgpu_backend::WgpuSurface;

pub const LIQUID_RIBBON_ID: &str = "builtin:liquid-ribbon";

const RIBBON_WGSL: &str = include_str!("shaders/liquid_ribbon.wgsl");
const W_SEG: u32 = 143;
const H_SEG: u32 = 143;
/// Exact animation speed from preset 3656537021 (`-0.008` per frame at 60 fps = `-0.48` units/s).
const TIME_RATE: f32 = -0.48;

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct RibbonUniforms {
    time: f32,
    flip_x: f32,
    _pad0: f32,
    _pad1: f32,
}

fn build_plane_mesh() -> (Vec<[f32; 2]>, Vec<u32>) {
    let gx = W_SEG + 1;
    let gy = H_SEG + 1;
    let mut verts = Vec::with_capacity((gx * gy) as usize);
    for iy in 0..gy {
        let y = 0.5 - (iy as f32) / (H_SEG as f32);
        for ix in 0..gx {
            let x = (ix as f32) / (W_SEG as f32) - 0.5;
            verts.push([x, y]);
        }
    }
    let mut indices = Vec::with_capacity((W_SEG * H_SEG * 6) as usize);
    for iy in 0..H_SEG {
        for ix in 0..W_SEG {
            let a = ix + gx * iy;
            let b = ix + gx * (iy + 1);
            let c = (ix + 1) + gx * (iy + 1);
            let d = (ix + 1) + gx * iy;
            indices.extend_from_slice(&[a, b, d, b, c, d]);
        }
    }
    (verts, indices)
}

fn create_msaa_target(gpu: &Gpu, format: wgpu::TextureFormat, width: u32, height: u32) -> (wgpu::Texture, wgpu::TextureView) {
    let tex = gpu.device.create_texture(&wgpu::TextureDescriptor {
        label: Some("liquid-ribbon-msaa"),
        size: wgpu::Extent3d { width: width.max(1), height: height.max(1), depth_or_array_layers: 1 },
        mip_level_count: 1,
        sample_count: 4,
        dimension: wgpu::TextureDimension::D2,
        format,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
        view_formats: &[],
        texture_binding_view_dimension: None,
    });
    let view = tex.create_view(&wgpu::TextureViewDescriptor::default());
    (tex, view)
}

pub struct RibbonRenderer {
    pipeline: wgpu::RenderPipeline,
    vb: wgpu::Buffer,
    ib: wgpu::Buffer,
    index_count: u32,
    uniform_buf: wgpu::Buffer,
    bind_group: wgpu::BindGroup,
    format: wgpu::TextureFormat,
    msaa_size: (u32, u32),
    _msaa_tex: wgpu::Texture,
    msaa_view: wgpu::TextureView,
    time: f32,
}

impl RibbonRenderer {
    pub fn new(gpu: &Gpu, format: wgpu::TextureFormat, width: u32, height: u32) -> Self {
        let shader = gpu.device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("liquid_ribbon.wgsl"),
            source: wgpu::ShaderSource::Wgsl(RIBBON_WGSL.into()),
        });
        let bgl = gpu.device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("liquid-ribbon-bgl"),
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::VERTEX | wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Uniform,
                    has_dynamic_offset: false,
                    min_binding_size: None,
                },
                count: None,
            }],
        });
        let pl = gpu.device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("liquid-ribbon-pl"),
            bind_group_layouts: &[Some(&bgl)],
            ..Default::default()
        });
        let vattr = [wgpu::VertexAttribute {
            format: wgpu::VertexFormat::Float32x2,
            offset: 0,
            shader_location: 0,
        }];
        let pipeline = gpu.device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("liquid-ribbon-pipeline"),
            layout: Some(&pl),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs_main"),
                buffers: &[Some(wgpu::VertexBufferLayout {
                    array_stride: 8,
                    step_mode: wgpu::VertexStepMode::Vertex,
                    attributes: &vattr,
                })],
                compilation_options: Default::default(),
            },
            primitive: wgpu::PrimitiveState {
                cull_mode: None,
                ..Default::default()
            },
            depth_stencil: None,
            multisample: wgpu::MultisampleState {
                count: 4,
                mask: !0,
                alpha_to_coverage_enabled: false,
            },
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs_main"),
                targets: &[Some(wgpu::ColorTargetState {
                    format,
                    blend: Some(wgpu::BlendState::ALPHA_BLENDING),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
                compilation_options: Default::default(),
            }),
            multiview_mask: None,
            cache: None,
        });

        let (verts, indices) = build_plane_mesh();
        let vb = gpu.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("liquid-ribbon-vb"),
            size: (verts.len() * 8) as u64,
            usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        gpu.queue.write_buffer(&vb, 0, bytemuck::cast_slice(&verts));

        let ib = gpu.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("liquid-ribbon-ib"),
            size: (indices.len() * 4) as u64,
            usage: wgpu::BufferUsages::INDEX | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        gpu.queue.write_buffer(&ib, 0, bytemuck::cast_slice(&indices));

        let uniform_buf = gpu.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("liquid-ribbon-u"),
            size: std::mem::size_of::<RibbonUniforms>() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let bind_group = gpu.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("liquid-ribbon-bg"),
            layout: &bgl,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: uniform_buf.as_entire_binding(),
            }],
        });

        let (w, h) = (width.max(1), height.max(1));
        let (msaa_tex, msaa_view) = create_msaa_target(gpu, format, w, h);

        Self {
            pipeline,
            vb,
            ib,
            index_count: indices.len() as u32,
            uniform_buf,
            bind_group,
            format,
            msaa_size: (w, h),
            _msaa_tex: msaa_tex,
            msaa_view,
            time: 0.0,
        }
    }

    pub fn resize(&mut self, gpu: &Gpu, width: u32, height: u32) {
        let (w, h) = (width.max(1), height.max(1));
        if self.msaa_size == (w, h) {
            return;
        }
        let (tex, view) = create_msaa_target(gpu, self.format, w, h);
        self._msaa_tex = tex;
        self.msaa_view = view;
        self.msaa_size = (w, h);
    }

    pub fn render(&mut self, gpu: &Gpu, surface: &mut WgpuSurface, dt: f32) -> Result<(), String> {
        self.resize(gpu, surface.config.width, surface.config.height);
        self.time += dt.clamp(0.0, 0.25) * TIME_RATE;

        let u = RibbonUniforms { time: self.time, flip_x: -1.0, _pad0: 0.0, _pad1: 0.0 };
        gpu.queue.write_buffer(&self.uniform_buf, 0, bytemuck::bytes_of(&u));

        let output = match surface.surface.get_current_texture() {
            wgpu::CurrentSurfaceTexture::Success(tex) | wgpu::CurrentSurfaceTexture::Suboptimal(tex) => tex,
            wgpu::CurrentSurfaceTexture::Outdated | wgpu::CurrentSurfaceTexture::Lost => {
                surface.surface.configure(&gpu.device, &surface.config);
                return Ok(());
            }
            wgpu::CurrentSurfaceTexture::Timeout | wgpu::CurrentSurfaceTexture::Occluded => return Ok(()),
            wgpu::CurrentSurfaceTexture::Validation => return Err("surface validation error".into()),
        };

        let view = output.texture.create_view(&wgpu::TextureViewDescriptor::default());
        let mut enc = gpu.device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("wp-ribbon") });
        {
            let mut rp = enc.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("wp-ribbon-pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &self.msaa_view,
                    depth_slice: None,
                    resolve_target: Some(&view),
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                        store: wgpu::StoreOp::Discard,
                    },
                })],
                ..Default::default()
            });
            rp.set_pipeline(&self.pipeline);
            rp.set_bind_group(0, &self.bind_group, &[]);
            rp.set_vertex_buffer(0, self.vb.slice(..));
            rp.set_index_buffer(self.ib.slice(..), wgpu::IndexFormat::Uint32);
            rp.draw_indexed(0..self.index_count, 0, 0..1);
        }
        gpu.queue.submit(Some(enc.finish()));
        gpu.queue.present(output);
        Ok(())
    }
}

/// Render a `320x180` 4× MSAA offscreen preview PNG for the Settings › Wallpaper gallery card.
pub fn render_ribbon_thumbnail_png(gpu: &Gpu) -> Result<Vec<u8>, String> {
    let format = wgpu::TextureFormat::Rgba8Unorm;
    let renderer = RibbonRenderer::new(gpu, format, THUMB_W, THUMB_H);

    let resolve_tex = gpu.device.create_texture(&wgpu::TextureDescriptor {
        label: Some("wp-ribbon-thumb-rt"),
        size: wgpu::Extent3d { width: THUMB_W, height: THUMB_H, depth_or_array_layers: 1 },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
        texture_binding_view_dimension: None,
    });
    let resolve_view = resolve_tex.create_view(&wgpu::TextureViewDescriptor::default());

    let u = RibbonUniforms { time: -2.0, flip_x: -1.0, _pad0: 0.0, _pad1: 0.0 };
    gpu.queue.write_buffer(&renderer.uniform_buf, 0, bytemuck::bytes_of(&u));

    let padded_row = ((THUMB_W * 4 + 255) / 256) * 256;
    let readback = gpu.device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("wp-ribbon-thumb-rb"),
        size: (padded_row * THUMB_H) as u64,
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });

    let mut enc = gpu.device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("wp-ribbon-thumb") });
    {
        let mut rp = enc.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("wp-ribbon-thumb-pass"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: &renderer.msaa_view,
                depth_slice: None,
                resolve_target: Some(&resolve_view),
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                    store: wgpu::StoreOp::Discard,
                },
            })],
            ..Default::default()
        });
        rp.set_pipeline(&renderer.pipeline);
        rp.set_bind_group(0, &renderer.bind_group, &[]);
        rp.set_vertex_buffer(0, renderer.vb.slice(..));
        rp.set_index_buffer(renderer.ib.slice(..), wgpu::IndexFormat::Uint32);
        rp.draw_indexed(0..renderer.index_count, 0, 0..1);
    }
    enc.copy_texture_to_buffer(
        resolve_tex.as_image_copy(),
        wgpu::TexelCopyBufferInfo {
            buffer: &readback,
            layout: wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(padded_row), rows_per_image: Some(THUMB_H) },
        },
        wgpu::Extent3d { width: THUMB_W, height: THUMB_H, depth_or_array_layers: 1 },
    );
    gpu.queue.submit(Some(enc.finish()));

    let slice = readback.slice(..);
    let (tx, rx) = std::sync::mpsc::channel();
    slice.map_async(wgpu::MapMode::Read, move |r| {
        let _ = tx.send(r);
    });
    let _ = gpu.device.poll(wgpu::PollType::wait_indefinitely());
    rx.recv().map_err(|e| e.to_string())?.map_err(|e| format!("{e:?}"))?;

    let mapped = slice.get_mapped_range().map_err(|e| format!("{e:?}"))?;
    let mut rgba = Vec::with_capacity((THUMB_W * THUMB_H * 4) as usize);
    for y in 0..THUMB_H as usize {
        let start = y * padded_row as usize;
        rgba.extend_from_slice(&mapped[start..start + (THUMB_W * 4) as usize]);
    }
    drop(mapped);
    readback.unmap();

    let img = image::RgbaImage::from_raw(THUMB_W, THUMB_H, rgba).ok_or("thumb dimensions mismatch")?;
    let mut png = Vec::new();
    img.write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
        .map_err(|e| e.to_string())?;
    Ok(png)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn liquid_ribbon_wgsl_parses_and_validates_with_naga() {
        let module = naga::front::wgsl::parse_str(RIBBON_WGSL)
            .unwrap_or_else(|e| panic!("liquid_ribbon.wgsl parse failed:\n{}", e.emit_to_string(RIBBON_WGSL)));
        let mut validator = naga::valid::Validator::new(
            naga::valid::ValidationFlags::all(),
            naga::valid::Capabilities::all(),
        );
        validator.validate(&module).unwrap_or_else(|e| panic!("liquid_ribbon.wgsl validate failed: {e:?}"));
    }
}
