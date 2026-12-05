// Output binding (`@group(0) @binding(3) var output_image: ...`) is prepended per format.

struct Color {
    coefficients: vec4<i32>,
    y_scale: i32,
    y_offset: i32,
    bits: u32,
    primaries: u32,
    transfer: u32,
    matrix: u32,
    hdr_mode: u32,
    deinterlace_mode: u32,
    overlay_rect: vec4<u32>,
    sdr_white_nits: f32,
    max_luminance_nits: f32,
    src_peak_nits: f32,
    flags: u32,
}

@group(0) @binding(0) var luma: texture_2d<u32>;
@group(0) @binding(1) var chroma: texture_2d<u32>;
@group(0) @binding(2) var subtitles: texture_2d<f32>;
@group(0) @binding(4) var<uniform> color: Color;
@group(0) @binding(5) var prev_luma: texture_2d<u32>;
@group(0) @binding(6) var prev_chroma: texture_2d<u32>;
@group(0) @binding(7) var next_luma: texture_2d<u32>;
@group(0) @binding(8) var next_chroma: texture_2d<u32>;

var<workgroup> wg_chroma: array<vec2<f32>, 36>;

fn luma_norm_from(tex: texture_2d<u32>, p: vec2<i32>, dim: vec2<i32>) -> f32 {
    let cp = clamp(p, vec2<i32>(0), dim - vec2<i32>(1));
    let raw = textureLoad(tex, cp, 0).r;
    if color.bits == 10u {
        return f32(raw >> 6u) / 1023.0;
    }
    return f32(raw) / 255.0;
}

fn chroma_norm_from(tex: texture_2d<u32>, p: vec2<i32>, dim: vec2<i32>) -> vec2<f32> {
    let cp = clamp(p, vec2<i32>(0), dim - vec2<i32>(1));
    let raw = textureLoad(tex, cp, 0).rg;
    if color.bits == 10u {
        return vec2<f32>(raw >> vec2<u32>(6u)) / 1023.0;
    }
    return vec2<f32>(raw) / 255.0;
}

fn eval_bwdif_scalar(
    prev_tex: texture_2d<u32>,
    curr_tex: texture_2d<u32>,
    next_tex: texture_2d<u32>,
    p: vec2<i32>,
    dim: vec2<i32>,
) -> f32 {
    let ym1 = select(p.y - 1, min(dim.y - 1, 1), p.y == 0);
    let yp1 = select(p.y + 1, max(dim.y - 2, 0), p.y + 1 >= dim.y);
    let ym3 = max(p.y - 3, 0);
    let yp3 = min(p.y + 3, dim.y - 1);

    let a = luma_norm_from(curr_tex, vec2(p.x, ym3), dim);
    let c = luma_norm_from(curr_tex, vec2(p.x, ym1), dim);
    let d = luma_norm_from(curr_tex, p, dim);
    let e = luma_norm_from(curr_tex, vec2(p.x, yp1), dim);
    let g = luma_norm_from(curr_tex, vec2(p.x, yp3), dim);

    let weston_v = clamp(0.526001 * (c + e) - 0.026001 * (a + g), 0.0, 1.0);

    var best_dx = 0;
    var best_score = 1e9;
    for (var dx = -3; dx <= 3; dx = dx + 1) {
        var sad = 0.0;
        for (var k = -1; k <= 1; k = k + 1) {
            let top = luma_norm_from(curr_tex, vec2(p.x + dx + k, ym1), dim);
            let bot = luma_norm_from(curr_tex, vec2(p.x - dx + k, yp1), dim);
            sad = sad + abs(top - bot);
        }
        let score = sad + 0.002 * f32(abs(dx));
        if score < best_score {
            best_score = score;
            best_dx = dx;
        }
    }

    var spatial = weston_v;
    if best_dx != 0 {
        spatial = 0.5 * (
            luma_norm_from(curr_tex, vec2(p.x + best_dx, ym1), dim) +
            luma_norm_from(curr_tex, vec2(p.x - best_dx, yp1), dim)
        );
    }

    let has_temporal = (color.flags & 4u) != 0u;
    if !has_temporal {
        return spatial;
    }

    let prev_d = luma_norm_from(prev_tex, p, dim);
    let next_d = luma_norm_from(next_tex, p, dim);
    let b = luma_norm_from(prev_tex, vec2(p.x, ym1), dim);
    let f = luma_norm_from(prev_tex, vec2(p.x, yp1), dim);
    let h_n = luma_norm_from(next_tex, vec2(p.x, ym1), dim);
    let j_n = luma_norm_from(next_tex, vec2(p.x, yp1), dim);

    let t0 = abs(prev_d - next_d);
    let t1 = 0.5 * (abs(b - c) + abs(f - e));
    let t2 = 0.5 * (abs(h_n - c) + abs(j_n - e));
    let diff = max(0.5 * t0, max(t1, t2));
    let comb = max(max(d - max(c, e), min(c, e) - d), 0.0);

    if diff <= 1e-4 {
        return select(d, spatial, comb > 0.025);
    }

    let temp_mid = 0.5 * (prev_d + next_d);
    let lo = min(min(c, e) - diff, spatial);
    let hi = max(max(c, e) + diff, spatial);
    let weston_temp = clamp(temp_mid, lo, hi);

    let diff_w = clamp((diff - 0.01) / 0.07, 0.0, 1.0);
    let comb_w = clamp(comb / 0.04, 0.0, 1.0);
    let blend = max(diff_w, comb_w);
    return clamp(weston_temp + (spatial - weston_temp) * blend, 0.0, 1.0);
}

