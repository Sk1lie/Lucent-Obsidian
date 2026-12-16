// Midnight Mesh: soft organic multi-blob color field with ultra-low GPU cost.
@fragment
fn fs_main(@builtin(position) frag: vec4<f32>) -> @location(0) vec4<f32> {
    let res = max(u.resolution, vec2<f32>(1.0, 1.0));
    let uv = frag.xy / res;
    let t = u.time * 0.16;

    let p0 = vec2<f32>(0.25 + 0.20 * sin(t * 0.9),        0.30 + 0.18 * cos(t * 0.7));
    let p1 = vec2<f32>(0.75 + 0.18 * cos(t * 0.8 + 1.1),  0.35 + 0.22 * sin(t * 0.6 + 0.5));
    let p2 = vec2<f32>(0.50 + 0.24 * sin(t * 0.6 + 2.4),  0.75 + 0.16 * cos(t * 0.85 + 1.7));
    let p3 = vec2<f32>(0.20 + 0.16 * cos(t * 0.75 + 3.8), 0.72 + 0.18 * sin(t * 0.7 + 2.9));

    let w0 = exp(-dot(uv - p0, uv - p0) * 4.5);
    let w1 = exp(-dot(uv - p1, uv - p1) * 4.0);
    let w2 = exp(-dot(uv - p2, uv - p2) * 4.2);
    let w3 = exp(-dot(uv - p3, uv - p3) * 4.8);
    let base = 0.22;

    let c0 = vec3<f32>(0.11, 0.36, 0.76);
    let c1 = vec3<f32>(0.48, 0.20, 0.68);
    let c2 = vec3<f32>(0.10, 0.56, 0.58);
    let c3 = vec3<f32>(0.72, 0.30, 0.42);
    let cb = vec3<f32>(0.04, 0.05, 0.09);

    let sum = base + w0 + w1 + w2 + w3;
    let col = (cb * base + c0 * w0 + c1 * w1 + c2 * w2 + c3 * w3) / sum;
    return vec4<f32>(col, 1.0);
}
