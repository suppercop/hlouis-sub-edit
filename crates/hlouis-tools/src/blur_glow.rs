//! Pure-Rust Blur & Glow (`BorderSplit` + Glow layers + spatial video edge-blur sampler).

use ass_core::{AssEvent, EditCommand, EventKind, ScriptFile};
use std::fmt::Write as _;

use crate::tag_util::{
    inject_leading_tags, sorted_unique_valid_rows, strip_matching_tags, write_ass_color_rgb,
    write_f32_compact,
};

/// Configuration for [`apply_blur_and_glow`].
#[derive(Debug, Clone, Copy, PartialEq)]
#[allow(clippy::struct_excessive_bools)]
pub struct BlurGlowConfig {
    pub core_blur: f32,
    pub split_border: bool,
    pub border_size: f32,
    pub border_blur: f32,
    pub add_glow: bool,
    pub glow_blur: f32,
    pub glow_spread: f32,
    pub glow_color_rgb: [u8; 3],
    pub glow_alpha: u8,
    pub double_glow: bool,
    pub skip_comments: bool,
}

impl Default for BlurGlowConfig {
    fn default() -> Self {
        Self {
            core_blur: 0.6,
            split_border: true,
            border_size: 2.0,
            border_blur: 1.2,
            add_glow: true,
            glow_blur: 8.0,
            glow_spread: 4.0,
            glow_color_rgb: [0x38, 0xBD, 0xF8],
            glow_alpha: 0x40,
            double_glow: false,
            skip_comments: true,
        }
    }
}

/// Telemetry returned by [`apply_blur_and_glow`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct BlurGlowReport {
    pub processed_lines: usize,
    pub inserted_layers: usize,
}

#[inline]
fn luma_at(rgba: &[u8], stride_px: usize, x: usize, y: usize) -> f32 {
    let off = (y * stride_px + x) * 4;
    if off + 2 >= rgba.len() {
        return 0.0;
    }
    0.2126 * f32::from(rgba[off])
        + 0.7152 * f32::from(rgba[off + 1])
        + 0.0722 * f32::from(rgba[off + 2])
}

/// Estimates an ASS `\blur` value in `0.4..=6.0` by measuring edge-transition width across
/// a subsampled luminance grid in `rgba` (fast spatial gradient / Laplacian ratio).
#[must_use]
pub fn estimate_video_blur_sigma(
    rgba: &[u8],
    width: u32,
    height: u32,
    crop: Option<[u32; 4]>,
) -> f32 {
    let img_w = width as usize;
    let img_h = height as usize;
    if img_w < 6 || img_h < 6 || rgba.len() < img_w.saturating_mul(img_h).saturating_mul(4) {
        return 0.8;
    }

    let (x0, y0, x1, y1) = match crop {
        Some([cx, cy, cw, ch]) if cw >= 6 && ch >= 6 => {
            let sx = (cx as usize).min(img_w.saturating_sub(6));
            let sy = (cy as usize).min(img_h.saturating_sub(6));
            let ex = sx.saturating_add(cw as usize).min(img_w);
            let ey = sy.saturating_add(ch as usize).min(img_h);
            (sx, sy, ex, ey)
        }
        _ => (img_w / 8, img_h / 8, img_w - img_w / 8, img_h - img_h / 8),
    };
    if x1 <= x0 + 4 || y1 <= y0 + 4 {
        return 0.8;
    }

    let step = (((x1 - x0) * (y1 - y0)) / 12_000).clamp(1, 8);
    let mut grad_sum = 0.0_f64;
    let mut wide_diff_sum = 0.0_f64;
    let mut edge_count = 0u64;

    let mut row = y0 + 2;
    while row + 2 < y1 {
        let mut col = x0 + 2;
        while col + 2 < x1 {
            let center_luma = luma_at(rgba, img_w, col, row);
            let g1 = (luma_at(rgba, img_w, col + 1, row) - luma_at(rgba, img_w, col - 1, row))
                .abs()
                + (luma_at(rgba, img_w, col, row + 1) - luma_at(rgba, img_w, col, row - 1)).abs();
            let g2 = (luma_at(rgba, img_w, col + 2, row) - center_luma).abs()
                + (luma_at(rgba, img_w, col - 2, row) - center_luma).abs()
                + (luma_at(rgba, img_w, col, row + 2) - center_luma).abs()
                + (luma_at(rgba, img_w, col, row - 2) - center_luma).abs();
            if g1 > 12.0 {
                grad_sum += f64::from(g1);
                wide_diff_sum += f64::from(g2);
                edge_count += 1;
            }
            col += step;
        }
        row += step;
    }

    if edge_count == 0 || grad_sum <= 1e-3 {
        return 0.8;
    }
    // Sharp step edges yield wide_diff / (grad_sum) around 1.0..1.4; soft blurred edges exceed 2.0+.
    let softness = (wide_diff_sum / grad_sum).clamp(1.0, 4.0);
    let raw_blur = 0.4 + ((softness - 1.0) / 3.0) * 5.6;
    #[allow(clippy::cast_possible_truncation)]
    let rounded = ((raw_blur * 20.0).round() / 20.0).clamp(0.4, 6.0) as f32;
    rounded
}

