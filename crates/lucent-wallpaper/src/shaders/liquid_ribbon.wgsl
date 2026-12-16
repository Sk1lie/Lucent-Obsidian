// Native DX12 port of RetroArch Pipeline Ribbon (Steam Workshop 2438936336)
// tuned with the "Liquid" (3656537021) monochrome OLED-black preset.

struct RibbonUniforms {
    time: f32,
    flip_x: f32,
    _pad0: f32,
    _pad1: f32,
};

@group(0) @binding(0) var<uniform> u: RibbonUniforms;

struct VsOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) frag_ec: vec3<f32>,
};

const VERTICAL_OFFSET: f32 = 0.406;
const AMPLITUDE: f32 = 1.98;
const PERIOD: f32 = 0.96;
const FREQUENCY: f32 = 0.3;
const SUB_AMPLITUDE: f32 = 0.8;
const SUB_PERIOD: f32 = 2.9;
const SUB_FREQ1: f32 = 1.0;
const SUB_FREQ2: f32 = 1.0;
const SUB_FREQ3: f32 = 1.0;
const SUB_FREQ4: f32 = 1.0;
const STRETCH: f32 = 3.76;
const RANDOMNOISE: f32 = 0.148;
const ALPHA: f32 = 1.9;
const SCALE_Y: f32 = 1.5;

fn iqhash(n: f32) -> f32 {
    return fract(sin(n) * 43758.5453 * RANDOMNOISE);
}

fn noise(x: vec3<f32>) -> f32 {
    let p = floor(x);
    var f = fract(x);
    f = f * f * (3.0 - 2.0 * f);
    let n = p.x + p.y * 57.0 + 113.0 * p.z;
    return mix(
        mix(
            mix(iqhash(n), iqhash(n + 1.0), f.x),
            mix(iqhash(n + 57.0), iqhash(n + 58.0), f.x),
            f.y
        ),
        mix(
            mix(iqhash(n + 113.0), iqhash(n + 114.0), f.x),
            mix(iqhash(n + 170.0), iqhash(n + 171.0), f.x),
            f.y
        ),
        f.z
    );
}

fn xmb_noise2(x: vec3<f32>, time: f32) -> f32 {
    return cos(x.z * 4.0) * cos(x.z + time / 10.0 * SUB_FREQ4 + x.x);
}

@vertex
fn vs_main(@location(0) uv: vec2<f32>) -> VsOut {
    // Matches PerspectiveCamera(fov=75, aspect, 0.1, 1000) at z=2 with mesh.scale=(aspect*1.55, 1.5, 1).
    let f = 1.30322537284;
    let px = uv.x * 1.55 * f;
    let py = uv.y * SCALE_Y * f;

    var v = vec3<f32>(px, 0.0, py);
    let v2 = v;
    var v3 = v;

    let t = u.time;
    v.y = xmb_noise2(v2, t) / 8.0 * STRETCH;

    v3.x += t / 5.0 * SUB_FREQ1;
    v3.x /= 4.0 / SUB_PERIOD;
    v3.z += (t / 10.0) * SUB_FREQ2;
    v3.y += (t / 100.0) * SUB_FREQ3;

    v.y += (noise(v3 * 7.0) / 15.0 * SUB_AMPLITUDE
        + cos(PERIOD * v.x * 2.0 - t / 2.0 * FREQUENCY) / 5.0
        - 0.3) * AMPLITUDE + VERTICAL_OFFSET;

    var out: VsOut;
    out.frag_ec = v;
    let clip_z = clamp(v.z * 0.5 + 0.5, 0.0, 1.0);
    out.pos = vec4<f32>(v.x * u.flip_x, v.y, clip_z, 1.0);
    return out;
}

@fragment
fn fs_main(in: VsOut) -> @location(0) vec4<f32> {
    let up = vec3<f32>(0.0, 0.0, 1.0);
    // Match OpenGL dFdx/dFdy sign conventions (DX12 dpdy points down; flip_x mirrors X).
    let x = dpdx(in.frag_ec) * u.flip_x;
    let y = -dpdy(in.frag_ec);
    let n = cross(x, y);
    let normal = n / max(length(n), 1e-8);
    var c = 1.0 - dot(normal, up);
    c = (1.0 - cos(c * c)) / 3.0;
    let a = clamp(c * ALPHA, 0.0, 1.0);
    return vec4<f32>(1.0, 1.0, 1.0, a);
}