fn eval_bwdif_chroma(p: vec2<i32>, dim: vec2<i32>) -> vec2<f32> {
    let ym1 = select(p.y - 1, min(dim.y - 1, 1), p.y == 0);
    let yp1 = select(p.y + 1, max(dim.y - 2, 0), p.y + 1 >= dim.y);
    let ym3 = max(p.y - 3, 0);
    let yp3 = min(p.y + 3, dim.y - 1);

    let a = chroma_norm_from(chroma, vec2(p.x, ym3), dim);
    let c = chroma_norm_from(chroma, vec2(p.x, ym1), dim);
    let d = chroma_norm_from(chroma, p, dim);
    let e = chroma_norm_from(chroma, vec2(p.x, yp1), dim);
    let g = chroma_norm_from(chroma, vec2(p.x, yp3), dim);

    let spatial = clamp(0.526001 * (c + e) - 0.026001 * (a + g), vec2(0.0), vec2(1.0));
    let has_temporal = (color.flags & 4u) != 0u;
    if !has_temporal {
        return spatial;
    }

    let prev_d = chroma_norm_from(prev_chroma, p, dim);
    let next_d = chroma_norm_from(next_chroma, p, dim);
    let b = chroma_norm_from(prev_chroma, vec2(p.x, ym1), dim);
    let f = chroma_norm_from(prev_chroma, vec2(p.x, yp1), dim);
    let h_n = chroma_norm_from(next_chroma, vec2(p.x, ym1), dim);
    let j_n = chroma_norm_from(next_chroma, vec2(p.x, yp1), dim);

    let t0 = abs(prev_d - next_d);
    let t1 = 0.5 * (abs(b - c) + abs(f - e));
    let t2 = 0.5 * (abs(h_n - c) + abs(j_n - e));
    let diff = max(0.5 * t0, max(t1, t2));
    let comb = max(max(d - max(c, e), min(c, e) - d), vec2(0.0));

    let temp_mid = 0.5 * (prev_d + next_d);
    let lo = min(min(c, e) - diff, spatial);
    let hi = max(max(c, e) + diff, spatial);
    let weston_temp = clamp(temp_mid, lo, hi);
    let diff_w = clamp((diff - vec2(0.01)) / 0.07, vec2(0.0), vec2(1.0));
    let comb_w = clamp(comb / 0.04, vec2(0.0), vec2(1.0));
    let blend = max(diff_w, comb_w);
    let stationary = select(d, spatial, comb > vec2(0.025));
    let motion = clamp(weston_temp + (spatial - weston_temp) * blend, vec2(0.0), vec2(1.0));
    return select(motion, stationary, diff <= vec2(1e-4));
}

