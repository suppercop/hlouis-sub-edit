//! Pure-Rust ASS `\clip(...)`/`\iclip(...)` <-> `\p<scale>` vector drawing converter.

use ass_core::{EditCommand, RawOverrideItem, ScriptFile, scan_override_block};
use std::fmt::Write as _;

use crate::tag_util::{
    inject_leading_tags, parse_leading_f32, sorted_unique_valid_rows, strip_matching_tags,
    write_ass_color_rgb, write_f32_compact,
};

/// Conversion direction for [`apply_clip_shape`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ClipShapeDirection {
    #[default]
    ClipToShape,
    ShapeToClip,
}

/// Configuration for [`apply_clip_shape`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ClipShapeConfig {
    pub direction: ClipShapeDirection,
    pub invert_clip: bool,
    pub insert_below_layer: bool,
    pub scale: u8,
    pub fill_color_rgb: Option<[u8; 3]>,
    pub blur: f32,
}

impl Default for ClipShapeConfig {
    fn default() -> Self {
        Self {
            direction: ClipShapeDirection::ClipToShape,
            invert_clip: false,
            insert_below_layer: true,
            scale: 1,
            fill_color_rgb: None,
            blur: 0.0,
        }
    }
}

struct ExtractedClip {
    scale: u8,
    drawing_cmds: String,
}

fn strip_outer_parens(s: &str) -> &str {
    let t = s.trim();
    t.strip_prefix('(')
        .and_then(|r| r.strip_suffix(')'))
        .map_or(t, str::trim)
}

#[inline]
fn scale_factor(scale: u8) -> f32 {
    f32::from(1u16 << u32::from(scale.saturating_sub(1).min(7)))
}

fn parse_clip_args(raw_args: &str, default_scale: u8) -> Option<ExtractedClip> {
    let inner = strip_outer_parens(raw_args);
    if inner.is_empty() {
        return None;
    }
    let target_scale = default_scale.clamp(1, 8);
    let factor = scale_factor(target_scale);

    // Check vector form: optional `scale, m ...` or direct `m ...`
    if let Some((scale_str, rest)) = inner.split_once(',') {
        let rest_trim = rest.trim();
        let first_char = rest_trim.as_bytes().first().copied().unwrap_or(0);
        if first_char.is_ascii_alphabetic()
            && let Ok(parsed_scale) = scale_str.trim().parse::<u8>()
        {
            return Some(ExtractedClip {
                scale: parsed_scale.clamp(1, 8),
                drawing_cmds: rest_trim.to_owned(),
            });
        }
    } else if inner
        .as_bytes()
        .first()
        .is_some_and(u8::is_ascii_alphabetic)
    {
        // Unscaled vector clips default to ASS drawing scale 1; scale up when exporting `\p<N>`.
        let drawing_cmds = if target_scale > 1 {
            transform_drawing_commands(inner, factor, 0.0, 0.0)
        } else {
            inner.to_owned()
        };
        return Some(ExtractedClip {
            scale: target_scale,
            drawing_cmds,
        });
    }

    // Rectangular form: `x1, y1, x2, y2`
    let mut nums = [0.0_f32; 4];
    let mut count = 0usize;
    let mut rem = inner;
    while count < 4 {
        let (val, rest) = parse_leading_f32(rem)?;
        nums[count] = val * factor;
        count += 1;
        rem = rest;
    }
    let mut path = String::with_capacity(48);
    path.push_str("m ");
    write_f32_compact(&mut path, nums[0]);
    path.push(' ');
    write_f32_compact(&mut path, nums[1]);
    path.push_str(" l ");
    write_f32_compact(&mut path, nums[2]);
    path.push(' ');
    write_f32_compact(&mut path, nums[1]);
    path.push(' ');
    write_f32_compact(&mut path, nums[2]);
    path.push(' ');
    write_f32_compact(&mut path, nums[3]);
    path.push(' ');
    write_f32_compact(&mut path, nums[0]);
    path.push(' ');
    write_f32_compact(&mut path, nums[3]);
    Some(ExtractedClip {
        scale: target_scale,
        drawing_cmds: path,
    })
}

