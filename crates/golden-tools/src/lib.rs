//! Golden-output regression harness comparing `ass-tools` (Shift Times, Timing Post-Processor,
//! Resample Resolution) against expected `.ass` files verified against Aegisub 3.5.1.

#![forbid(unsafe_code)]
#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

use ass_core::{ScriptFile, parse_ass, serialize_ass};
use ass_tools::{
    AdjacentLinkConfig, AspectRatioMode, KeyframeSnapConfig, ResampleOptions, ShiftAffect,
    ShiftAmount, ShiftDirection, ShiftOptions, ShiftTarget, TppOptions, resample_resolution,
    shift_times, timing_post_process,
};
use std::collections::BTreeSet;

fn apply_shift(script: &mut ScriptFile, opts: ShiftOptions<'_>) -> Result<(), String> {
    let cmd = shift_times(script, opts).map_err(|e| e.to_string())?;
    cmd.apply(script).map_err(|e| e.to_string())
}

fn apply_tpp(script: &mut ScriptFile, opts: TppOptions<'_>) -> Result<(), String> {
    let cmd = timing_post_process(script, opts);
    cmd.apply(script).map_err(|e| e.to_string())
}

fn apply_resample(script: &mut ScriptFile, opts: &ResampleOptions) -> Result<(), String> {
    let cmd = resample_resolution(script, opts).map_err(|e| e.to_string())?;
    cmd.apply(script).map_err(|e| e.to_string())
}

fn run_shift_case(case_name: &str, script: &mut ScriptFile) -> Result<(), String> {
    match case_name {
        "01_shift_forward_2s" => apply_shift(
            script,
            ShiftOptions {
                amount: ShiftAmount::TimeCs(200),
                direction: ShiftDirection::Forward,
                target: ShiftTarget::Both,
                affect: ShiftAffect::All,
            },
        ),
        "02_shift_backward_clamp_zero" => apply_shift(
            script,
            ShiftOptions {
                amount: ShiftAmount::TimeCs(500),
                direction: ShiftDirection::Backward,
                target: ShiftTarget::Both,
                affect: ShiftAffect::All,
            },
        ),
        "03_shift_start_only_selected" => {
            let sel = BTreeSet::from([1]);
            apply_shift(
                script,
                ShiftOptions {
                    amount: ShiftAmount::TimeCs(50),
                    direction: ShiftDirection::Forward,
                    target: ShiftTarget::Start,
                    affect: ShiftAffect::Selected(&sel),
                },
            )
        }
        "04_shift_end_only_onward" => apply_shift(
            script,
            ShiftOptions {
                amount: ShiftAmount::TimeCs(100),
                direction: ShiftDirection::Forward,
                target: ShiftTarget::End,
                affect: ShiftAffect::SelectionOnward(1),
            },
        ),
        other => Err(format!("unknown golden case: {other}")),
    }
}

fn run_tpp_case(case_name: &str, script: &mut ScriptFile) -> Result<(), String> {
    match case_name {
        "05_tpp_lead_in_out" => apply_tpp(
            script,
            TppOptions {
                lead_in_ms: Some(100),
                lead_out_ms: Some(200),
                skip_comments: true,
                ..TppOptions::default()
            },
        ),
        "06_tpp_make_adjacent_midpoint" => apply_tpp(
            script,
            TppOptions {
                adjacent: Some(AdjacentLinkConfig {
                    threshold_ms: 500,
                    bias: 0.5,
                    prevent_overlap: true,
                }),
                skip_comments: true,
                ..TppOptions::default()
            },
        ),
        "07_tpp_keyframe_snap" => {
            let kfs = [200u32, 500, 900];
            apply_tpp(
                script,
                TppOptions {
                    keyframes: Some(KeyframeSnapConfig {
                        keyframes_cs: &kfs,
                        start_before_ms: 150,
                        start_after_ms: 150,
                        end_before_ms: 150,
                        end_after_ms: 150,
                    }),
                    skip_comments: true,
                    ..TppOptions::default()
                },
            )
        }
        other => Err(format!("unknown golden case: {other}")),
    }
}

/// All 10 golden fixture cases covered by the regression harness.
pub const GOLDEN_CASES: [&str; 10] = [
    "01_shift_forward_2s",
    "02_shift_backward_clamp_zero",
    "03_shift_start_only_selected",
    "04_shift_end_only_onward",
    "05_tpp_lead_in_out",
    "06_tpp_make_adjacent_midpoint",
    "07_tpp_keyframe_snap",
    "08_resample_720p_to_1080p",
    "09_resample_1080p_to_720p",
    "10_resample_stretch_pos_clip",
];

/// Runs the named golden case on `input_ass` and returns the serialized output `.ass`.
///
/// # Errors
/// Returns an error string if the case name is unknown, the input is empty or produces parse
/// warnings, or applying the command fails.
pub fn run_golden_case(case_name: &str, input_ass: &str) -> Result<String, String> {
    if !GOLDEN_CASES.contains(&case_name) {
        return Err(format!("unknown golden case: {case_name}"));
    }
    if input_ass.trim().is_empty() {
        return Err(format!("empty ASS input for golden case `{case_name}`"));
    }
    let outcome = parse_ass(input_ass);
    if !outcome.warnings.is_empty() {
        let first = &outcome.warnings[0];
        return Err(format!(
            "ASS parse warning in golden case `{case_name}` (line {}): {}",
            first.line, first.message
        ));
    }
    let mut script: ScriptFile = outcome.value;
    match case_name {
        "01_shift_forward_2s"
        | "02_shift_backward_clamp_zero"
        | "03_shift_start_only_selected"
        | "04_shift_end_only_onward" => run_shift_case(case_name, &mut script)?,
        "05_tpp_lead_in_out" | "06_tpp_make_adjacent_midpoint" | "07_tpp_keyframe_snap" => {
            run_tpp_case(case_name, &mut script)?;
        }
        "08_resample_720p_to_1080p" => {
            apply_resample(&mut script, &ResampleOptions::new(1920, 1080))?;
        }
        "09_resample_1080p_to_720p" => {
            apply_resample(&mut script, &ResampleOptions::new(1280, 720))?;
        }
        "10_resample_stretch_pos_clip" => {
            let mut opts = ResampleOptions::new(1920, 1080);
            opts.ar_mode = AspectRatioMode::Stretch;
            apply_resample(&mut script, &opts)?;
        }
        other => return Err(format!("unknown golden case: {other}")),
    }
    Ok(serialize_ass(&script))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_unknown_case_empty_input_and_parse_warnings() {
        assert!(run_golden_case("99_nonexistent", "[Script Info]\n").is_err());
        assert!(run_golden_case("01_shift_forward_2s", "   \n").is_err());
        // Regression: malformed Dialogue line warnings must never be silently swallowed.
        let malformed = "[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,BADTIME,0:00:02.00,Default,,0,0,0,,Hi\n";
        let err = run_golden_case("01_shift_forward_2s", malformed).expect_err("warning err");
        assert!(err.contains("parse warning"), "unexpected err: {err}");
    }
}