fn build_core_tags(cfg: &BlurGlowConfig) -> String {
    let mut tags = String::with_capacity(48);
    if cfg.split_border {
        tags.push_str("\\bord0\\shad0");
    }
    tags.push_str("\\blur");
    write_f32_compact(&mut tags, cfg.core_blur.max(0.0));
    tags
}

fn build_border_tags(cfg: &BlurGlowConfig) -> String {
    let mut tags = String::with_capacity(48);
    tags.push_str("\\1a&HFF&\\bord");
    write_f32_compact(&mut tags, cfg.border_size.max(0.0));
    tags.push_str("\\shad0\\blur");
    write_f32_compact(&mut tags, cfg.border_blur.max(0.0));
    tags
}

fn build_glow_tags(color: [u8; 3], alpha: u8, spread: f32, blur: f32) -> String {
    let mut tags = String::with_capacity(64);
    tags.push_str("\\1a&HFF&\\3c");
    write_ass_color_rgb(&mut tags, color);
    let _ = write!(tags, "\\3a&H{alpha:02X}&\\bord");
    write_f32_compact(&mut tags, spread.max(0.0));
    tags.push_str("\\shad0\\blur");
    write_f32_compact(&mut tags, blur.max(0.0));
    tags
}

fn make_layer_event(base: &AssEvent, stripped_text: &str, tags: &str, layer: i32) -> AssEvent {
    let mut ev = base.clone_with_new_id();
    ev.set_layer(layer);
    ev.set_text(inject_leading_tags(stripped_text, tags));
    ev
}

fn push_blur_glow_row(
    idx: usize,
    ev: &AssEvent,
    cfg: &BlurGlowConfig,
    cmds: &mut Vec<EditCommand>,
) -> Option<usize> {
    let orig_layer = ev.layer();
    let before = ev.text();

    if !cfg.split_border && !cfg.add_glow {
        let cleaned = strip_matching_tags(before, |t| t == "blur");
        let tags = build_core_tags(cfg);
        let after = inject_leading_tags(&cleaned, &tags);
        if after == before {
            return None;
        }
        cmds.push(EditCommand::ModifyEventText {
            index: idx,
            before: before.to_owned(),
            after,
        });
        return Some(0);
    }

    let cleaned_full = strip_matching_tags(before, |t| {
        matches!(
            t,
            "blur" | "bord" | "xbord" | "ybord" | "shad" | "xshad" | "yshad"
        ) || ((cfg.split_border || cfg.add_glow) && t == "1a")
    });
    let cleaned_pfx = if cleaned_full.as_bytes().starts_with(b"{=") {
        ass_core::extradata::event_extradata_prefix_len(&cleaned_full)
    } else {
        0
    };
    let cleaned_no_prefix = &cleaned_full[cleaned_pfx..];

    let mut stacked: Vec<AssEvent> = Vec::with_capacity(4);
    let mut take_cleaned = Some(cleaned_full.as_str());
    let glow_layer = orig_layer.saturating_sub(1);
    if cfg.add_glow {
        if cfg.double_glow {
            let outer_alpha = cfg.glow_alpha.saturating_add((255 - cfg.glow_alpha) / 2);
            let outer_tags = build_glow_tags(
                cfg.glow_color_rgb,
                outer_alpha,
                cfg.glow_spread * 1.75,
                cfg.glow_blur * 1.6,
            );
            let src = take_cleaned.take().unwrap_or(cleaned_no_prefix);
            stacked.push(make_layer_event(ev, src, &outer_tags, glow_layer));
        }
        let glow_tags = build_glow_tags(
            cfg.glow_color_rgb,
            cfg.glow_alpha,
            cfg.glow_spread,
            cfg.glow_blur,
        );
        let src = take_cleaned.take().unwrap_or(cleaned_no_prefix);
        stacked.push(make_layer_event(ev, src, &glow_tags, glow_layer));
    }

    if cfg.split_border {
        let border_tags = build_border_tags(cfg);
        let src = take_cleaned.take().unwrap_or(cleaned_no_prefix);
        stacked.push(make_layer_event(ev, src, &border_tags, orig_layer));
    }

    let core_cleaned = strip_matching_tags(before, |t| {
        t == "blur"
            || (cfg.split_border
                && matches!(t, "bord" | "xbord" | "ybord" | "shad" | "xshad" | "yshad"))
    });
    let core_pfx = if core_cleaned.as_bytes().starts_with(b"{=") {
        ass_core::extradata::event_extradata_prefix_len(&core_cleaned)
    } else {
        0
    };
    let core_src = if take_cleaned.take().is_some() {
        core_cleaned.as_str()
    } else {
        &core_cleaned[core_pfx..]
    };
    let core_tags = build_core_tags(cfg);
    stacked.push(make_layer_event(
        ev,
        core_src,
        &core_tags,
        orig_layer.saturating_add(1),
    ));

    let (bottom, upper) = stacked.split_first()?;
    cmds.push(EditCommand::ModifyEvent {
        index: idx,
        before: Box::new(ev.clone()),
        after: Box::new(bottom.clone()),
    });
    for (offset, extra) in upper.iter().enumerate() {
        cmds.push(EditCommand::InsertEvent {
            index: idx + 1 + offset,
            event: extra.clone(),
        });
    }
    Some(upper.len())
}