fn find_last_clip(text: &str, default_scale: u8) -> Option<ExtractedClip> {
    let mut i = 0usize;
    let mut found = None;
    while i < text.len() {
        let Some(rel_open) = text[i..].find('{') else {
            break;
        };
        let brace_pos = i + rel_open;
        let (after, _) = scan_override_block(text, brace_pos + 1, |item| {
            if let RawOverrideItem::Tag { name, raw_args } = item
                && (name == "clip" || name == "iclip")
                && let Some(parsed) = parse_clip_args(raw_args, default_scale)
            {
                found = Some(parsed);
            }
        });
        i = after;
    }
    found
}

fn build_shape_text(clip: &ExtractedClip, cfg: &ClipShapeConfig) -> String {
    let mut out = String::with_capacity(clip.drawing_cmds.len() + 64);
    out.push_str("{\\an7\\pos(0,0)\\bord0\\shad0");
    if let Some(rgb) = cfg.fill_color_rgb {
        out.push_str("\\1c");
        write_ass_color_rgb(&mut out, rgb);
    }
    if cfg.blur > 0.0 {
        out.push_str("\\blur");
        write_f32_compact(&mut out, cfg.blur);
    }
    let _ = write!(out, "\\p{}}}{}", clip.scale.max(1), clip.drawing_cmds);
    out
}

fn transform_drawing_commands(cmds: &str, scale_mult: f32, dx: f32, dy: f32) -> String {
    let mut out = String::with_capacity(cmds.len() + 16);
    let mut rem = cmds.trim();
    let mut expecting_x = true;
    while !rem.is_empty() {
        rem = rem.trim_start();
        if rem.is_empty() {
            break;
        }
        let first = rem.as_bytes()[0];
        if first.is_ascii_alphabetic() {
            if !out.is_empty() {
                out.push(' ');
            }
            out.push(char::from(first));
            rem = &rem[1..];
            expecting_x = true;
            continue;
        }
        if let Some((num, rest)) = parse_leading_f32(rem) {
            let transformed = if expecting_x {
                num * scale_mult + dx
            } else {
                num * scale_mult + dy
            };
            expecting_x = !expecting_x;
            if !out.is_empty() {
                out.push(' ');
            }
            write_f32_compact(&mut out, transformed);
            rem = rest;
        } else {
            break;
        }
    }
    out
}

fn extract_drawing_shape(text: &str) -> Option<(u8, String)> {
    let mut pos_x = 0.0_f32;
    let mut pos_y = 0.0_f32;
    let mut has_pos_or_move = false;
    let mut active_scale: Option<u8> = None;
    let mut drawing_scale: Option<u8> = None;
    let mut body = String::new();
    let mut i = 0usize;
    let bytes = text.as_bytes();

    while i < bytes.len() {
        let Some(rel_open) = text[i..].find('{') else {
            if let Some(sc) = active_scale.filter(|&s| s > 0) {
                let tail = &text[i..];
                if !tail.trim().is_empty() {
                    drawing_scale.get_or_insert(sc);
                }
                body.push_str(tail);
            }
            break;
        };
        if let Some(sc) = active_scale.filter(|&s| s > 0) {
            let chunk = &text[i..i + rel_open];
            if !chunk.trim().is_empty() {
                drawing_scale.get_or_insert(sc);
            }
            body.push_str(chunk);
        }
        let brace_pos = i + rel_open;
        let (after, _) = scan_override_block(text, brace_pos + 1, |item| {
            if let RawOverrideItem::Tag { name, raw_args } = item {
                if !has_pos_or_move && (name == "pos" || name == "move") {
                    let inner = strip_outer_parens(raw_args);
                    if let Some((x, rest)) = parse_leading_f32(inner)
                        && let Some((y, _)) = parse_leading_f32(rest)
                    {
                        pos_x = x;
                        pos_y = y;
                        has_pos_or_move = true;
                    }
                } else if name == "p" {
                    let trimmed_p = raw_args.trim();
                    if trimmed_p.is_empty() {
                        active_scale = Some(0);
                    } else if let Ok(sc) = trimmed_p.parse::<i32>() {
                        active_scale = Some(if sc <= 0 {
                            0
                        } else {
                            u8::try_from(sc).unwrap_or(8).clamp(1, 8)
                        });
                    }
                }
            }
        });
        i = after;
    }

    let scale = drawing_scale.or(active_scale).filter(|&s| s > 0)?;
    let trimmed = body.trim();
    if trimmed.is_empty() {
        return None;
    }
    let factor = scale_factor(scale);
    let shifted = transform_drawing_commands(trimmed, 1.0, pos_x * factor, pos_y * factor);
    if shifted.is_empty() {
        None
    } else {
        Some((scale, shifted))
    }
}

