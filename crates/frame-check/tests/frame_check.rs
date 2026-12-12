//! Frame-accuracy self-check on generated clips (no binaries committed): a synthetic CFR 23.976
//! timestamp table, a VFR table, and real Matroska files with raw video muxed in-process and
//! decoded through FFMS2.

#![allow(
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss,
    clippy::cast_possible_truncation
)]

use ass_core::parse_ass;
use frame_check::{FrameCheckError, Verdict, check_files, check_script, timecodes_from_pts};
use keyframes::{TimeType, Timecodes};
use std::fmt::Write as _;

const HEADER: &str = "[Script Info]\nScriptType: v4.00+\nPlayResX: 64\nPlayResY: 48\n\n[V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\nStyle: Default,Arial,20,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,1,0,5,2,2,2,1\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n";

fn cfr_pts(n: usize) -> Vec<i64> {
    // 24000/1001 fps, millisecond-rounded like a Matroska/MP4 demuxer reports it.
    (0..n as i64)
        .map(|i| (i * 1_001_000 + 12_000) / 24_000)
        .collect()
}

fn vfr_pts() -> Vec<i64> {
    // 24 fps, then a 10 fps stretch, then 30 fps.
    let mut t = 0i64;
    let mut v = Vec::new();
    for step in [(60, 41), (30, 100), (90, 33)] {
        for _ in 0..step.0 {
            v.push(t);
            t += step.1;
        }
    }
    v
}

/// Builds a script whose event times come from our own frame<->time conversion.
fn script_for(tc: &Timecodes, ranges: &[(u32, u32)]) -> String {
    let mut s = HEADER.to_owned();
    for &(a, b) in ranges {
        let st = ass_core::AssTime::from_cs(tc.frame_to_time_cs(a, TimeType::Start));
        let en = ass_core::AssTime::from_cs(tc.frame_to_time_cs(b, TimeType::End));
        let _ = writeln!(
            s,
            "Dialogue: 0,{},{},Default,,0,0,0,,SIGN {a}-{b}",
            st.to_ass_string(),
            en.to_ass_string()
        );
    }
    s
}

const RANGES: &[(u32, u32)] = &[
    (0, 5),
    (10, 10),
    (11, 40),
    (41, 41),
    (59, 61),
    (100, 140),
    (150, 179),
];

#[test]
fn cfr_23976_is_frame_accurate() {
    let pts = cfr_pts(240);
    let tc = timecodes_from_pts(&pts).unwrap();
    let script = parse_ass(&script_for(&tc, RANGES)).value;
    let report = check_script(&script, &pts, &tc, 64, 48).unwrap();
    assert!(report.is_clean(), "{}", report.summary(20));
    assert_eq!(
        report.count(|v| *v == Verdict::Ok),
        RANGES.len(),
        "{}",
        report.summary(20)
    );
}

#[test]
fn vfr_is_frame_accurate() {
    let pts = vfr_pts();
    let tc = timecodes_from_pts(&pts).unwrap();
    let script = parse_ass(&script_for(&tc, RANGES)).value;
    let report = check_script(&script, &pts, &tc, 64, 48).unwrap();
    assert!(report.is_clean(), "{}", report.summary(20));
    assert_eq!(
        report.count(|v| *v == Verdict::Ok),
        RANGES.len(),
        "{}",
        report.summary(20)
    );
}

#[test]
fn wrong_timing_model_is_detected() {
    // Events computed for exact 24 fps but video is 23.976: libass disagrees at the boundaries.
    let pts = cfr_pts(3000);
    let wrong = Timecodes::from_cfr(24, 1).unwrap();
    let script = parse_ass(&script_for(&wrong, &[(2000, 2100), (2500, 2600)])).value;
    let tc = timecodes_from_pts(&pts).unwrap();
    // Check against the *wrong* model's expectation: build with the true model but shifted events.
    let report = check_script(&script, &pts, &tc, 64, 48).unwrap();
    // The true model computes its own expectation from the event times, so it still agrees with
    // libass; a broken model (24 fps table) must not.
    assert!(report.is_clean(), "{}", report.summary(20));
    let pts24: Vec<i64> = (0..3000).map(|i| i * 1000 / 24).collect();
    let bad = check_script(&script, &pts, &timecodes_from_pts(&pts24).unwrap(), 64, 48).unwrap();
    assert!(
        !bad.is_clean(),
        "a wrong timing model must be reported:\n{}",
        bad.summary(20)
    );
}

