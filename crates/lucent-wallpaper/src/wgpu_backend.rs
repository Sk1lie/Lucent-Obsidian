//! Shared-GPU (`wgpu` DX12) renderer for WGSL shaders, static images, animated GIF/WebP,
//! and offscreen 320x180 shader thumbnail generation.

use std::collections::HashMap;
use std::fs::File;
use std::io::BufReader;
use std::path::Path;
use std::time::{Duration, Instant};

use bytemuck::{Pod, Zeroable};
use image::AnimationDecoder;
use lucent_core::storage::wallpapers::{THUMB_H, THUMB_W};
use lucent_render::Gpu;
use windows::Win32::Foundation::HWND;

use crate::scale::{FitMode, image_uv_xform};

const COMMON_WGSL: &str = include_str!("shaders/common.wgsl");
const IMAGE_BLIT_WGSL: &str = include_str!("shaders/image_blit.wgsl");

/// Look up the WGSL fragment source for a built-in shader ID.
pub fn builtin_shader_source(id: &str) -> Option<&'static str> {
    match id {
        "builtin:obsidian-liquid" => Some(include_str!("shaders/obsidian_liquid.wgsl")),
        "builtin:aurora-flow" => Some(include_str!("shaders/aurora_flow.wgsl")),
        "builtin:midnight-mesh" => Some(include_str!("shaders/midnight_mesh.wgsl")),
        "builtin:starfield-drift" => Some(include_str!("shaders/starfield_drift.wgsl")),
        _ => None,
    }
}