fn format_clip_tag(scale: u8, cmds: &str, invert: bool) -> String {
    let tag_name = if invert { "\\iclip" } else { "\\clip" };
    if scale > 1 {
        format!("{tag_name}({scale},{cmds})")
    } else {
        format!("{tag_name}({cmds})")
    }
}

fn apply_clip_to_shape(
    sec: &ass_core::EventsSection,
    rows: &[usize],
    cfg: &ClipShapeConfig,
) -> Option<(EditCommand, usize)> {
    let mut cmds = Vec::new();
    let mut converted = 0usize;
    for &idx in rows.iter().rev() {
        let Some(ev) = sec.get_event(idx) else {
            continue;
        };
        let Some(clip) = find_last_clip(ev.text(), cfg.scale) else {
            continue;
        };
        let shape_text = build_shape_text(&clip, cfg);
        if cfg.insert_below_layer {
            let mut shape_ev = ev.clone_with_new_id();
            shape_ev.set_layer(ev.layer().saturating_sub(1));
            shape_ev.set_text(shape_text);
            let stripped = strip_matching_tags(ev.text(), |t| t == "clip" || t == "iclip");
            let mut updated = ev.clone();
            updated.set_text(stripped);
            cmds.push(EditCommand::ModifyEvent {
                index: idx,
                before: Box::new(ev.clone()),
                after: Box::new(updated),
            });
            cmds.push(EditCommand::InsertEvent {
                index: idx,
                event: shape_ev,
            });
        } else {
            let before = ev.text();
            let pfx_len = if before.as_bytes().starts_with(b"{=") {
                ass_core::extradata::event_extradata_prefix_len(before)
            } else {
                0
            };
            let after = if pfx_len > 0 {
                format!("{}{shape_text}", &before[..pfx_len])
            } else {
                shape_text
            };
            if after != before {
                cmds.push(EditCommand::ModifyEventText {
                    index: idx,
                    before: before.to_owned(),
                    after,
                });
            }
        }
        converted += 1;
    }
    (!cmds.is_empty()).then_some((EditCommand::Batch(cmds), converted))
}

fn apply_shape_to_clip(
    sec: &ass_core::EventsSection,
    rows: &[usize],
    cfg: &ClipShapeConfig,
) -> Option<(EditCommand, usize)> {
    let mut shape_rows: Vec<(usize, u8, String)> = Vec::new();
    let mut non_shape_rows = Vec::new();

    for &idx in rows {
        let Some(ev) = sec.get_event(idx) else {
            continue;
        };
        if let Some((scale, drawing_cmds)) = extract_drawing_shape(ev.text()) {
            shape_rows.push((idx, scale, drawing_cmds));
        } else {
            non_shape_rows.push(idx);
        }
    }

    if shape_rows.is_empty() {
        return None;
    }

    let mut cmds = Vec::new();
    if non_shape_rows.is_empty() {
        // When only drawing rows are selected, convert each row with its own drawing path.
        for (idx, scale, drawing_cmds) in shape_rows {
            let Some(ev) = sec.get_event(idx) else {
                continue;
            };
            let before = ev.text();
            let clip_tag = format_clip_tag(scale, &drawing_cmds, cfg.invert_clip);
            let pfx_len = if before.as_bytes().starts_with(b"{=") {
                ass_core::extradata::event_extradata_prefix_len(before)
            } else {
                0
            };
            let after = if pfx_len > 0 {
                format!("{}{{{clip_tag}}}", &before[..pfx_len])
            } else {
                format!("{{{clip_tag}}}")
            };
            if after != before {
                cmds.push(EditCommand::ModifyEventText {
                    index: idx,
                    before: before.to_owned(),
                    after,
                });
            }
        }
    } else {
        // Explicit donor drawing + non-drawing target rows: apply the first drawing's clip to targets.
        let (_, scale, ref drawing_cmds) = shape_rows[0];
        let clip_tag = format_clip_tag(scale, drawing_cmds, cfg.invert_clip);
        for idx in non_shape_rows {
            let Some(ev) = sec.get_event(idx) else {
                continue;
            };
            let before = ev.text();
            let cleaned = strip_matching_tags(before, |t| t == "clip" || t == "iclip");
            let after = inject_leading_tags(&cleaned, &clip_tag);
            if after != before {
                cmds.push(EditCommand::ModifyEventText {
                    index: idx,
                    before: before.to_owned(),
                    after,
                });
            }
        }
    }

    let count = cmds.len();
    (!cmds.is_empty()).then_some((EditCommand::Batch(cmds), count))
}