#[test]
fn degenerate_inputs_are_errors_not_empty_success() {
    let pts = cfr_pts(10);
    let tc = timecodes_from_pts(&pts).unwrap();
    let script = parse_ass(HEADER).value;
    assert!(matches!(
        check_script(&script, &pts, &tc, 64, 48),
        Err(FrameCheckError::NoEvents)
    ));
    assert!(matches!(
        timecodes_from_pts(&[]),
        Err(FrameCheckError::NoFrames)
    ));
}

#[test]
fn events_before_nonzero_first_pts_are_zero_frames() {
    let pts = vec![100, 142, 183, 225];
    let tc = timecodes_from_pts(&pts).unwrap();
    let mut s = HEADER.to_owned();
    s.push_str("Dialogue: 0,0:00:00.00,0:00:00.05,Default,,0,0,0,,EARLY\n");
    s.push_str("Dialogue: 0,0:00:00.00,0:00:00.10,Default,,0,0,0,,AT_START\n");
    let script = parse_ass(&s).value;
    let report = check_script(&script, &pts, &tc, 64, 48).unwrap();
    assert!(report.is_clean(), "{}", report.summary(20));
    assert_eq!(report.count(|v| *v == Verdict::ZeroFrames), 2);
}

// ---------- minimal in-process Matroska muxer (raw BGR24 video) ----------

fn vint(v: u64) -> Vec<u8> {
    for len in 1..=8usize {
        if v < (1u64 << (7 * len)) - 1 {
            let mut out = vec![0u8; len];
            let marked = v | (1u64 << (7 * len));
            for (i, b) in out.iter_mut().enumerate() {
                *b = ((marked >> (8 * (len - 1 - i))) & 0xFF) as u8;
            }
            return out;
        }
    }
    unreachable!()
}

fn id_bytes(id: u32) -> Vec<u8> {
    let b = id.to_be_bytes();
    let skip = b.iter().position(|&x| x != 0).unwrap_or(3);
    b[skip..].to_vec()
}

fn elem(id: u32, payload: &[u8]) -> Vec<u8> {
    let mut out = id_bytes(id);
    out.extend(vint(payload.len() as u64));
    out.extend_from_slice(payload);
    out
}

fn uint(id: u32, v: u64) -> Vec<u8> {
    let bytes = v.to_be_bytes();
    let skip = bytes.iter().position(|&x| x != 0).unwrap_or(7);
    elem(id, &bytes[skip..])
}

fn build_mkv(pts: &[i64], w: u32, h: u32) -> Vec<u8> {
    let ebml = elem(
        0x1A45_DFA3,
        &[
            uint(0x4286, 1),
            uint(0x42F7, 1),
            uint(0x42F2, 4),
            uint(0x42F3, 8),
            elem(0x4282, b"matroska"),
            uint(0x4287, 4),
            uint(0x4285, 2),
        ]
        .concat(),
    );
    let mut bih = Vec::new();
    bih.extend(40u32.to_le_bytes());
    bih.extend(w.to_le_bytes());
    bih.extend((h as i32).to_le_bytes());
    bih.extend(1u16.to_le_bytes());
    bih.extend(24u16.to_le_bytes());
    bih.extend(0u32.to_le_bytes()); // BI_RGB
    bih.extend((w * h * 3).to_le_bytes());
    bih.extend([0u8; 16]);
    let video = elem(
        0xE0,
        &[uint(0xB0, u64::from(w)), uint(0xBA, u64::from(h))].concat(),
    );
    let track = elem(
        0xAE,
        &[
            uint(0xD7, 1),
            uint(0x73C5, 1),
            uint(0x83, 1),
            elem(0x86, b"V_MS/VFW/FOURCC"),
            elem(0x63A2, &bih),
            video,
        ]
        .concat(),
    );
    let info = elem(0x1549_A966, &uint(0x2A_D7B1, 1_000_000));
    let tracks = elem(0x1654_AE6B, &track);
    let frame = vec![0x40u8; (w * h * 3) as usize];
    let mut clusters = Vec::new();
    for &t in pts {
        let mut block = vint(1);
        block.extend(0i16.to_be_bytes());
        block.push(0x80); // keyframe
        block.extend_from_slice(&frame);
        clusters.extend(elem(
            0x1F43_B675,
            &[uint(0xE7, t as u64), elem(0xA3, &block)].concat(),
        ));
    }
    let segment = elem(0x1853_8067, &[info, tracks, clusters].concat());
    [ebml, segment].concat()
}