/// Assemble a complete WGSL module from either a fragment-only snippet or a full custom shader.
pub fn wrap_shader_source(src: &str) -> String {
    if src.contains("@vertex") {
        src.to_string()
    } else {
        format!("{COMMON_WGSL}\n{src}")
    }
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct ShaderUniforms {
    resolution: [f32; 2],
    time: f32,
    delta_time: f32,
    frame: u32,
    _pad: [u32; 3],
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct BlitUniforms {
    uv_xform: [f32; 4],
}

pub struct WgpuSurface {
    pub surface: wgpu::Surface<'static>,
    pub config: wgpu::SurfaceConfiguration,
}

impl WgpuSurface {
    pub fn new(gpu: &Gpu, hwnd: HWND, width: u32, height: u32) -> Result<Self, String> {
        let mut handle = wgpu::rwh::Win32WindowHandle::new(
            std::num::NonZeroIsize::new(hwnd.0 as isize).ok_or("invalid wallpaper HWND")?,
        );
        handle.hinstance = None;
        let raw_window = wgpu::rwh::RawWindowHandle::Win32(handle);
        let raw_display = wgpu::rwh::RawDisplayHandle::Windows(wgpu::rwh::WindowsDisplayHandle::new());

        let surface = unsafe {
            gpu.instance
                .create_surface_unsafe(wgpu::SurfaceTargetUnsafe::RawHandle {
                    raw_display_handle: Some(raw_display),
                    raw_window_handle: raw_window,
                })
                .map_err(|e| format!("wgpu create_surface_unsafe: {e}"))?
        };

        let caps = surface.get_capabilities(&gpu.adapter);
        let format = caps
            .formats
            .iter()
            .copied()
            .find(|f| matches!(f, wgpu::TextureFormat::Bgra8Unorm | wgpu::TextureFormat::Rgba8Unorm))
            .or_else(|| caps.formats.first().copied())
            .ok_or_else(|| "No compatible wgpu surface format".to_string())?;
        let alpha_mode = caps
            .alpha_modes
            .iter()
            .copied()
            .find(|m| *m == wgpu::CompositeAlphaMode::Opaque)
            .or_else(|| caps.alpha_modes.iter().copied().find(|m| *m == wgpu::CompositeAlphaMode::PreMultiplied))
            .or_else(|| caps.alpha_modes.first().copied())
            .unwrap_or(wgpu::CompositeAlphaMode::Auto);

        let config = wgpu::SurfaceConfiguration {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            format,
            width: width.max(1),
            height: height.max(1),
            present_mode: wgpu::PresentMode::Fifo,
            desired_maximum_frame_latency: 2,
            alpha_mode,
            view_formats: vec![],
            color_space: wgpu::SurfaceColorSpace::Auto,
        };
        surface.configure(&gpu.device, &config);
        Ok(Self { surface, config })
    }

    pub fn resize(&mut self, gpu: &Gpu, width: u32, height: u32) {
        let w = width.max(1);
        let h = height.max(1);
        if self.config.width == w && self.config.height == h {
            return;
        }
        self.config.width = w;
        self.config.height = h;
        self.surface.configure(&gpu.device, &self.config);
    }
}

pub struct ShaderPipeline {
    pipeline: wgpu::RenderPipeline,
    uniform_buf: wgpu::Buffer,
    bind_group: wgpu::BindGroup,
    elapsed: f32,
    frame: u32,
}

impl ShaderPipeline {
    pub fn compile(gpu: &Gpu, wgsl_src: &str, format: wgpu::TextureFormat) -> Result<Self, String> {
        let full_src = wrap_shader_source(wgsl_src);
        let scope = gpu.device.push_error_scope(wgpu::ErrorFilter::Validation);
        let module = gpu.device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("wallpaper-wgsl"),
            source: wgpu::ShaderSource::Wgsl(full_src.into()),
        });
        let bgl = gpu.device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("wallpaper-shader-bgl"),
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::FRAGMENT | wgpu::ShaderStages::VERTEX,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Uniform,
                    has_dynamic_offset: false,
                    min_binding_size: None,
                },
                count: None,
            }],
        });
        let pl = gpu.device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("wallpaper-shader-pl"),
            bind_group_layouts: &[Some(&bgl)],
            ..Default::default()
        });
        let pipeline = gpu.device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("wallpaper-shader-pipeline"),
            layout: Some(&pl),
            vertex: wgpu::VertexState {
                module: &module,
                entry_point: Some("vs_main"),
                buffers: &[],
                compilation_options: Default::default(),
            },
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            fragment: Some(wgpu::FragmentState {
                module: &module,
                entry_point: Some("fs_main"),
                targets: &[Some(wgpu::ColorTargetState {
                    format,
                    blend: None,
                    write_mask: wgpu::ColorWrites::ALL,
                })],
                compilation_options: Default::default(),
            }),
            multiview_mask: None,
            cache: None,
        });

        if let Some(err) = pollster::block_on(scope.pop()) {
            return Err(format!("WGSL compilation failed: {err}"));
        }

        let uniform_buf = gpu.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("wallpaper-shader-uniforms"),
            size: std::mem::size_of::<ShaderUniforms>() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let bind_group = gpu.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("wallpaper-shader-bg"),
            layout: &bgl,
            entries: &[wgpu::BindGroupEntry { binding: 0, resource: uniform_buf.as_entire_binding() }],
        });

        Ok(Self { pipeline, uniform_buf, bind_group, elapsed: 0.0, frame: 0 })
    }

    pub fn render(&mut self, gpu: &Gpu, surface: &mut WgpuSurface, dt: f32) -> Result<(), String> {
        self.elapsed += dt.clamp(0.0, 0.25);
        self.frame = self.frame.wrapping_add(1);
        let uniforms = ShaderUniforms {
            resolution: [surface.config.width as f32, surface.config.height as f32],
            time: self.elapsed,
            delta_time: dt,
            frame: self.frame,
            _pad: [0; 3],
        };
        gpu.queue.write_buffer(&self.uniform_buf, 0, bytemuck::bytes_of(&uniforms));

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
        let mut enc = gpu.device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("wp-shader") });
        {
            let mut rp = enc.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("wp-shader-pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations { load: wgpu::LoadOp::DontCare(unsafe { wgpu::LoadOpDontCare::enabled() }), store: wgpu::StoreOp::Store },
                })],
                ..Default::default()
            });
            rp.set_pipeline(&self.pipeline);
            rp.set_bind_group(0, &self.bind_group, &[]);
            rp.draw(0..3, 0..1);
        }
        gpu.queue.submit(Some(enc.finish()));
        gpu.queue.present(output);
        Ok(())
    }
}

/// Shared image blit pipeline cached per texture format.
pub struct ImageBlitter {
    bgl: wgpu::BindGroupLayout,
    sampler: wgpu::Sampler,
    pipelines: HashMap<wgpu::TextureFormat, wgpu::RenderPipeline>,
    shader: wgpu::ShaderModule,
}

