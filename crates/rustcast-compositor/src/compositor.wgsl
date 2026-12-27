struct LayerUniform {
    // [x, y, width, height] in normalized [0..1] top-left canvas space
    rect: vec4<f32>,
    // Solid RGBA color (or tint when textured)
    color: vec4<f32>,
    // [use_texture (1.0/0.0), corner_radius, layer_aspect, opacity]
    params: vec4<f32>,
};

@group(0) @binding(0)
var<uniform> u_layer: LayerUniform;

@group(0) @binding(1)
var t_layer: texture_2d<f32>;

@group(0) @binding(2)
var s_layer: sampler;

struct VertexOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

@vertex
fn vs_main(@builtin(vertex_index) vi: u32) -> VertexOut {
    // Two triangles covering UV [0..1] x [0..1]
    var corners = array<vec2<f32>, 6>(
        vec2<f32>(0.0, 0.0),
        vec2<f32>(1.0, 0.0),
        vec2<f32>(0.0, 1.0),
        vec2<f32>(0.0, 1.0),
        vec2<f32>(1.0, 0.0),
        vec2<f32>(1.0, 1.0),
    );
    let uv = corners[vi];
    let cx = u_layer.rect.x + uv.x * u_layer.rect.z;
    let cy = u_layer.rect.y + uv.y * u_layer.rect.w;

    // Convert normalized top-left [0..1] to clip space [-1..1] (Y-up)
    let ndc_x = cx * 2.0 - 1.0;
    let ndc_y = 1.0 - cy * 2.0;

    var out: VertexOut;
    out.pos = vec4<f32>(ndc_x, ndc_y, 0.0, 1.0);
    out.uv = uv;
    return out;
}

@fragment
fn fs_main(in: VertexOut) -> @location(0) vec4<f32> {
    let use_tex = u_layer.params.x;
    let radius = u_layer.params.y;
    let aspect = max(u_layer.params.z, 0.01);
    let opacity = u_layer.params.w;

    var col = u_layer.color;
    if (use_tex > 0.5) {
        let texel = textureSample(t_layer, s_layer, in.uv);
        col = vec4<f32>(texel.rgb, texel.a);
    }

    var mask = 1.0;
    if (radius > 0.001) {
        let half_size = vec2<f32>(0.5 * aspect, 0.5);
        let p = (in.uv - vec2<f32>(0.5, 0.5)) * vec2<f32>(aspect, 1.0);
        let r = min(radius, min(half_size.x, half_size.y));
        let q = abs(p) - (half_size - vec2<f32>(r, r));
        let dist = length(max(q, vec2<f32>(0.0, 0.0))) + min(max(q.x, q.y), 0.0) - r;
        mask = 1.0 - smoothstep(-0.004, 0.004, dist);
    }

    let final_alpha = clamp(col.a * opacity * mask, 0.0, 1.0);
    if (final_alpha <= 0.001) {
        discard;
    }
    return vec4<f32>(col.rgb, final_alpha);
}