fn load_luma_u32(p: vec2<i32>) -> u32 {
    if color.deinterlace_mode == 0u {
        return textureLoad(luma, p, 0).r;
    }
    let keep_parity = select(1, 0, color.deinterlace_mode == 1u);
    if (p.y & 1) == keep_parity {
        return textureLoad(luma, p, 0).r;
    }
    let dim = vec2<i32>(textureDimensions(luma));
    let v = eval_bwdif_scalar(prev_luma, luma, next_luma, p, dim);
    if color.bits == 10u {
        return u32(round(v * 1023.0)) << 6u;
    }
    return u32(round(v * 255.0));
}

fn load_chroma_wg_f(p: vec2<i32>, tile_base: vec2<i32>, chroma_dim: vec2<i32>) -> vec2<f32> {
    if color.deinterlace_mode == 0u {
        return chroma_norm_from(chroma, p, chroma_dim);
    }
    let rel = p - tile_base;
    if rel.x >= 0 && rel.x < 6 && rel.y >= 0 && rel.y < 6 {
        return wg_chroma[rel.y * 6 + rel.x];
    }
    let keep_parity = select(1, 0, color.deinterlace_mode == 1u);
    if (p.y & 1) == keep_parity {
        return chroma_norm_from(chroma, p, chroma_dim);
    }
    return eval_bwdif_chroma(p, chroma_dim);
}

fn load_chroma_u32_wg(p: vec2<i32>, tile_base: vec2<i32>, chroma_dim: vec2<i32>) -> vec2<u32> {
    if color.deinterlace_mode == 0u {
        return textureLoad(chroma, p, 0).rg;
    }
    let v = load_chroma_wg_f(p, tile_base, chroma_dim);
    if color.bits == 10u {
        return vec2<u32>(round(v * 1023.0)) << vec2<u32>(6u);
    }
    return vec2<u32>(round(v * 255.0));
}

fn load_luma_f(p: vec2<i32>) -> f32 {
    if color.deinterlace_mode != 0u {
        let keep_parity = select(1, 0, color.deinterlace_mode == 1u);
        if (p.y & 1) != keep_parity {
            let dim = vec2<i32>(textureDimensions(luma));
            return eval_bwdif_scalar(prev_luma, luma, next_luma, p, dim);
        }
    }
    let raw = textureLoad(luma, p, 0).r;
    if color.bits == 10u {
        return f32(raw >> 6u) / 1023.0;
    }
    return f32(raw) / 255.0;
}

fn sample_chroma_bilinear_f(pixel: vec2<i32>, tile_base: vec2<i32>, chroma_dim: vec2<i32>) -> vec2<f32> {
    let pos = max(vec2<f32>(pixel) * 0.5 - vec2<f32>(0.25), vec2<f32>(0.0));
    let base = vec2<i32>(floor(pos));
    let f = pos - vec2<f32>(base);
    let max_c = chroma_dim - vec2<i32>(1);
    let p00 = clamp(base, vec2<i32>(0), max_c);
    let p10 = clamp(base + vec2<i32>(1, 0), vec2<i32>(0), max_c);
    let p01 = clamp(base + vec2<i32>(0, 1), vec2<i32>(0), max_c);
    let p11 = clamp(base + vec2<i32>(1, 1), vec2<i32>(0), max_c);
    let top = mix(load_chroma_wg_f(p00, tile_base, chroma_dim), load_chroma_wg_f(p10, tile_base, chroma_dim), f.x);
    let bot = mix(load_chroma_wg_f(p01, tile_base, chroma_dim), load_chroma_wg_f(p11, tile_base, chroma_dim), f.x);
    return mix(top, bot, f.y);
}

fn horizontal_position(x: i32) -> vec2<i32> {
    let pos = max(0, x * 65516 - 10);
    let before = 65536 - (pos & 65535);
    let left_weight = select((before + 2) >> 2u, 0, before <= 131);
    return vec2(pos >> 16u, 16384 - left_weight);
}