impl ImageBlitter {
    pub fn new(gpu: &Gpu) -> Self {
        let shader = gpu.device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("wallpaper-image-blit"),
            source: wgpu::ShaderSource::Wgsl(IMAGE_BLIT_WGSL.into()),
        });
        let sampler = gpu.device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("wp-img-sampler"),
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        let bgl = gpu.device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("wp-img-bgl"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 2,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
            ],
        });
        Self { bgl, sampler, pipelines: HashMap::new(), shader }
    }

    fn pipeline(&mut self, gpu: &Gpu, format: wgpu::TextureFormat) -> &wgpu::RenderPipeline {
        self.pipelines.entry(format).or_insert_with(|| {
            let pl = gpu.device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some("wp-img-pl"),
                bind_group_layouts: &[Some(&self.bgl)],
                ..Default::default()
            });
            gpu.device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some("wp-img-pipeline"),
                layout: Some(&pl),
                vertex: wgpu::VertexState {
                    module: &self.shader,
                    entry_point: Some("vs_main"),
                    buffers: &[],
                    compilation_options: Default::default(),
                },
                primitive: wgpu::PrimitiveState::default(),
                depth_stencil: None,
                multisample: wgpu::MultisampleState::default(),
                fragment: Some(wgpu::FragmentState {
                    module: &self.shader,
                    entry_point: Some("fs_main"),
                    targets: &[Some(wgpu::ColorTargetState {
                        format,
                        blend: None,
                        write_mask: wgpu::ColorWrites::ALL,
                    })],
                    compilation_options: Default::default(),
                }),
                multiview_mask: None,
                cache: None,
            })
        })
    }
}

/// Either a static image (0% GPU after initial draw) or a RAM-cached animated GIF/WebP.
pub struct ImageSource {
    tex: wgpu::Texture,
    bind_group: wgpu::BindGroup,
    uniform_buf: wgpu::Buffer,
    width: u32,
    height: u32,
    /// Non-empty for animated GIF/WebP: `(rgba_pixels, delay)`.
    frames: Vec<(Vec<u8>, Duration)>,
    frame_idx: usize,
    next_due: Instant,
    /// Static images render once and become completely idle until resize/fit changes.
    dirty: bool,
}

/// Cap decoded animated image memory (~96 MB) so massive uncompressed GIFs can't spike RAM.
const MAX_ANIM_DECODED_BYTES: usize = 96 * 1024 * 1024;

