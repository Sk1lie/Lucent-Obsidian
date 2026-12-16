//! The dock UI drawn over the glass (`ui.wgsl`): one instanced draw of rounded rectangles in submission order.
//! App icons live in one texture array (64 px layers with a full mip chain, premultiplied RGBA8, filled by the
//! app's icon cache); the Start button picture in one 2D texture. The UI is rebuilt from scratch by the app each
//! frame it draws; nothing here keeps per-item state.

/// Edge of one icon layer (px). Icons are resampled to this size and mipmapped on the CPU.
pub const ICON_SIZE: u32 = 64;
/// Mip levels of an icon layer: 64 .. 1.
pub const ICON_MIPS: u32 = 7;
/// Layers in the icon array (the dock's icon cache never holds more).
pub const ICON_LAYERS: u32 = 64;
/// Widget pictures (album art, image frames, wallpaper gallery thumbnails): square layers with a full mip chain.
pub const PICTURE_SIZE: u32 = 256;
pub const PICTURE_MIPS: u32 = 9;
pub const PICTURE_LAYERS: u32 = 16;
/// No clipping.
pub const NO_CLIP: [f32; 4] = [-1.0e6, -1.0e6, 1.0e6, 1.0e6];

pub type Rgba = [f32; 4];

/// One rounded rectangle, px in the target. Colours are straight (not premultiplied) sRGB values with alpha.
#[repr(C)]
#[derive(Clone, Copy, Debug, bytemuck::Pod, bytemuck::Zeroable)]
pub struct Quad {
    pub rect: [f32; 4],
    /// Corner radius, border width, softness (shadow blur; 0 = crisp), opacity.
    pub shape: [f32; 4],
    /// Gradient direction (0 down, 1 right, 2 down-right) and the three stop positions.
    pub stops: [f32; 4],
    pub fill: [Rgba; 3],
    pub edge: [Rgba; 3],
    /// Texture kind (0 none, 1 icon layer, 2 media, 3 picture layer), layer, inset px, unused.
    pub tex: [f32; 4],
    pub uv: [f32; 4],
    /// Clip rect `[left, top, right, bottom]` px in the target (scrolling lists).
    pub clip: [f32; 4],
}

impl Quad {
    /// A crisp, flat-filled rectangle.
    pub fn new(x: f32, y: f32, w: f32, h: f32, fill: Rgba) -> Quad {
        Quad {
            rect: [x, y, w, h],
            shape: [0.0, 0.0, 0.0, 1.0],
            stops: [0.0, 0.0, 0.5, 1.0],
            fill: [fill; 3],
            edge: [[0.0; 4]; 3],
            tex: [0.0; 4],
            uv: [0.0, 0.0, 1.0, 1.0],
            clip: NO_CLIP,
        }
    }
    pub fn radius(mut self, r: f32) -> Quad {
        self.shape[0] = r;
        self
    }
    pub fn border(mut self, width: f32, color: Rgba) -> Quad {
        self.shape[1] = width;
        self.edge = [color; 3];
        self
    }
    /// Border with a 3-stop gradient along the fill's direction and stops.
    pub fn border_ramp(mut self, width: f32, colors: [Rgba; 3]) -> Quad {
        self.shape[1] = width;
        self.edge = colors;
        self
    }
    /// Gaussian-like soft edge of `blur` px (drop shadows).
    pub fn soft(mut self, blur: f32) -> Quad {
        self.shape[2] = blur;
        self
    }
    pub fn opacity(mut self, a: f32) -> Quad {
        self.shape[3] = a;
        self
    }
    /// 3-stop gradient: `dir` 0 down, 1 right, 2 down-right; `at` = the stop positions (0..1).
    pub fn ramp(mut self, dir: f32, at: [f32; 3], colors: [Rgba; 3]) -> Quad {
        self.stops = [dir, at[0], at[1], at[2]];
        self.fill = colors;
        self
    }
    /// The icon in array `layer`, drawn over the fill.
    pub fn icon(mut self, layer: u32) -> Quad {
        self.tex = [1.0, layer as f32, 0.0, 0.0];
        self
    }
    /// The icon layer as a mask: its coverage painted in the quad's fill colour (monochrome Lucide icons).
    pub fn mask(mut self, layer: u32) -> Quad {
        self.tex = [1.0, layer as f32, 0.0, 1.0];
        self
    }
    /// The media texture over the rect inset by `inset` px, `uv` = the part of the picture shown.
    pub fn media(mut self, inset: f32, uv: [f32; 4]) -> Quad {
        self.tex = [2.0, 0.0, inset, 0.0];
        self.uv = uv;
        self
    }
    /// Picture `layer` (album art, image frame) over the rect, `uv` = the part shown.
    pub fn picture(mut self, layer: u32, uv: [f32; 4]) -> Quad {
        self.tex = [3.0, layer as f32, 0.0, 0.0];
        self.uv = uv;
        self
    }
    /// Blur a picture quad: sample lod mip levels down.
    pub fn blurred(mut self, lod: f32) -> Quad {
        self.tex[0] = 3.0 + lod.max(0.0);
        self
    }
    pub fn clipped(mut self, clip: [f32; 4]) -> Quad {
        self.clip = clip;
        self
    }
    /// Scale about the rect's centre (pressed buttons, magnified icons).
    pub fn scaled(mut self, k: f32) -> Quad {
        let [x, y, w, h] = self.rect;
        self.rect = [x + w * (1.0 - k) / 2.0, y + h * (1.0 - k) / 2.0, w * k, h * k];
        self.shape[0] *= k;
        self
    }
}