fn luma10(pixel: vec2<i32>) -> i32 {
    if color.deinterlace_mode != 0u {
        return (i32(load_luma_u32(pixel) >> 6u) + 2) >> 2u;
    }
    let pos = horizontal_position(pixel.x);
    if pos.y == 0 {
        return (i32(textureLoad(luma, vec2(pos.x, pixel.y), 0).r >> 6u) + 2) >> 2u;
    }
    if pos.y == 16384 {
        let rx = min(pos.x + 1, i32(textureDimensions(luma).x) - 1);
        return (i32(textureLoad(luma, vec2(rx, pixel.y), 0).r >> 6u) + 2) >> 2u;
    }
    let a = i32(textureLoad(luma, vec2(pos.x, pixel.y), 0).r >> 6u);
    let b = i32(textureLoad(luma, vec2(min(pos.x + 1, i32(textureDimensions(luma).x) - 1), pixel.y), 0).r >> 6u);
    return (a * (16384 - pos.y) + b * pos.y + 32768) >> 16u;
}

fn chroma10_row(pos: vec2<i32>, row: i32, tile_base: vec2<i32>, chroma_dim: vec2<i32>) -> vec2<i32> {
    if color.deinterlace_mode == 0u {
        let a = vec2<i32>(textureLoad(chroma, vec2(pos.x, row), 0).rg >> vec2(6u));
        let b = vec2<i32>(textureLoad(chroma, vec2(min(pos.x + 1, chroma_dim.x - 1), row), 0).rg >> vec2(6u));
        return (a * (16384 - pos.y) + b * pos.y) >> vec2(9u);
    }
    let a_f = load_chroma_wg_f(vec2(pos.x, row), tile_base, chroma_dim);
    let b_f = load_chroma_wg_f(vec2(min(pos.x + 1, chroma_dim.x - 1), row), tile_base, chroma_dim);
    let a = vec2<i32>(round(a_f * 1023.0));
    let b = vec2<i32>(round(b_f * 1023.0));
    return (a * (16384 - pos.y) + b * pos.y) >> vec2(9u);
}

fn rgb10(pixel: vec2<i32>, tile_base: vec2<i32>, chroma_dim: vec2<i32>) -> vec3<i32> {
    let pos = horizontal_position(pixel.x / 2);
    let y = (pixel.y * 2 - 1) >> 2u;
    let last_row = chroma_dim.y - 1;
    let a = chroma10_row(pos, max(0, y), tile_base, chroma_dim);
    let b = chroma10_row(pos, min(last_row, y + 1), tile_base, chroma_dim);
    let weight = select(3, 1, (pixel.y & 1) != 0);
    let uv = clamp((a * (4 - weight) + b * weight + 256) >> vec2(9u), vec2(0), vec2(255));
    let offsets = (uv.yxxy * color.coefficients >> vec4(16u)) - (color.coefficients >> vec4(9u));
    let yuv = vec3(luma10(pixel)) + vec3(offsets.x, offsets.z + offsets.w, offsets.y);
    return (yuv * color.y_scale + vec3(color.y_offset + 32768)) >> vec3(16u);
}

fn rgb8(pixel: vec2<i32>, tile_base: vec2<i32>, chroma_dim: vec2<i32>) -> vec3<i32> {
    let y = i32(load_luma_u32(pixel));
    let uv = vec2<i32>(load_chroma_u32_wg(pixel / 2, tile_base, chroma_dim)) - 128;
    let channels = (uv.yxxy * color.coefficients) >> vec4(13u);
    let value = ((y - color.y_offset) * color.y_scale) >> 13u;
    return vec3(value) + vec3(channels.x, channels.z + channels.w, channels.y);
}

fn pq_eotf_nits(n: f32) -> f32 {
    let m1 = 0.1593017578125;
    let m2 = 78.84375;
    let c1 = 0.8359375;
    let c2 = 18.8515625;
    let c3 = 18.6875;
    let clamped = clamp(n, 0.0, 1.0);
    if clamped <= 0.0 {
        return 0.0;
    }
    let p = pow(clamped, 1.0 / m2);
    let num = max(p - c1, 0.0);
    let den = max(c2 - c3 * p, 1e-6);
    return pow(num / den, 1.0 / m1) * 10000.0;
}

fn pq_oetf_from_nits(nits: f32) -> f32 {
    let m1 = 0.1593017578125;
    let m2 = 78.84375;
    let c1 = 0.8359375;
    let c2 = 18.8515625;
    let c3 = 18.6875;
    let y = pow(clamp(nits / 10000.0, 0.0, 1.0), m1);
    return pow((c1 + c2 * y) / (1.0 + c3 * y), m2);
}