impl ImageSource {
    pub fn load(gpu: &Gpu, blitter: &ImageBlitter, path: &Path, animated: bool) -> Result<Self, String> {
        let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
        let (width, height, first_rgba, frames) = if animated && ext == "gif" {
            decode_gif(path)?
        } else if animated && ext == "webp" {
            decode_webp_anim(path)?
        } else {
            let img = image::open(path).map_err(|e| format!("Image open failed: {e}"))?.to_rgba8();
            let (w, h) = img.dimensions();
            (w, h, img.into_raw(), Vec::new())
        };

        let tex = gpu.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("wp-image-tex"),
            size: wgpu::Extent3d { width: width.max(1), height: height.max(1), depth_or_array_layers: 1 },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
            texture_binding_view_dimension: None,
        });
        gpu.queue.write_texture(
            tex.as_image_copy(),
            &first_rgba,
            wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(width * 4), rows_per_image: Some(height) },
            wgpu::Extent3d { width, height, depth_or_array_layers: 1 },
        );
        let view = tex.create_view(&wgpu::TextureViewDescriptor::default());
        let uniform_buf = gpu.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("wp-image-uniform"),
            size: std::mem::size_of::<BlitUniforms>() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let bind_group = gpu.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("wp-image-bg"),
            layout: &blitter.bgl,
            entries: &[
                wgpu::BindGroupEntry { binding: 0, resource: wgpu::BindingResource::TextureView(&view) },
                wgpu::BindGroupEntry { binding: 1, resource: wgpu::BindingResource::Sampler(&blitter.sampler) },
                wgpu::BindGroupEntry { binding: 2, resource: uniform_buf.as_entire_binding() },
            ],
        });

        let first_delay = frames.first().map(|f| f.1).unwrap_or(Duration::from_secs(3600));
        Ok(Self {
            tex,
            bind_group,
            uniform_buf,
            width,
            height,
            frames,
            frame_idx: 0,
            next_due: Instant::now() + first_delay,
            dirty: true,
        })
    }

    pub fn is_animated(&self) -> bool {
        self.frames.len() > 1
    }

    pub fn mark_dirty(&mut self) {
        self.dirty = true;
    }

    pub fn next_frame_due(&self) -> Option<Instant> {
        if self.dirty {
            Some(Instant::now())
        } else if self.is_animated() {
            Some(self.next_due)
        } else {
            None
        }
    }

    pub fn render_if_due(
        &mut self,
        gpu: &Gpu,
        blitter: &mut ImageBlitter,
        surface: &mut WgpuSurface,
        fit: FitMode,
    ) -> Result<bool, String> {
        let now = Instant::now();
        let mut need_draw = self.dirty;
        if self.is_animated() && now >= self.next_due {
            self.frame_idx = (self.frame_idx + 1) % self.frames.len();
            let (pixels, delay) = &self.frames[self.frame_idx];
            gpu.queue.write_texture(
                self.tex.as_image_copy(),
                pixels,
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(self.width * 4),
                    rows_per_image: Some(self.height),
                },
                wgpu::Extent3d { width: self.width, height: self.height, depth_or_array_layers: 1 },
            );
            self.next_due = now + *delay;
            need_draw = true;
        }
        if !need_draw {
            return Ok(false);
        }
        self.dirty = false;

        let xform = image_uv_xform(self.width, self.height, surface.config.width, surface.config.height, fit);
        gpu.queue.write_buffer(&self.uniform_buf, 0, bytemuck::bytes_of(&BlitUniforms { uv_xform: xform }));

        let output = match surface.surface.get_current_texture() {
            wgpu::CurrentSurfaceTexture::Success(tex) | wgpu::CurrentSurfaceTexture::Suboptimal(tex) => tex,
            wgpu::CurrentSurfaceTexture::Outdated | wgpu::CurrentSurfaceTexture::Lost => {
                surface.surface.configure(&gpu.device, &surface.config);
                self.dirty = true;
                return Ok(false);
            }
            wgpu::CurrentSurfaceTexture::Timeout | wgpu::CurrentSurfaceTexture::Occluded => {
                self.dirty = true;
                return Ok(false);
            }
            wgpu::CurrentSurfaceTexture::Validation => return Err("surface validation error".into()),
        };

        let view = output.texture.create_view(&wgpu::TextureViewDescriptor::default());
        let pipeline = blitter.pipeline(gpu, surface.config.format);
        let mut enc = gpu.device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("wp-img") });
        {
            let mut rp = enc.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("wp-img-pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations { load: wgpu::LoadOp::DontCare(unsafe { wgpu::LoadOpDontCare::enabled() }), store: wgpu::StoreOp::Store },
                })],
                ..Default::default()
            });
            rp.set_pipeline(pipeline);
            rp.set_bind_group(0, &self.bind_group, &[]);
            rp.draw(0..3, 0..1);
        }
        gpu.queue.submit(Some(enc.finish()));
        gpu.queue.present(output);
        Ok(true)
    }
}

fn decode_gif(path: &Path) -> Result<(u32, u32, Vec<u8>, Vec<(Vec<u8>, Duration)>), String> {
    let f = File::open(path).map_err(|e| e.to_string())?;
    let dec = image::codecs::gif::GifDecoder::new(BufReader::new(f)).map_err(|e| format!("GIF decode: {e}"))?;
    collect_frames(dec.into_frames())
}

fn decode_webp_anim(path: &Path) -> Result<(u32, u32, Vec<u8>, Vec<(Vec<u8>, Duration)>), String> {
    let f = File::open(path).map_err(|e| e.to_string())?;
    let dec = image::codecs::webp::WebPDecoder::new(BufReader::new(f)).map_err(|e| format!("WebP decode: {e}"))?;
    if !dec.has_animation() {
        let img = image::DynamicImage::from_decoder(dec).map_err(|e| e.to_string())?.to_rgba8();
        let (w, h) = img.dimensions();
        return Ok((w, h, img.into_raw(), Vec::new()));
    }
    collect_frames(dec.into_frames())
}