#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct Globals {
    size: [f32; 2],
    _pad: [f32; 2],
}

use std::sync::Arc;

/// Device-level UI resources shared across every `GlassRenderer` on the same `Gpu` (one shader compile, one pipeline,
/// one sampler, and 1×1 transparent placeholder textures for windows that never upload icons / pictures / media).
pub(crate) struct UiShared {
    pipeline: wgpu::RenderPipeline,
    layout: wgpu::BindGroupLayout,
    sampler: wgpu::Sampler,
    dummy_2d: wgpu::TextureView,
    dummy_array: wgpu::TextureView,
}

impl UiShared {
    pub(crate) fn new(device: &wgpu::Device, queue: &wgpu::Queue, format: wgpu::TextureFormat) -> UiShared {
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor { label: Some("ui.wgsl"), source: wgpu::ShaderSource::Wgsl(include_str!("ui.wgsl").into()) });
        let tex_entry = |binding, view_dimension| wgpu::BindGroupLayoutEntry {
            binding,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Texture { sample_type: wgpu::TextureSampleType::Float { filterable: true }, view_dimension, multisampled: false },
            count: None,
        };
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("ui"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::VERTEX,
                    ty: wgpu::BindingType::Buffer { ty: wgpu::BufferBindingType::Uniform, has_dynamic_offset: false, min_binding_size: None },
                    count: None,
                },
                tex_entry(1, wgpu::TextureViewDimension::D2Array),
                tex_entry(2, wgpu::TextureViewDimension::D2),
                tex_entry(4, wgpu::TextureViewDimension::D2Array),
                wgpu::BindGroupLayoutEntry { binding: 3, visibility: wgpu::ShaderStages::FRAGMENT, ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering), count: None },
            ],
        });
        let pl = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor { label: Some("ui"), bind_group_layouts: &[Some(&layout)], ..Default::default() });
        let attributes = wgpu::vertex_attr_array![0 => Float32x4, 1 => Float32x4, 2 => Float32x4, 3 => Float32x4, 4 => Float32x4, 5 => Float32x4, 6 => Float32x4, 7 => Float32x4, 8 => Float32x4, 9 => Float32x4, 10 => Float32x4, 11 => Float32x4];
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("ui"),
            layout: Some(&pl),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs_ui"),
                buffers: &[Some(wgpu::VertexBufferLayout { array_stride: std::mem::size_of::<Quad>() as u64, step_mode: wgpu::VertexStepMode::Instance, attributes: &attributes })],
                compilation_options: Default::default(),
            },
            primitive: wgpu::PrimitiveState { topology: wgpu::PrimitiveTopology::TriangleStrip, ..Default::default() },
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs_ui"),
                targets: &[Some(wgpu::ColorTargetState { format, blend: Some(wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING), write_mask: wgpu::ColorWrites::ALL })],
                compilation_options: Default::default(),
            }),
            multiview_mask: None,
            cache: None,
        });
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("ui trilinear"),
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            mipmap_filter: wgpu::MipmapFilterMode::Linear,
            ..Default::default()
        });
        let d2d = tex2d(device, 1, 1, 1, 1, "ui dummy 2d");
        queue.write_texture(d2d.as_image_copy(), &[0; 4], wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(4), rows_per_image: None }, wgpu::Extent3d { width: 1, height: 1, depth_or_array_layers: 1 });
        let dummy_2d = d2d.create_view(&wgpu::TextureViewDescriptor::default());
        let darr = tex2d(device, 1, 1, 1, 1, "ui dummy array");
        queue.write_texture(darr.as_image_copy(), &[0; 4], wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(4), rows_per_image: None }, wgpu::Extent3d { width: 1, height: 1, depth_or_array_layers: 1 });
        let dummy_array = darr.create_view(&wgpu::TextureViewDescriptor { dimension: Some(wgpu::TextureViewDimension::D2Array), ..Default::default() });
        UiShared { pipeline, layout, sampler, dummy_2d, dummy_array }
    }
}

