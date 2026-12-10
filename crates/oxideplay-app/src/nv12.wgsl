// GPU BT.709 NV12 -> RGB shader with aspect-ratio-preserving full-screen triangle.

struct Uniforms {
    scale: vec2<f32>,
    _pad: vec2<f32>,
};

@group(0) @binding(0)
var<uniform> uniforms: Uniforms;

@group(0) @binding(1)
var y_tex: texture_2d<f32>;

@group(0) @binding(2)
var uv_tex: texture_2d<f32>;

@group(0) @binding(3)
var tex_sampler: sampler;

struct VsOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

@vertex
fn vs_main(@builtin(vertex_index) vid: u32) -> VsOut {
    // Full-screen triangle covering [-1, 1] x [-1, 1]
    var positions = array<vec2<f32>, 3>(
        vec2<f32>(-1.0, -1.0),
        vec2<f32>(3.0, -1.0),
        vec2<f32>(-1.0, 3.0)
    );
    var uvs = array<vec2<f32>, 3>(
        vec2<f32>(0.0, 1.0),
        vec2<f32>(2.0, 1.0),
        vec2<f32>(0.0, -1.0)
    );

    var out: VsOut;
    let p = positions[vid];
    out.pos = vec4<f32>(p.x * uniforms.scale.x, p.y * uniforms.scale.y, 0.0, 1.0);
    out.uv = uvs[vid];
    return out;
}

@fragment
fn fs_main(in: VsOut) -> @location(0) vec4<f32> {
    let clamped_uv = clamp(in.uv, vec2<f32>(0.0, 0.0), vec2<f32>(1.0, 1.0));
    let y_sample = textureSample(y_tex, tex_sampler, clamped_uv).r;
    let uv_sample = textureSample(uv_tex, tex_sampler, clamped_uv).rg;

    let in_bounds = in.uv.x >= 0.0 && in.uv.x <= 1.0 && in.uv.y >= 0.0 && in.uv.y <= 1.0;

    // Studio-range BT.709 YCbCr -> sRGB
    let y = (y_sample - (16.0 / 255.0)) * (255.0 / 219.0);
    let u = uv_sample.r - (128.0 / 255.0);
    let v = uv_sample.g - (128.0 / 255.0);

    let r = clamp(y + 1.5748 * v, 0.0, 1.0);
    let g = clamp(y - 0.187324 * u - 0.468124 * v, 0.0, 1.0);
    let b = clamp(y + 1.8556 * u, 0.0, 1.0);

    let bg = vec4<f32>(0.043, 0.055, 0.078, 1.0);
    let video = vec4<f32>(r, g, b, 1.0);
    return select(bg, video, in_bounds);
}