fn hlg_inv_oetf(e: f32) -> f32 {
    let a = 0.17883277;
    let b = 0.28466892;
    let c = 0.55991073;
    let v = clamp(e, 0.0, 1.0);
    if v <= 0.5 {
        return (v * v) / 3.0;
    }
    return (exp((v - c) / a) + b) / 12.0;
}

fn bt2390_map_nits(nits: f32, max_src_nits: f32, target_white_nits: f32) -> f32 {
    let peak = max(max_src_nits, target_white_nits);
    if peak <= target_white_nits + 1.0 {
        return clamp(nits, 0.0, target_white_nits);
    }
    let max_lum = max(pq_oetf_from_nits(peak), 1e-6);
    let max_tgt = pq_oetf_from_nits(target_white_nits);
    let e1 = clamp(pq_oetf_from_nits(nits) / max_lum, 0.0, 1.0);
    let max_t = clamp(max_tgt / max_lum, 0.0, 1.0);
    let ks = max(1.5 * max_t - 0.5, 0.0);
    var e2 = e1;
    if e1 >= ks && (1.0 - ks) > 1e-6 {
        let t = clamp((e1 - ks) / (1.0 - ks), 0.0, 1.0);
        let t2 = t * t;
        let t3 = t2 * t;
        e2 = (2.0 * t3 - 3.0 * t2 + 1.0) * ks
            + (t3 - 2.0 * t2 + t) * (1.0 - ks)
            + (-2.0 * t3 + 3.0 * t2) * max_t;
    }
    return pq_eotf_nits(e2 * max_lum);
}

fn srgb_to_linear_chan(c: f32) -> f32 {
    let x = clamp(c, 0.0, 1.0);
    return select(pow((x + 0.055) / 1.055, 2.4), x / 12.92, x <= 0.04045);
}

fn srgb_to_linear3(v: vec3<f32>) -> vec3<f32> {
    return vec3(srgb_to_linear_chan(v.r), srgb_to_linear_chan(v.g), srgb_to_linear_chan(v.b));
}

fn linear_to_srgb_chan(c: f32) -> f32 {
    let x = clamp(c, 0.0, 1.0);
    return select(1.055 * pow(x, 1.0 / 2.4) - 0.055, 12.92 * x, x <= 0.0031308);
}

fn linear_to_srgb3(v: vec3<f32>) -> vec3<f32> {
    return vec3(linear_to_srgb_chan(v.r), linear_to_srgb_chan(v.g), linear_to_srgb_chan(v.b));
}

fn bt2020_to_bt709(v: vec3<f32>) -> vec3<f32> {
    return vec3(
        1.6604910 * v.r - 0.5876411 * v.g - 0.0728499 * v.b,
        -0.1245505 * v.r + 1.1328999 * v.g - 0.0083494 * v.b,
        -0.0181508 * v.r - 0.1005789 * v.g + 1.1187297 * v.b,
    );
}

fn ign_dither(pixel: vec2<f32>) -> f32 {
    let n = fract(52.9829189 * fract(dot(pixel, vec2<f32>(0.06711056, 0.00583715))));
    return (n - 0.5) / 255.0;
}

