// Aurora Flow: calm polar ribbons drifting over a midnight sky.
@fragment
fn fs_main(@builtin(position) frag: vec4<f32>) -> @location(0) vec4<f32> {
    let res = max(u.resolution, vec2<f32>(1.0, 1.0));
    let uv = frag.xy / res;
    let t = u.time * 0.18;

    let sky_top = vec3<f32>(0.015, 0.024, 0.055);
    let sky_bot = vec3<f32>(0.030, 0.060, 0.110);
    var col = mix(sky_top, sky_bot, smoothstep(0.0, 1.0, uv.y));

    for (var i: i32 = 0; i < 4; i = i + 1) {
        let fi = f32(i);
        let speed = 0.65 + fi * 0.22;
        let x = uv.x * (2.6 + fi * 0.6) + t * speed + fi * 1.9;
        let ribbon_y = 0.26 + fi * 0.12
            + 0.08 * sin(x * 1.3 + t)
            + 0.04 * cos(x * 2.7 - t * 1.4);
        let d = abs(uv.y - ribbon_y);
        let glow = exp(-d * (14.0 - fi * 1.5));
        let shimmer = 0.65 + 0.35 * sin(uv.x * 18.0 + t * 2.5 + fi * 2.3);
        let c_a = vec3<f32>(0.10, 0.85, 0.62);
        let c_b = vec3<f32>(0.24, 0.52, 0.96);
        let c_c = vec3<f32>(0.58, 0.28, 0.88);
        let tint = mix(mix(c_a, c_b, fi / 3.0), c_c, smoothstep(0.15, 0.9, uv.x));
        col = col + tint * glow * shimmer * (0.28 - fi * 0.03);
    }

    return vec4<f32>(clamp(col, vec3<f32>(0.0), vec3<f32>(1.0)), 1.0);
}