pub(crate) struct UiPipeline {
    shared: Arc<UiShared>,
    globals: wgpu::Buffer,
    instances: wgpu::Buffer,
    capacity: usize,
    /// Allocated lazily on the first `set_icon`: Toasts, Wizard, Floaters and Island never pay the ~4 MB array.
    icons: Option<(wgpu::Texture, wgpu::TextureView)>,
    media: Option<(wgpu::Texture, wgpu::TextureView)>,
    /// Allocated lazily on the first `set_picture`: Switcher, Settings, Wizard, Toasts and Floaters never pay ~2 MB.
    pictures: Option<(wgpu::Texture, wgpu::TextureView)>,
    group: wgpu::BindGroup,
    count: u32,
}

fn tex2d(device: &wgpu::Device, w: u32, h: u32, layers: u32, mips: u32, label: &str) -> wgpu::Texture {
    device.create_texture(&wgpu::TextureDescriptor {
        label: Some(label),
        size: wgpu::Extent3d { width: w, height: h, depth_or_array_layers: layers },
        mip_level_count: mips,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba8Unorm,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
        texture_binding_view_dimension: None,
    })
}

impl UiPipeline {
    pub(crate) fn new(device: &wgpu::Device, shared: Arc<UiShared>) -> UiPipeline {
        let globals = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("ui globals"),
            size: std::mem::size_of::<Globals>() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let capacity = 32;
        let instances = Self::instance_buffer(device, capacity);
        let group = Self::bind_group(device, &shared, &globals, None, None, None);
        UiPipeline { shared, globals, instances, capacity, icons: None, media: None, pictures: None, group, count: 0 }
    }

