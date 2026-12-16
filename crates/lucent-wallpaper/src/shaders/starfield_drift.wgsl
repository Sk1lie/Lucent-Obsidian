// Starfield Drift: crisp parallax star layers over a subtle deep-space nebula.
fn hash21(p_in: vec2<f32>) -> f32 {
    var p = fract(p_in * vec2<f32>(123.34, 456.21));
    p = p + dot(p, p + 45.32);
    return fract(p.x * p.y);
}

fn star_layer(uv: vec2<f32>, scale: f32, t: f32) -> vec3<f32> {
    let gv = fract(uv * scale) - 0.5;
    let id = floor(uv * scale);
    let n = hash21(id);
    let offset = vec2<f32>(fract(n * 34.1) - 0.5, fract(n * 91.7) - 0.5) * 0.72;
    let d = length(gv - offset);
    let size = mix(0.012, 0.042, pow(fract(n * 17.3), 4.0));
    let twinkle = 0.72 + 0.28 * sin(t * (1.2 + fract(n * 53.0) * 2.5) + n * 6.283);
    let brightness = smoothstep(size, 0.0, d) * twinkle * step(0.62, n);
    let tint = mix(vec3<f32>(0.72, 0.84, 1.0), vec3<f32>(1.0, 0.88, 0.76), fract(n * 11.1));
    return tint * brightness;
}

@fragment
fn fs_main(@builtin(position) frag: vec4<f32>) -> @location(0) vec4<f32> {
    let res = max(u.resolution, vec2<f32>(1.0, 1.0));
    let aspect = res.x / res.y;
    let uv = (frag.xy / res - 0.5) * vec2<f32>(aspect, 1.0);
    let t = u.time;

    // Subtle nebula backdrop
    let neb = 0.5 + 0.5 * sin(uv.x * 2.2 + t * 0.05) * cos(uv.y * 2.5 - t * 0.04);
    var col = mix(vec3<f32>(0.014, 0.018, 0.036), vec3<f32>(0.045, 0.055, 0.115), neb);

    col = col + star_layer(uv + vec2<f32>(t * 0.008, t * 0.003), 14.0, t) * 0.55;
    col = col + star_layer(uv + vec2<f32>(t * 0.016, t * 0.006), 24.0, t) * 0.80;
    col = col + star_layer(uv + vec2<f32>(t * 0.028, t * 0.010), 38.0, t) * 0.95;

    return vec4<f32>(clamp(col, vec3<f32>(0.0), vec3<f32>(1.0)), 1.0);
}