@compute @workgroup_size(8, 8)
fn convert(
    @builtin(global_invocation_id) position: vec3<u32>,
    @builtin(workgroup_id) wg_id: vec3<u32>,
    @builtin(local_invocation_index) local_index: u32,
) {
    let tile_base = vec2<i32>(wg_id.xy) * 4 - vec2<i32>(1, 1);
    let chroma_dim = vec2<i32>(textureDimensions(chroma));
    if color.deinterlace_mode != 0u {
        if local_index < 36u {
            let tx = i32(local_index % 6u);
            let ty = i32(local_index / 6u);
            let cp = clamp(tile_base + vec2<i32>(tx, ty), vec2<i32>(0), chroma_dim - vec2<i32>(1));
            let keep_parity = select(1, 0, color.deinterlace_mode == 1u);
            if (cp.y & 1) == keep_parity {
                wg_chroma[local_index] = chroma_norm_from(chroma, cp, chroma_dim);
            } else {
                wg_chroma[local_index] = eval_bwdif_chroma(cp, chroma_dim);
            }
        }
        workgroupBarrier();
    }
    if any(position.xy >= textureDimensions(output_image)) {
        return;
    }
    let pixel = vec2<i32>(position.xy);
    let has_overlay = all(position.xy >= color.overlay_rect.xy) && all(position.xy < color.overlay_rect.zw);

    if color.hdr_mode == 0u {
        var code: vec3<i32>;
        if color.bits == 10u {
            code = rgb10(pixel, tile_base, chroma_dim);
        } else {
            code = rgb8(pixel, tile_base, chroma_dim);
        }
        var rgb = vec3<f32>(clamp(code, vec3(0), vec3(255))) / 255.0;
        if has_overlay {
            let sub = textureLoad(subtitles, pixel, 0);
            rgb = sub.rgb + rgb * (1.0 - sub.a);
        }
        textureStore(output_image, pixel, vec4(rgb, 1.0));
        return;
    }

    let y_raw = load_luma_f(pixel);
    let uv_raw = sample_chroma_bilinear_f(pixel, tile_base, chroma_dim);
    let is_dovi5 = color.matrix == 15u;
    let full_range = is_dovi5 || (color.flags & 1u) != 0u;

    var y_l: f32;
    var cb_l: f32;
    var cr_l: f32;
    if full_range {
        let uv_center = select(128.0 / 255.0, 512.0 / 1023.0, color.bits == 10u);
        y_l = y_raw;
        cb_l = uv_raw.x - uv_center;
        cr_l = uv_raw.y - uv_center;
    } else if color.bits == 10u {
        y_l = (y_raw - 64.0 / 1023.0) * (1023.0 / 876.0);
        cb_l = (uv_raw.x - 512.0 / 1023.0) * (1023.0 / 896.0);
        cr_l = (uv_raw.y - 512.0 / 1023.0) * (1023.0 / 896.0);
    } else {
        y_l = (y_raw - 16.0 / 255.0) * (255.0 / 219.0);
        cb_l = (uv_raw.x - 128.0 / 255.0) * (255.0 / 224.0);
        cr_l = (uv_raw.y - 128.0 / 255.0) * (255.0 / 224.0);
    }

    let is_2020_cs = is_dovi5 || color.matrix == 9u || color.matrix == 10u || color.primaries == 9u;
    var kr = 0.2126;
    var kb = 0.0722;
    if color.matrix == 4u || color.matrix == 6u {
        kr = 0.299;
        kb = 0.114;
    } else if is_2020_cs {
        kr = 0.2627;
        kb = 0.0593;
    }
    let kg = 1.0 - kr - kb;

    var rgb_nits: vec3<f32>;
    if is_dovi5 {
        let i_v = clamp(y_l, 0.0, 1.0);
        let lp = clamp(i_v + 0.097569 * cb_l + 0.205226 * cr_l, 0.0, 1.0);
        let mp = clamp(i_v - 0.113876 * cb_l + 0.133217 * cr_l, 0.0, 1.0);
        let sp = clamp(i_v + 0.032615 * cb_l - 0.676887 * cr_l, 0.0, 1.0);
        let l = pq_eotf_nits(lp);
        let m = pq_eotf_nits(mp);
        let s = pq_eotf_nits(sp);
        rgb_nits = vec3(
            3.4366067 * l - 2.5064521 * m + 0.0698454 * s,
            -0.7913296 * l + 1.9836005 * m - 0.1922709 * s,
            -0.0259499 * l - 0.0989137 * m + 1.1248636 * s,
        );
    } else {
        let cr_to_r = 2.0 * (1.0 - kr);
        let cb_to_b = 2.0 * (1.0 - kb);
        let cr_to_g = -2.0 * kr * (1.0 - kr) / kg;
        let cb_to_g = -2.0 * kb * (1.0 - kb) / kg;
        let rgb_enc = clamp(
            vec3(
                y_l + cr_to_r * cr_l,
                y_l + cb_to_g * cb_l + cr_to_g * cr_l,
                y_l + cb_to_b * cb_l,
            ),
            vec3(0.0),
            vec3(1.0),
        );
        if color.transfer == 16u {
            rgb_nits = vec3(pq_eotf_nits(rgb_enc.r), pq_eotf_nits(rgb_enc.g), pq_eotf_nits(rgb_enc.b));
        } else if color.transfer == 18u {
            let scene = vec3(hlg_inv_oetf(rgb_enc.r), hlg_inv_oetf(rgb_enc.g), hlg_inv_oetf(rgb_enc.b));
            let ys = max(dot(scene, vec3(kr, kg, kb)), 0.0);
            let gain = select(0.0, 1000.0 * pow(ys, 0.2), ys > 1e-7);
            rgb_nits = scene * gain;
        } else {
            rgb_nits = srgb_to_linear3(rgb_enc) * color.sdr_white_nits;
        }
    }

    if color.hdr_mode == 2u {
        if is_2020_cs {
            rgb_nits = bt2020_to_bt709(rgb_nits);
        }
        if color.max_luminance_nits > 0.0 {
            let peak = max(rgb_nits.r, max(rgb_nits.g, rgb_nits.b));
            let knee = color.max_luminance_nits * 0.85;
            if peak > knee {
                let headroom = max(color.max_luminance_nits - knee, 1.0);
                let excess = peak - knee;
                let mapped = knee + headroom * excess / (excess + headroom);
                rgb_nits = rgb_nits * (mapped / peak);
            }
        }
        var out_scrgb = rgb_nits / 80.0;
        if has_overlay {
            let sub = textureLoad(subtitles, pixel, 0);
            if sub.a > 1e-5 {
                let straight = clamp(sub.rgb / sub.a, vec3(0.0), vec3(1.0));
                let sub_scrgb = srgb_to_linear3(straight) * sub.a * (color.sdr_white_nits / 80.0);
                out_scrgb = sub_scrgb + out_scrgb * (1.0 - sub.a);
            }
        }
        textureStore(output_image, pixel, vec4(out_scrgb, 1.0));
        return;
    }

    // ToneMapSdr
    var rgb_lin: vec3<f32>;
    if is_dovi5 || color.transfer == 16u || color.transfer == 18u {
        let luma_w = select(vec3(0.2126, 0.7152, 0.0722), vec3(0.2627, 0.6780, 0.0593), is_2020_cs);
        let lum = max(dot(max(rgb_nits, vec3(0.0)), luma_w), 1e-6);
        let sdr_lum = bt2390_map_nits(lum, color.src_peak_nits, 203.0);
        rgb_lin = max(rgb_nits, vec3(0.0)) * (sdr_lum / (lum * 203.0));
    } else {
        rgb_lin = max(rgb_nits, vec3(0.0)) / max(color.sdr_white_nits, 1.0);
    }
    if is_2020_cs {
        rgb_lin = bt2020_to_bt709(rgb_lin);
    }
    let l7 = clamp(dot(rgb_lin, vec3(0.2126, 0.7152, 0.0722)), 0.0, 1.0);
    let min_c = min(rgb_lin.r, min(rgb_lin.g, rgb_lin.b));
    if min_c < 0.0 {
        let desat = clamp(l7 / max(l7 - min_c, 1e-6), 0.0, 1.0);
        rgb_lin = mix(vec3(l7), rgb_lin, desat);
    }
    let max_c = max(rgb_lin.r, max(rgb_lin.g, rgb_lin.b));
    if max_c > 1.0 {
        let comp = clamp((1.0 - l7) / max(max_c - l7, 1e-6), 0.0, 1.0);
        rgb_lin = mix(vec3(l7), rgb_lin, comp);
    }
    if has_overlay {
        let sub = textureLoad(subtitles, pixel, 0);
        if sub.a > 1e-5 {
            let straight = clamp(sub.rgb / sub.a, vec3(0.0), vec3(1.0));
            let sub_lin = srgb_to_linear3(straight) * sub.a;
            rgb_lin = sub_lin + rgb_lin * (1.0 - sub.a);
        }
    }
    var srgb = linear_to_srgb3(clamp(rgb_lin, vec3(0.0), vec3(1.0)));
    if (color.flags & 2u) != 0u {
        srgb = clamp(srgb + vec3(ign_dither(vec2<f32>(pixel))), vec3(0.0), vec3(1.0));
    }
    textureStore(output_image, pixel, vec4(srgb, 1.0));
}