fn write_clip(name: &str, pts: &[i64]) -> std::path::PathBuf {
    // One directory per clip: tests run in parallel and each removes its own
    // directory when done, so a shared directory raced (NotFound on write).
    let dir = std::env::temp_dir().join(format!("frame_check_{}_{name}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join(name);
    std::fs::write(&path, build_mkv(pts, 64, 48)).unwrap();
    path
}

fn real_clip_check(name: &str, pts: &[i64]) {
    let video = write_clip(name, pts);
    let tc = timecodes_from_pts(pts).unwrap();
    let ass = video.with_extension("ass");
    std::fs::write(&ass, script_for(&tc, RANGES)).unwrap();
    let report = check_files(&video, &ass).unwrap();
    assert_eq!(report.frames, pts.len());
    assert!(report.is_clean(), "{}", report.summary(20));
    assert_eq!(
        report.count(|v| *v == Verdict::Ok),
        RANGES.len(),
        "{}",
        report.summary(20)
    );
    let _ = std::fs::remove_dir_all(video.parent().unwrap());
}

#[test]
fn generated_cfr_mkv_through_ffms2() {
    real_clip_check("cfr.mkv", &cfr_pts(240));
}

#[test]
fn generated_vfr_mkv_through_ffms2() {
    real_clip_check("vfr.mkv", &vfr_pts());
}

#[test]
fn w14_p1_custom_events_format_is_normalized_for_standard_dialogue_lines() {
    let custom_ass = "\
[Script Info]
ScriptType: v4.00+
PlayResX: 320
PlayResY: 180

[V4+ Styles]
Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding
Style: Default,Segoe UI,36,&H00FFFFFF,&H000000FF,&H00000000,&H80000000,0,0,0,0,100,100,0,0,1,1,0,2,10,10,10,1

[Events]
Format: Start, End, Style, Text
Dialogue: 0:00:00.10,0:00:00.50,Default,Visible Line
";
    let (outcome, _) = ass_core::parse_ass_bytes(custom_ass.as_bytes());
    let pts_ms: Vec<i64> = (0..30).map(|i| i * 40).collect();
    let tc = Timecodes::from_vfr_ms(pts_ms.clone()).unwrap();
    let report = check_script(&outcome.value, &pts_ms, &tc, 320, 180).unwrap();
    assert_eq!(report.results.len(), 1);
    assert_eq!(
        report.results[0].verdict,
        Verdict::Ok,
        "custom [Events] Format order must not cause false ZeroFrames/NoBitmap/Mismatch"
    );
}

#[test]
fn w14_boundary_shifted_event_reports_mismatch_not_no_bitmap() {
    // 24fps reference timecodes, while frame 1 PTS is early (35ms) and event spans 40ms..85ms
    // (`first = 1, last = 1`): `!on_first && !on_last` YET `after_last = true` at frame 2 (83ms).
    let pts = [0i64, 35, 83, 130, 167];
    let tc = timecodes_from_pts(&[0i64, 42, 83, 125, 167]).expect("tc");
    let raw = format!("{HEADER}Dialogue: 0,0:00:00.04,0:00:00.09,Default,,0,0,0,,Shifted\n");
    let script = parse_ass(&raw).value;
    let report = check_script(&script, &pts, &tc, 64, 48).expect("check");
    assert_eq!(report.results.len(), 1);
    assert!(
        matches!(report.results[0].verdict, Verdict::Mismatch(_)),
        "1-frame boundary shift must report Mismatch, got {:?}",
        report.results[0].verdict
    );
}

#[test]
fn opus_39_faded_and_moved_lines_do_not_report_false_missing_on_first_or_last() {
    let pts = cfr_pts(100);
    let tc = timecodes_from_pts(&pts).unwrap();
    let raw = format!(
        "{HEADER}Dialogue: 0,0:00:00.00,0:00:03.00,Default,,0,0,0,,{{\\fad(200,200)}}Hello\n\
         Dialogue: 0,0:00:00.50,0:00:02.00,Default,,0,0,0,,{{\\alpha&HFF&}}Hidden\n"
    );
    let script = parse_ass(&raw).value;
    let report = check_script(&script, &pts, &tc, 64, 48).expect("check");
    assert_eq!(report.results.len(), 2);
    assert_eq!(
        report.results[0].verdict,
        Verdict::Ok,
        "fade starting at 0:00:00.00 must verify boundaries cleanly: {:?}",
        report.results[0]
    );
    assert_eq!(
        report.results[1].verdict,
        Verdict::NoBitmap,
        "fully transparent line must still report NoBitmap: {:?}",
        report.results[1]
    );
}

#[test]
fn w19_t22_one_frame_transparent_fade_reports_no_bitmap() {
    let pts = cfr_pts(10);
    let tc = timecodes_from_pts(&pts).unwrap();
    // 1-frame event [0..40ms] spans ONLY frame 0 (pts=0ms). `\fad(40,0)` is alpha=255 at 0ms
    // (fully transparent on frame 0), while a synthetic mid_ms=20ms between frames 0 and 1
    // would falsely render a 50%-opaque bitmap.
    // 2-frame event [0..50ms] spans ONLY frames 0 (0ms) and 1 (42ms); `\t` is visible only
    // between frames (15..30ms) and fully transparent at both actual frame PTS values.
    let raw = format!(
        "{HEADER}\
         Dialogue: 0,0:00:00.00,0:00:00.04,Default,,0,0,0,,{{\\fad(40,0)}}Ghost\n\
         Dialogue: 0,0:00:00.00,0:00:00.05,Default,,0,0,0,,{{\\alpha&HFF&\\t(10,15,\\alpha&H00&)\\t(30,35,\\alpha&HFF&)}}Blink\n"
    );
    let script = parse_ass(&raw).value;
    let report = check_script(&script, &pts, &tc, 64, 48).expect("check");
    assert_eq!(report.results.len(), 2);
    assert_eq!(
        report.results[0].verdict,
        Verdict::NoBitmap,
        "1-frame fade transparent at its only frame PTS must report NoBitmap: {:?}",
        report.results[0]
    );
    assert_eq!(
        report.results[1].verdict,
        Verdict::NoBitmap,
        "2-frame event transparent at both frame PTS values must report NoBitmap: {:?}",
        report.results[1]
    );
}

#[test]
fn w19_t22_zero_fontsize_or_rotated_style_probe_verifies_without_false_mismatch() {
    let pts = cfr_pts(80);
    let tc = timecodes_from_pts(&pts).unwrap();
    let raw = "\
[Script Info]
ScriptType: v4.00+
PlayResX: 320
PlayResY: 180

[V4+ Styles]
Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding
Style: ZeroSize,Arial,0,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,1,0,5,2,2,2,1
Style: RotatedZero,Arial,0,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,0,0,5000,90,1,1,0,5,2,2,2,1

[Events]
Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text
Dialogue: 0,0:00:00.00,0:00:02.00,ZeroSize,,0,0,0,,{\\fad(200,200)\\fs28}Visible
Dialogue: 0,0:00:00.00,0:00:02.00,RotatedZero,,0,0,0,,{\\fad(200,200)\\fs28\\fscx100\\fscy100\\frz0\\fsp0}Visible
";
    let script = parse_ass(raw).value;
    let report = check_script(&script, &pts, &tc, 320, 180).expect("check");
    assert_eq!(report.results.len(), 2);
    assert_eq!(
        report.results[0].verdict,
        Verdict::Ok,
        "Fontsize: 0 style with \\fs override + \\fad must not report false MissingOnFirst: {:?}",
        report.results[0]
    );
    assert_eq!(
        report.results[1].verdict,
        Verdict::Ok,
        "Zero-scale/rotated/spaced style with overrides + \\fad must verify Ok: {:?}",
        report.results[1]
    );
}