fn collect_frames(frames: image::Frames<'_>) -> Result<(u32, u32, Vec<u8>, Vec<(Vec<u8>, Duration)>), String> {
    let mut out = Vec::new();
    let mut total_bytes = 0usize;
    let mut dims = (0u32, 0u32);
    for frame in frames {
        let frame = frame.map_err(|e| format!("Frame decode: {e}"))?;
        let (num, den) = frame.delay().numer_denom_ms();
        let ms = if den == 0 { 100 } else { (num / den).max(16) };
        let buf = frame.into_buffer();
        if dims == (0, 0) {
            dims = buf.dimensions();
        }
        let raw = buf.into_raw();
        total_bytes += raw.len();
        out.push((raw, Duration::from_millis(ms as u64)));
        if total_bytes >= MAX_ANIM_DECODED_BYTES {
            break;
        }
    }
    if out.is_empty() {
        return Err("Animated image contains no frames".into());
    }
    let first = out[0].0.clone();
    if out.len() == 1 {
        Ok((dims.0, dims.1, first, Vec::new()))
    } else {
        Ok((dims.0, dims.1, first, out))
    }
}

/// Render a single `320x180` offscreen frame of a WGSL shader at `t = 2.5s` and encode as PNG bytes.
pub fn render_shader_thumbnail_png(gpu: &Gpu, wgsl_src: &str) -> Result<Vec<u8>, String> {
    let format = wgpu::TextureFormat::Rgba8Unorm;
    let shader = ShaderPipeline::compile(gpu, wgsl_src, format)?;
    let tex = gpu.device.create_texture(&wgpu::TextureDescriptor {
        label: Some("wp-thumb-rt"),
        size: wgpu::Extent3d { width: THUMB_W, height: THUMB_H, depth_or_array_layers: 1 },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
        texture_binding_view_dimension: None,
    });
    let view = tex.create_view(&wgpu::TextureViewDescriptor::default());

    let uniforms = ShaderUniforms {
        resolution: [THUMB_W as f32, THUMB_H as f32],
        time: 2.5,
        delta_time: 0.016,
        frame: 150,
        _pad: [0; 3],
    };
    gpu.queue.write_buffer(&shader.uniform_buf, 0, bytemuck::bytes_of(&uniforms));

    let padded_row = ((THUMB_W * 4 + 255) / 256) * 256;
    let readback = gpu.device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("wp-thumb-readback"),
        size: (padded_row * THUMB_H) as u64,
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });

    let mut enc = gpu.device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("wp-thumb") });
    {
        let mut rp = enc.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("wp-thumb-pass"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: &view,
                depth_slice: None,
                resolve_target: None,
                ops: wgpu::Operations { load: wgpu::LoadOp::Clear(wgpu::Color::BLACK), store: wgpu::StoreOp::Store },
            })],
            ..Default::default()
        });
        rp.set_pipeline(&shader.pipeline);
        rp.set_bind_group(0, &shader.bind_group, &[]);
        rp.draw(0..3, 0..1);
    }
    enc.copy_texture_to_buffer(
        tex.as_image_copy(),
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

    let img = image::RgbaImage::from_raw(THUMB_W, THUMB_H, rgba).ok_or("thumb image dimensions mismatch")?;
    let mut png = Vec::new();
    img.write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
        .map_err(|e| e.to_string())?;
    Ok(png)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_builtin_shaders_parse_and_validate_with_naga() {
        for id in [
            "builtin:obsidian-liquid",
            "builtin:aurora-flow",
            "builtin:midnight-mesh",
            "builtin:starfield-drift",
        ] {
            let src = builtin_shader_source(id).expect("builtin exists");
            let full = wrap_shader_source(src);
            let module = naga::front::wgsl::parse_str(&full).unwrap_or_else(|e| panic!("{id} parse failed:\n{}", e.emit_to_string(&full)));
            let mut validator = naga::valid::Validator::new(naga::valid::ValidationFlags::all(), naga::valid::Capabilities::all());
            validator.validate(&module).unwrap_or_else(|e| panic!("{id} validate failed: {e:?}"));
        }
        // Also validate the image blit shader.
        let module = naga::front::wgsl::parse_str(IMAGE_BLIT_WGSL).expect("image_blit parse");
        let mut validator = naga::valid::Validator::new(naga::valid::ValidationFlags::all(), naga::valid::Capabilities::all());
        validator.validate(&module).expect("image_blit validate");
    }
}
