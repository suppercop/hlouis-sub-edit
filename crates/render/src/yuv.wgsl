
struct Color {
    coefficients: vec4<i32>,
    y_scale: i32,
    y_offset: i32,
    bits: u32,
    primaries: u32,
    transfer: u32,
    overlay_rect: vec4<u32>,
}

@group(0) @binding(0) var luma: texture_2d<u32>;
@group(0) @binding(1) var chroma: texture_2d<u32>;
@group(0) @binding(2) var subtitles: texture_2d<f32>;
@group(0) @binding(3) var output_image: texture_storage_2d<rgba8unorm, write>;
@group(0) @binding(4) var<uniform> color: Color;

fn horizontal_position(x: i32) -> vec2<i32> {
    // The legacy fast-bilinear high-bit-depth scaler advances by 65516/65536.
    let pos = max(0, x * 65516 - 10);
    let before = 65536 - (pos & 65535);
    // swscale drops a tap at or below 0.002 and rounds the first retained
    // coefficient to 14 bits, with the second taking the remainder.
    let left_weight = select((before + 2) >> 2u, 0, before <= 131);
    return vec2(pos >> 16u, 16384 - left_weight);
}

fn luma10(pixel: vec2<i32>) -> i32 {
    let pos = horizontal_position(pixel.x);
    let a = i32(textureLoad(luma, vec2(pos.x, pixel.y), 0).r >> 6u);
    let b = i32(textureLoad(luma, vec2(min(pos.x + 1, i32(textureDimensions(luma).x) - 1), pixel.y), 0).r >> 6u);
    return (a * (16384 - pos.y) + b * pos.y + 32768) >> 16u;
}

fn chroma10_row(pos: vec2<i32>, row: i32) -> vec2<i32> {
    let a = vec2<i32>(textureLoad(chroma, vec2(pos.x, row), 0).rg >> vec2(6u));
    let b = vec2<i32>(textureLoad(chroma, vec2(min(pos.x + 1, i32(textureDimensions(chroma).x) - 1), row), 0).rg >> vec2(6u));
    return (a * (16384 - pos.y) + b * pos.y) >> vec2(9u);
}

fn rgb10(pixel: vec2<i32>) -> vec3<i32> {
    let pos = horizontal_position(pixel.x / 2);
    let y = (pixel.y * 2 - 1) >> 2u;
    let last_row = i32(textureDimensions(chroma).y) - 1;
    let a = chroma10_row(pos, max(0, y));
    let b = chroma10_row(pos, min(last_row, y + 1));
    let weight = select(3, 1, (pixel.y & 1) != 0);
    let uv = clamp((a * (4 - weight) + b * weight + 256) >> vec2(9u), vec2(0), vec2(255));
    let offsets = (uv.yxxy * color.coefficients >> vec4(16u)) - (color.coefficients >> vec4(9u));
    let yuv = vec3(luma10(pixel)) + vec3(offsets.x, offsets.z + offsets.w, offsets.y);
    return (yuv * color.y_scale + vec3(color.y_offset + 32768)) >> vec3(16u);
}

fn rgb8(pixel: vec2<i32>) -> vec3<i32> {
    let y = i32(textureLoad(luma, pixel, 0).r);
    let uv = vec2<i32>(textureLoad(chroma, pixel / 2, 0).rg) - 128;
    let channels = (uv.yxxy * color.coefficients) >> vec4(13u);
    let value = ((y - color.y_offset) * color.y_scale) >> 13u;
    return vec3(value) + vec3(channels.x, channels.z + channels.w, channels.y);
}

@compute @workgroup_size(8, 8)
fn convert(@builtin(global_invocation_id) position: vec3<u32>) {
    if any(position.xy >= textureDimensions(output_image)) {
        return;
    }
    let pixel = vec2<i32>(position.xy);
    var code: vec3<i32>;
    if color.bits == 10u {
        code = rgb10(pixel);
    } else {
        code = rgb8(pixel);
    }
    // Keep encoded RGB here. Color.primaries and Color.transfer are the
    // inputs for a future display transform, before subtitle compositing.
    var rgb = vec3<f32>(clamp(code, vec3(0), vec3(255))) / 255.0;
    if all(position.xy >= color.overlay_rect.xy) && all(position.xy < color.overlay_rect.zw) {
        let sub = textureLoad(subtitles, pixel, 0);
        rgb = sub.rgb + rgb * (1.0 - sub.a);
    }
    textureStore(output_image, pixel, vec4(rgb, 1.0));
}
