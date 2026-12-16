#![forbid(unsafe_code)]

use ass_core::{AssEvent, AssTime, ScriptFile};
use subtitle_formats::microdvd::write_microdvd;

fn single_line_script(start_cs: u32, end_cs: u32, text: &str) -> ScriptFile {
    let mut script = ScriptFile::new_default();
    script
        .ensure_events_section_mut()
        .push_event(AssEvent::dialogue(
            AssTime::from_cs(start_cs),
            AssTime::from_cs(end_cs),
            text.to_owned(),
        ));
    script
}

#[test]
fn ass09_exact_cfr_boundaries_do_not_round_away_from_zero() {
    // 25 fps => 40 ms/frame. [80 ms, 120 ms) spans frame 2 only (`2.0..3.0`), so inclusive
    // MicroDVD end frame must be `2` (`{2}{2}`), not `3` from `.5` rounding away from zero.
    let single_frame = single_line_script(8, 12, "Frame 2");
    let out_25 = write_microdvd(&single_frame, 25.0).expect("write 25 fps single frame");
    assert!(
        out_25.contains("{2}{2}Frame 2\n"),
        "exact CFR end 120ms @ 25fps must map to frame 2: {out_25}"
    );

    // Frame 0 only: [0 ms, 40 ms) @ 25 fps -> `{0}{0}`.
    let frame_zero = single_line_script(0, 4, "Frame 0");
    let out_zero = write_microdvd(&frame_zero, 25.0).expect("write 25 fps frame 0");
    assert!(
        out_zero.contains("{0}{0}Frame 0\n"),
        "exact CFR end 40ms @ 25fps must map to frame 0: {out_zero}"
    );

    // Exact 1-hour boundary at 24 fps: [1:00:00.00, 1:00:01.00) = 24 frames (`86400..=86423`).
    let one_hour_24 = single_line_script(360_000, 360_100, "One second");
    let out_24 = write_microdvd(&one_hour_24, 24.0).expect("write 24 fps 1-hour boundary");
    assert!(
        out_24.contains("{86400}{86423}One second\n"),
        "exact 1h boundary at 24 fps must span 24 inclusive frames {{86400}}{{86423}}: {out_24}"
    );
}

#[test]
fn ass09_vfr_midpoint_timestamps_preserve_target_end_frame() {
    // VFR export (`export.rs`) places ASS end at `frame + 0.5` (`140 ms` for frame 3 @ 25 fps),
    // which must continue mapping cleanly to inclusive frame `3` (`{2}{3}`).
    let vfr_mid_25 = single_line_script(8, 14, "VFR frame 3");
    let out_vfr = write_microdvd(&vfr_mid_25, 25.0).expect("write VFR midpoint 25 fps");
    assert!(
        out_vfr.contains("{2}{3}VFR frame 3\n"),
        "VFR midpoint 140ms @ 25fps must export {{2}}{{3}}: {out_vfr}"
    );

    // Frame 86424 midpoint @ 24 fps (`86424.5 * 1000 / 24 = 3601020 ms` = `360102 cs`).
    let mid_24 = single_line_script(360_000, 360_102, "Midpoint frame 86424");
    let out_mid_24 = write_microdvd(&mid_24, 24.0).expect("write midpoint 24 fps");
    assert!(
        out_mid_24.contains("{86400}{86424}Midpoint frame 86424\n"),
        "midpoint 1:00:01.02 @ 24fps must export {{86400}}{{86424}}: {out_mid_24}"
    );

    let zero_dur = single_line_script(4, 4, "Zero");
    let out_zero = write_microdvd(&zero_dur, 25.0).expect("write zero duration");
    assert!(out_zero.contains("{1}{1}Zero\n"), "{out_zero}");
}