    fn instance_buffer(device: &wgpu::Device, capacity: usize) -> wgpu::Buffer {
        device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("ui quads"),
            size: (capacity * std::mem::size_of::<Quad>()) as u64,
            usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        })
    }

    fn bind_group(
        device: &wgpu::Device,
        shared: &UiShared,
        globals: &wgpu::Buffer,
        icons: Option<&wgpu::TextureView>,
        media: Option<&wgpu::TextureView>,
        pictures: Option<&wgpu::TextureView>,
    ) -> wgpu::BindGroup {
        device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("ui"),
            layout: &shared.layout,
            entries: &[
                wgpu::BindGroupEntry { binding: 0, resource: globals.as_entire_binding() },
                wgpu::BindGroupEntry { binding: 1, resource: wgpu::BindingResource::TextureView(icons.unwrap_or(&shared.dummy_array)) },
                wgpu::BindGroupEntry { binding: 2, resource: wgpu::BindingResource::TextureView(media.unwrap_or(&shared.dummy_2d)) },
                wgpu::BindGroupEntry { binding: 3, resource: wgpu::BindingResource::Sampler(&shared.sampler) },
                wgpu::BindGroupEntry { binding: 4, resource: wgpu::BindingResource::TextureView(pictures.unwrap_or(&shared.dummy_array)) },
            ],
        })
    }

    fn rebuild_group(&mut self, device: &wgpu::Device) {
        self.group = Self::bind_group(
            device,
            &self.shared,
            &self.globals,
            self.icons.as_ref().map(|(_, v)| v),
            self.media.as_ref().map(|(_, v)| v),
            self.pictures.as_ref().map(|(_, v)| v),
        );
    }

    /// One icon layer: `mips[k]` = premultiplied RGBA8 rows of `ICON_SIZE >> k` px.
    pub(crate) fn set_icon(&mut self, device: &wgpu::Device, queue: &wgpu::Queue, layer: u32, mips: &[Vec<u8>]) {
        if layer >= ICON_LAYERS {
            return;
        }
        if self.icons.is_none() {
            let tex = tex2d(device, ICON_SIZE, ICON_SIZE, ICON_LAYERS, ICON_MIPS, "dock icons");
            let view = tex.create_view(&wgpu::TextureViewDescriptor { dimension: Some(wgpu::TextureViewDimension::D2Array), ..Default::default() });
            self.icons = Some((tex, view));
            self.rebuild_group(device);
        }
        let tex = &self.icons.as_ref().expect("icons").0;
        for (level, pixels) in mips.iter().enumerate().take(ICON_MIPS as usize) {
            let edge = (ICON_SIZE >> level).max(1);
            if pixels.len() != (edge * edge * 4) as usize {
                return;
            }
            queue.write_texture(
                wgpu::TexelCopyTextureInfo { texture: tex, mip_level: level as u32, origin: wgpu::Origin3d { x: 0, y: 0, z: layer }, aspect: wgpu::TextureAspect::All },
                pixels,
                wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(edge * 4), rows_per_image: Some(edge) },
                wgpu::Extent3d { width: edge, height: edge, depth_or_array_layers: 1 },
            );
        }
    }

    /// One picture layer: `mips[k]` = premultiplied RGBA8 rows of `PICTURE_SIZE >> k` px.
    pub(crate) fn set_picture(&mut self, device: &wgpu::Device, queue: &wgpu::Queue, layer: u32, mips: &[Vec<u8>]) {
        if layer >= PICTURE_LAYERS {
            return;
        }
        if self.pictures.is_none() {
            let tex = tex2d(device, PICTURE_SIZE, PICTURE_SIZE, PICTURE_LAYERS, PICTURE_MIPS, "widget pictures");
            let view = tex.create_view(&wgpu::TextureViewDescriptor { dimension: Some(wgpu::TextureViewDimension::D2Array), ..Default::default() });
            self.pictures = Some((tex, view));
            self.rebuild_group(device);
        }
        let tex = &self.pictures.as_ref().expect("pictures").0;
        for (level, pixels) in mips.iter().enumerate().take(PICTURE_MIPS as usize) {
            let edge = (PICTURE_SIZE >> level).max(1);
            if pixels.len() != (edge * edge * 4) as usize {
                return;
            }
            queue.write_texture(
                wgpu::TexelCopyTextureInfo { texture: tex, mip_level: level as u32, origin: wgpu::Origin3d { x: 0, y: 0, z: layer }, aspect: wgpu::TextureAspect::All },
                pixels,
                wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(edge * 4), rows_per_image: Some(edge) },
                wgpu::Extent3d { width: edge, height: edge, depth_or_array_layers: 1 },
            );
        }
    }

    /// The Start button picture (premultiplied RGBA8, `w * h * 4`); reallocated only when its size changes.
    pub(crate) fn set_media(&mut self, device: &wgpu::Device, queue: &wgpu::Queue, w: u32, h: u32, pixels: &[u8]) {
        if w == 0 || h == 0 || pixels.len() != (w * h * 4) as usize {
            return;
        }
        if self.media.as_ref().is_none_or(|(t, _)| (t.width(), t.height()) != (w, h)) {
            let tex = tex2d(device, w, h, 1, 1, "start media");
            let view = tex.create_view(&wgpu::TextureViewDescriptor::default());
            self.media = Some((tex, view));
            self.rebuild_group(device);
        }
        let tex = &self.media.as_ref().expect("media").0;
        queue.write_texture(tex.as_image_copy(), pixels, wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(w * 4), rows_per_image: Some(h) }, wgpu::Extent3d { width: w, height: h, depth_or_array_layers: 1 });
    }

    pub(crate) fn prepare(&mut self, device: &wgpu::Device, queue: &wgpu::Queue, size: [f32; 2], quads: &[Quad]) {
        queue.write_buffer(&self.globals, 0, bytemuck::bytes_of(&Globals { size, _pad: [0.0; 2] }));
        if quads.len() > self.capacity {
            self.capacity = quads.len().next_power_of_two();
            self.instances = Self::instance_buffer(device, self.capacity);
        }
        if !quads.is_empty() {
            queue.write_buffer(&self.instances, 0, bytemuck::cast_slice(quads));
        }
        self.count = quads.len() as u32;
    }

    /// The quads `range` of the last `prepare`.
    pub(crate) fn draw(&self, pass: &mut wgpu::RenderPass<'_>, range: std::ops::Range<u32>) {
        if range.is_empty() {
            return;
        }
        pass.set_pipeline(&self.shared.pipeline);
        pass.set_bind_group(0, &self.group, &[]);
        pass.set_vertex_buffer(0, self.instances.slice(..(self.count as u64 * std::mem::size_of::<Quad>() as u64)));
        pass.draw(0..4, range);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_ui_shader_validates_and_matches_the_instance_layout() {
        let src = include_str!("ui.wgsl");
        let module = naga::front::wgsl::parse_str(src).unwrap_or_else(|e| panic!("{}", e.emit_to_string(src)));
        naga::valid::Validator::new(naga::valid::ValidationFlags::all(), naga::valid::Capabilities::empty()).validate(&module).expect("valid WGSL");
        // 12 vec4 attributes.
        assert_eq!(std::mem::size_of::<Quad>(), 12 * 16);
    }

    #[test]
    fn scaling_keeps_the_centre() {
        let q = Quad::new(10.0, 20.0, 40.0, 30.0, [1.0; 4]).radius(8.0).scaled(0.5);
        assert_eq!(q.rect, [20.0, 27.5, 20.0, 15.0]);
        assert_eq!(q.shape[0], 4.0);
    }
}