/// Converts `\clip`/`\iclip` <-> `\p<n>` ASS drawings across `selected_rows`, returning ONE atomic
/// [`EditCommand`] and processed line count.
pub fn apply_clip_shape(
    script: &ScriptFile,
    selected_rows: &[usize],
    cfg: &ClipShapeConfig,
) -> Result<Option<(EditCommand, usize)>, String> {
    if selected_rows.is_empty() {
        return Ok(None);
    }
    let Some(sec) = script.events_section() else {
        return Ok(None);
    };
    let rows = sorted_unique_valid_rows(script, selected_rows);
    if rows.is_empty() {
        return Ok(None);
    }
    match cfg.direction {
        ClipShapeDirection::ClipToShape => Ok(apply_clip_to_shape(sec, &rows, cfg)),
        ClipShapeDirection::ShapeToClip => Ok(apply_shape_to_clip(sec, &rows, cfg)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ass_core::{AssEvent, AssTime};

    #[test]
    fn converts_rect_clip_to_below_layer_shape_and_back() {
        let mut s = ScriptFile::new_default();
        let sec = s.ensure_events_section_mut();
        let mut ev = AssEvent::dialogue(
            AssTime::ZERO,
            AssTime::from_cs(200),
            r"{\clip(10,20,110,70)}Masked",
        );
        ev.set_layer(3);
        sec.push_event(ev);

        let cfg = ClipShapeConfig {
            direction: ClipShapeDirection::ClipToShape,
            insert_below_layer: true,
            ..ClipShapeConfig::default()
        };
        let (cmd, n) = apply_clip_shape(&s, &[0], &cfg).expect("ok").expect("edit");
        assert_eq!(n, 1);
        cmd.apply(&mut s).expect("apply");
        let sec = s.events_section().expect("sec");
        assert_eq!(sec.event_count(), 2);
        let shape_ev = sec.get_event(0).expect("shape");
        assert_eq!(shape_ev.layer(), 2);
        assert_eq!(
            shape_ev.text(),
            r"{\an7\pos(0,0)\bord0\shad0\p1}m 10 20 l 110 20 110 70 10 70"
        );
        assert_eq!(sec.get_event(1).expect("masked").text(), "Masked");

        // Now convert Shape + Masked back to inverted \iclip on Masked line (offset by \pos).
        let (cmd2, n2) = apply_clip_shape(
            &s,
            &[0, 1],
            &ClipShapeConfig {
                direction: ClipShapeDirection::ShapeToClip,
                invert_clip: true,
                ..ClipShapeConfig::default()
            },
        )
        .expect("ok")
        .expect("edit2");
        assert_eq!(n2, 1);
        cmd2.apply(&mut s).expect("apply2");
        assert_eq!(
            s.events_section()
                .expect("sec")
                .get_event(1)
                .expect("m")
                .text(),
            r"{\iclip(m 10 20 l 110 20 110 70 10 70)}Masked"
        );
    }

    #[test]
    fn shape_to_clip_honors_pos_offset() {
        let mut s = ScriptFile::new_default();
        s.ensure_events_section_mut().push_event(AssEvent::dialogue(
            AssTime::ZERO,
            AssTime::from_cs(100),
            r"{\pos(50,100)\p1}m 0 0 l 10 0 10 20",
        ));
        let (cmd, n) = apply_clip_shape(
            &s,
            &[0],
            &ClipShapeConfig {
                direction: ClipShapeDirection::ShapeToClip,
                ..ClipShapeConfig::default()
            },
        )
        .expect("ok")
        .expect("edit");
        assert_eq!(n, 1);
        cmd.apply(&mut s).expect("apply");
        assert_eq!(
            s.events_section()
                .expect("sec")
                .get_event(0)
                .expect("e0")
                .text(),
            r"{\clip(m 50 100 l 60 100 60 120)}"
        );
    }

    #[test]
    fn w14_shape_to_clip_handles_trailing_p0_reset() {
        let mut s = ScriptFile::new_default();
        let sec = s.ensure_events_section_mut();
        sec.push_event(AssEvent::dialogue(
            AssTime::ZERO,
            AssTime::from_cs(100),
            r"{\p1}m 0 0 l 10 0 10 20{\p0}",
        ));
        sec.push_event(AssEvent::dialogue(
            AssTime::ZERO,
            AssTime::from_cs(100),
            r"{\p1}{\p0}",
        ));
        let (cmd, n) = apply_clip_shape(
            &s,
            &[0],
            &ClipShapeConfig {
                direction: ClipShapeDirection::ShapeToClip,
                ..ClipShapeConfig::default()
            },
        )
        .expect("ok")
        .expect("edit");
        assert_eq!(n, 1);
        cmd.apply(&mut s).expect("apply");
        assert_eq!(
            s.events_section()
                .expect("sec")
                .get_event(0)
                .expect("e0")
                .text(),
            r"{\clip(m 0 0 l 10 0 10 20)}"
        );
        assert!(extract_drawing_shape(r"{\p1}{\p0}").is_none());
    }

    #[test]
    fn clip_shape_preserves_negative_layer_z_order() {
        let mut s = ScriptFile::new_default();
        let mut ev = AssEvent::dialogue(
            AssTime::ZERO,
            AssTime::from_cs(100),
            r"{\clip(0,0,10,10)}Hi",
        );
        ev.set_layer(-3);
        s.ensure_events_section_mut().push_event(ev);
        let cfg = ClipShapeConfig {
            direction: ClipShapeDirection::ClipToShape,
            insert_below_layer: true,
            ..ClipShapeConfig::default()
        };
        let (cmd, _) = apply_clip_shape(&s, &[0], &cfg).expect("ok").expect("edit");
        cmd.apply(&mut s).expect("apply");
        let sec = s.events_section().expect("sec");
        assert_eq!(sec.get_event(0).expect("shape").layer(), -4);
    }

    #[test]
    fn opus_45_in_place_clip_and_shape_conversions_preserve_extradata_prefix() {
        let mut s = ScriptFile::new_default();
        let sec = s.ensure_events_section_mut();
        sec.push_event(AssEvent::dialogue(
            AssTime::ZERO,
            AssTime::from_cs(100),
            r"{=9}{\clip(0,0,10,10)}Hi",
        ));
        let to_shape = ClipShapeConfig {
            direction: ClipShapeDirection::ClipToShape,
            insert_below_layer: false,
            ..ClipShapeConfig::default()
        };
        let (cmd1, _) = apply_clip_shape(&s, &[0], &to_shape)
            .expect("ok")
            .expect("edit");
        cmd1.apply(&mut s).expect("apply1");
        let mid_text = s.events().next().expect("e0").text().to_owned();
        assert!(
            mid_text.starts_with("{=9}"),
            "in-place ClipToShape lost prefix: {mid_text}"
        );

        let to_clip = ClipShapeConfig {
            direction: ClipShapeDirection::ShapeToClip,
            ..ClipShapeConfig::default()
        };
        let (cmd2, _) = apply_clip_shape(&s, &[0], &to_clip)
            .expect("ok")
            .expect("edit2");
        cmd2.apply(&mut s).expect("apply2");
        let end_text = s.events().next().expect("e0").text();
        assert!(
            end_text.starts_with("{=9}{\\clip("),
            "in-place ShapeToClip lost prefix: {end_text}"
        );
    }

    #[test]
    fn auto04_shape_to_clip_all_drawing_rows_convert_independently() {
        let mut s = ScriptFile::new_default();
        let sec = s.ensure_events_section_mut();
        sec.push_event(AssEvent::dialogue(
            AssTime::ZERO,
            AssTime::from_cs(100),
            r"{\p1}m 0 0 l 10 0 10 10",
        ));
        sec.push_event(AssEvent::dialogue(
            AssTime::ZERO,
            AssTime::from_cs(100),
            r"{\pos(20,30)\p2}m 0 0 l 40 0 40 20",
        ));

        let cfg = ClipShapeConfig {
            direction: ClipShapeDirection::ShapeToClip,
            ..ClipShapeConfig::default()
        };
        let (cmd, count) = apply_clip_shape(&s, &[0, 1], &cfg)
            .expect("ok")
            .expect("edit");
        assert_eq!(count, 2);
        cmd.apply(&mut s).expect("apply");
        let sec = s.events_section().expect("sec");
        assert_eq!(
            sec.get_event(0).expect("e0").text(),
            r"{\clip(m 0 0 l 10 0 10 10)}"
        );
        assert_eq!(
            sec.get_event(1).expect("e1").text(),
            r"{\clip(2,m 40 60 l 80 60 80 80)}"
        );

        // Explicit single donor + text target behavior remains intact.
        let mut mixed = ScriptFile::new_default();
        let msec = mixed.ensure_events_section_mut();
        msec.push_event(AssEvent::dialogue(
            AssTime::ZERO,
            AssTime::from_cs(100),
            r"{\p1}m 0 0 l 10 0 10 10",
        ));
        msec.push_event(AssEvent::dialogue(
            AssTime::ZERO,
            AssTime::from_cs(100),
            "Target",
        ));
        let (mcmd, mcount) = apply_clip_shape(&mixed, &[0, 1], &cfg)
            .expect("ok")
            .expect("mixed");
        assert_eq!(mcount, 1);
        mcmd.apply(&mut mixed).expect("apply mixed");
        let msec = mixed.events_section().expect("msec");
        assert_eq!(
            msec.get_event(0).expect("m0").text(),
            r"{\p1}m 0 0 l 10 0 10 10"
        );
        assert_eq!(
            msec.get_event(1).expect("m1").text(),
            r"{\clip(m 0 0 l 10 0 10 10)}Target"
        );
    }

    #[test]
    fn auto04_clip_to_shape_scales_rect_and_unscaled_vector_at_nondefault_p() {
        // Rectangular clip at \p2 (factor 2) and \p4 (factor 8).
        for (scale, expected) in [
            (
                2u8,
                r"{\an7\pos(0,0)\bord0\shad0\p2}m 20 40 l 220 40 220 140 20 140",
            ),
            (
                4u8,
                r"{\an7\pos(0,0)\bord0\shad0\p4}m 80 160 l 880 160 880 560 80 560",
            ),
        ] {
            let mut s = ScriptFile::new_default();
            s.ensure_events_section_mut().push_event(AssEvent::dialogue(
                AssTime::ZERO,
                AssTime::from_cs(100),
                r"{\clip(10,20,110,70)}Hi",
            ));
            let cfg = ClipShapeConfig {
                direction: ClipShapeDirection::ClipToShape,
                insert_below_layer: false,
                scale,
                ..ClipShapeConfig::default()
            };
            let (cmd, n) = apply_clip_shape(&s, &[0], &cfg).expect("ok").expect("edit");
            assert_eq!(n, 1);
            cmd.apply(&mut s).expect("apply");
            assert_eq!(
                s.events().next().expect("e0").text(),
                expected,
                "rect clip scale {scale}"
            );
        }

        // Unscaled vector clip (`\clip(m ...)`) has implicit ASS scale 1 -> must scale by 2^(p-1).
        let mut vec_s = ScriptFile::new_default();
        vec_s
            .ensure_events_section_mut()
            .push_event(AssEvent::dialogue(
                AssTime::ZERO,
                AssTime::from_cs(100),
                r"{\clip(m 10 20 l 110 20 110 70 10 70)}Hi",
            ));
        let (vcmd, _) = apply_clip_shape(
            &vec_s,
            &[0],
            &ClipShapeConfig {
                direction: ClipShapeDirection::ClipToShape,
                insert_below_layer: false,
                scale: 2,
                ..ClipShapeConfig::default()
            },
        )
        .expect("ok")
        .expect("vec");
        vcmd.apply(&mut vec_s).expect("apply vec");
        assert_eq!(
            vec_s.events().next().expect("v0").text(),
            r"{\an7\pos(0,0)\bord0\shad0\p2}m 20 40 l 220 40 220 140 20 140"
        );

        // Explicit-scale vector clip (`\clip(2,m ...)`) preserves its own subpixel coordinates.
        let mut exp_s = ScriptFile::new_default();
        exp_s
            .ensure_events_section_mut()
            .push_event(AssEvent::dialogue(
                AssTime::ZERO,
                AssTime::from_cs(100),
                r"{\clip(2,m 20 40 l 220 40 220 140 20 140)}Hi",
            ));
        let (ecmd, _) = apply_clip_shape(
            &exp_s,
            &[0],
            &ClipShapeConfig {
                direction: ClipShapeDirection::ClipToShape,
                insert_below_layer: false,
                scale: 1,
                ..ClipShapeConfig::default()
            },
        )
        .expect("ok")
        .expect("exp");
        ecmd.apply(&mut exp_s).expect("apply exp");
        assert_eq!(
            exp_s.events().next().expect("ex0").text(),
            r"{\an7\pos(0,0)\bord0\shad0\p2}m 20 40 l 220 40 220 140 20 140"
        );
    }
}
