// Obsidian Liquid: deep flowing dark-glass silk matching Lucent Obsidian.
@fragment
fn fs_main(@builtin(position) frag: vec4<f32>) -> @location(0) vec4<f32> {
    let res = max(u.resolution, vec2<f32>(1.0, 1.0));
    let aspect = res.x / res.y;
    var p = (frag.xy / res - 0.5) * vec2<f32>(aspect, 1.0) * 2.2;
    let t = u.time * 0.22;

    for (var i: i32 = 1; i <= 4; i = i + 1) {
        let fi = f32(i);
        p.x = p.x + 0.35 / fi * sin(fi * 2.1 * p.y + t * (1.0 + fi * 0.25) + fi * 1.3);
        p.y = p.y + 0.35 / fi * cos(fi * 2.1 * p.x - t * (0.9 + fi * 0.2) + fi * 0.7);
    }

    let wave = 0.5 + 0.5 * sin(p.x * 2.4 + p.y * 1.9 + t);
    let crest = pow(clamp(0.5 + 0.5 * cos(p.x * 3.1 - p.y * 2.7), 0.0, 1.0), 4.0);

    let obsidian = vec3<f32>(0.025, 0.030, 0.048);
    let slate    = vec3<f32>(0.070, 0.115, 0.210);
    let silver   = vec3<f32>(0.340, 0.520, 0.760);
    let warm     = vec3<f32>(0.420, 0.340, 0.580);

    var col = mix(obsidian, slate, smoothstep(0.15, 0.85, wave));
    col = col + silver * crest * 0.42;
    col = col + warm * pow(wave, 5.0) * 0.18;

    let uv = frag.xy / res - 0.5;
    let vig = 1.0 - dot(uv, uv) * 0.55;
    return vec4<f32>(col * clamp(vig, 0.55, 1.0), 1.0);
}