/// Splits selected lines into stacked Core / Border / Glow layers in ONE atomic [`EditCommand`].
pub fn apply_blur_and_glow(
    script: &ScriptFile,
    selected_rows: &[usize],
    cfg: &BlurGlowConfig,
) -> Result<Option<(EditCommand, BlurGlowReport)>, String> {
    if selected_rows.is_empty() {
        return Ok(None);
    }
    let Some(sec) = script.events_section() else {
        return Ok(None);
    };
    let rows = sorted_unique_valid_rows(script, selected_rows);
    let mut cmds = Vec::new();
    let mut processed_lines = 0usize;
    let mut inserted_layers = 0usize;

    // Process in reverse row order so `InsertEvent` never shifts lower indices.
    for &idx in rows.iter().rev() {
        let Some(ev) = sec.get_event(idx) else {
            continue;
        };
        if cfg.skip_comments && ev.kind() == EventKind::Comment {
            continue;
        }
        if let Some(added) = push_blur_glow_row(idx, ev, cfg, &mut cmds) {
            processed_lines += 1;
            inserted_layers += added;
        }
    }

    if cmds.is_empty() {
        Ok(None)
    } else {
        Ok(Some((
            EditCommand::Batch(cmds),
            BlurGlowReport {
                processed_lines,
                inserted_layers,
            },
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ass_core::AssTime;

    #[test]
    fn splits_glow_border_and_core_layers_with_single_undo() {
        let mut s = ScriptFile::new_default();
        let sec = s.ensure_events_section_mut();
        let mut ev =
            AssEvent::dialogue(AssTime::ZERO, AssTime::from_cs(200), r"{\pos(100,100)}Sign");
        ev.set_layer(2);
        sec.push_event(ev);

        let cfg = BlurGlowConfig {
            double_glow: true,
            ..BlurGlowConfig::default()
        };
        let (cmd, rep) = apply_blur_and_glow(&s, &[0], &cfg)
            .expect("ok")
            .expect("some");
        assert_eq!(rep.processed_lines, 1);
        assert_eq!(rep.inserted_layers, 3); // 2 glow + 1 border + 1 core = 4 total

        cmd.apply(&mut s).expect("apply");
        let sec = s.events_section().expect("sec");
        assert_eq!(sec.event_count(), 4);
        assert_eq!(sec.get_event(0).expect("g0").layer(), 1);
        assert_eq!(sec.get_event(1).expect("g1").layer(), 1);
        assert_eq!(sec.get_event(2).expect("bd").layer(), 2);
        assert_eq!(sec.get_event(3).expect("co").layer(), 3);
        assert!(sec.get_event(2).expect("bd").text().contains(r"\1a&HFF&"));
        assert!(
            sec.get_event(3)
                .expect("co")
                .text()
                .contains(r"\bord0\shad0")
        );

        cmd.revert(&mut s).expect("undo");
        assert_eq!(s.events_section().expect("sec").event_count(), 1);
    }

    #[test]
    fn sampler_distinguishes_sharp_step_from_soft_blur() {
        let (w, h) = (32u32, 32u32);
        let mut sharp = vec![0u8; (w * h * 4) as usize];
        let mut soft = vec![0u8; (w * h * 4) as usize];
        for y in 0..h {
            for x in 0..w {
                let off = ((y * w + x) * 4) as usize;
                let s_val = if x < w / 2 { 0u8 } else { 255u8 };
                let b_val = match x.cmp(&(w / 2)) {
                    std::cmp::Ordering::Less if x + 2 < w / 2 => 0,
                    std::cmp::Ordering::Less => {
                        u8::try_from(((x + 2 - w / 2) * 80).min(255)).unwrap_or(255)
                    }
                    std::cmp::Ordering::Equal => 160,
                    std::cmp::Ordering::Greater if x <= w / 2 + 2 => 220,
                    std::cmp::Ordering::Greater => 255,
                };
                sharp[off..off + 4].copy_from_slice(&[s_val, s_val, s_val, 255]);
                soft[off..off + 4].copy_from_slice(&[b_val, b_val, b_val, 255]);
            }
        }
        let s_sharp = estimate_video_blur_sigma(&sharp, w, h, None);
        let s_soft = estimate_video_blur_sigma(&soft, w, h, None);
        assert!((0.4..=6.0).contains(&s_sharp));
        assert!(s_soft > s_sharp, "expected soft={s_soft} > sharp={s_sharp}");
    }

    #[test]
    fn w14_blur_glow_saturates_i32_max_layer_without_overflow() {
        let mut s = ScriptFile::new_default();
        let mut ev = AssEvent::dialogue(AssTime::ZERO, AssTime::from_cs(100), "Top layer");
        ev.set_layer(i32::MAX);
        s.ensure_events_section_mut().push_event(ev);

        let cfg = BlurGlowConfig::default();
        let (cmd, rep) = apply_blur_and_glow(&s, &[0], &cfg)
            .expect("ok")
            .expect("some");
        assert_eq!(rep.processed_lines, 1);
        cmd.apply(&mut s).expect("apply");
        let sec = s.events_section().expect("sec");
        assert_eq!(
            sec.get_event(sec.event_count() - 1).expect("core").layer(),
            i32::MAX
        );
    }

    #[test]
    fn blur_glow_preserves_negative_layer_order() {
        let mut s = ScriptFile::new_default();
        let mut ev = AssEvent::dialogue(AssTime::ZERO, AssTime::from_cs(100), "Neg layer");
        ev.set_layer(-5);
        s.ensure_events_section_mut().push_event(ev);

        let cfg = BlurGlowConfig::default();
        let (cmd, _) = apply_blur_and_glow(&s, &[0], &cfg)
            .expect("ok")
            .expect("some");
        cmd.apply(&mut s).expect("apply");
        let sec = s.events_section().expect("sec");
        assert_eq!(sec.get_event(0).expect("glow").layer(), -6);
    }

    #[test]
    fn opus_45_blur_glow_keeps_extradata_prefix_only_on_bottom_row() {
        let mut s = ScriptFile::new_default();
        let ev = AssEvent::dialogue(
            AssTime::ZERO,
            AssTime::from_cs(100),
            r"{=7}{\bord2\blur1}Sign",
        );
        s.ensure_events_section_mut().push_event(ev);

        let cfg = BlurGlowConfig::default();
        let (cmd, rep) = apply_blur_and_glow(&s, &[0], &cfg)
            .expect("ok")
            .expect("some");
        assert_eq!(rep.inserted_layers, 2);
        cmd.apply(&mut s).expect("apply");
        let texts: Vec<&str> = s.events().map(AssEvent::text).collect();
        assert_eq!(texts.len(), 3);
        assert!(
            texts[0].starts_with("{=7}"),
            "bottom row keeps extradata: {texts:?}"
        );
        assert!(
            !texts[1].contains("{=7}") && !texts[2].contains("{=7}"),
            "upper layers must not duplicate extradata prefix: {texts:?}"
        );
    }
}
