//! Integration & kittest verification for P8 (`owner-trial-3.patch`).

use app_core::EditorApp;

struct FakeClock;
impl playback::Clock for FakeClock {
    fn now_ns(&self) -> u64 {
        0
    }
}
use ass_core::{AssEvent, AssTime, ScriptFile};
use egui_kittest::Harness;
use keyframes::{KeyframeFormat, parse_keyframes};
use spellcheck::{SpellChecker, SpellLanguage, is_valid_vietnamese_syllable};
use ui_editbox::{apply_time_overwrite_edit, effective_biu_flags_at};
use ui_grid::GridColumn;
use ui_video::parse_video_seek_input;

fn sample_script() -> ScriptFile {
    let mut s = ScriptFile::new_default();
    let sec = s.ensure_events_section_mut();
    sec.insert_event(
        0,
        AssEvent::dialogue(
            AssTime::from_cs(0),
            AssTime::from_cs(200),
            "Trò Nagi... Naozumi...",
        ),
    );
    sec.insert_event(
        1,
        AssEvent::dialogue(
            AssTime::from_cs(200),
            AssTime::from_cs(4500),
            "Long line for zoom preservation test.",
        ),
    );
    s
}

#[test]
fn p8_1_spellcheck_ignores_capitalized_foreign_names_and_script_names() {
    assert!(!is_valid_vietnamese_syllable("Naozumi"));
    assert!(!is_valid_vietnamese_syllable("Nagi"));
    assert!(is_valid_vietnamese_syllable("Trò"));
    assert!(is_valid_vietnamese_syllable("Hòa"));

    let mut sc = SpellChecker::with_bundled();
    assert_eq!(sc.check_line("Naozumi...", &SpellLanguage::Vi, 5).len(), 0);
    assert_eq!(
        sc.check_line("Trò Nagi...", &SpellLanguage::Auto, 5).len(),
        0
    );
    sc.add_script_name("kurosaka");
    assert_eq!(
        sc.check_line("Chào kurosaka nhé.", &SpellLanguage::Vi, 5)
            .len(),
        0
    );
}

#[test]
fn p8_2_keyframes_aegisub_fps0_x264_xvid_load_and_close() {
    let aeg = "# keyframe format v1\nfps 0\n0\n24\n72\n144\n";
    let (kfs, fmt) = parse_keyframes(aeg).expect("parse aegisub v1 fps 0");
    assert_eq!(fmt, KeyframeFormat::AegisubV1);
    assert_eq!(kfs, vec![0, 24, 72, 144]);

    let xvid = "# XviD 2pass stat file\ni 2 0 0 0 100 100\np 4 0 0 0 50 50\ni 2 0 0 0 100 100\n";
    let (xkfs, xfmt) = parse_keyframes(xvid).expect("parse xvid");
    assert_eq!(xfmt, KeyframeFormat::XvidPassLog);
    assert_eq!(xkfs, vec![0, 2]);

    let x264 = "#options: 1280x720\nin:0 out:0 type:I\nin:1 out:1 type:P\nin:25 out:25 type:I\n";
    let (hkfs, hfmt) = parse_keyframes(x264).expect("parse x264");
    assert_eq!(hfmt, KeyframeFormat::X264Stats);
    assert_eq!(hkfs, vec![0, 25]);

    let tmp_dir = std::env::temp_dir().join("hlouis_p8_kf_test");
    let _ = std::fs::create_dir_all(&tmp_dir);
    let kf_path = tmp_dir.join("test_kf.txt");
    std::fs::write(&kf_path, aeg).expect("write kf");

    let mut app = EditorApp::new(sample_script());
    let loaded = app
        .shell
        .open_keyframes_from_path(&kf_path)
        .expect("open keyframes");
    assert_eq!(loaded, 4);
    assert_eq!(app.shell.audio_markers.keyframes_ms.len(), 4);
    if let Some(pb) = app.shell.playback.as_ref() {
        assert_eq!(pb.keyframes(), &[0, 24, 72, 144]);
    }
    app.shell.close_keyframes();
    assert_eq!(app.shell.loaded_keyframes.len(), 0);
    assert_eq!(app.shell.audio_markers.keyframes_ms.len(), 0);
    let _ = std::fs::remove_dir_all(&tmp_dir);
}

#[test]
fn p8_4_audio_horizontal_zoom_preserved_across_line_changes() {
    let mut app = EditorApp::new(sample_script());
    let clock = FakeClock;
    app.shell.audio.viewport.ms_per_px = 4.0;
    app.shell.audio.h_zoom = 3.0;

    let mut harness = Harness::builder()
        .with_accessibility_check(false)
        .with_size(egui::vec2(1280.0, 760.0))
        .build_ui(|ui| {
            app.show(ui, &clock);
        });
    harness.step();
    drop(harness);

    // Move to the very long line 1 (43 seconds): zoom must remain 4.0 ms/px.
    app.shell.doc.set_selection(Some(1), &[1]);
    let mut harness = Harness::builder()
        .with_accessibility_check(false)
        .with_size(egui::vec2(1280.0, 760.0))
        .build_ui(|ui| {
            app.show(ui, &clock);
        });
    harness.step();
    drop(harness);

    assert!(
        (app.shell.audio.viewport.ms_per_px - 4.0).abs() < 1e-6,
        "expected ms_per_px to stay 4.0, got {}",
        app.shell.audio.viewport.ms_per_px
    );
}

#[test]
fn p8_9_time_box_overwrite_mode_and_10_biu_flags() {
    // Typing '5' at index 5 of "0:00:20.90" (simulated as egui inserting '5' -> "0:00:520.90")
    // must overwrite '2' -> "0:00:50.90" and advance cursor to index 6.
    let mut buf = "0:00:520.90".to_owned();
    let next = apply_time_overwrite_edit("0:00:20.90", &mut buf);
    assert_eq!(buf, "0:00:50.90");
    assert_eq!(next, Some(6));

    // Typing '7' at index 6 ("0:00:50.90" -> "0:00:570.90") overwrites '0' -> "0:00:57.90"
    // and skips '.' to index 8.
    let mut buf2 = "0:00:570.90".to_owned();
    let next2 = apply_time_overwrite_edit("0:00:50.90", &mut buf2);
    assert_eq!(buf2, "0:00:57.90");
    assert_eq!(next2, Some(8));

    // B/I/U/S effective flags at caret.
    let script = sample_script();
    assert_eq!(
        effective_biu_flags_at(r"{\b1\i1}Hello", "Default", &script, 10),
        [true, true, false, false]
    );
    assert_eq!(
        effective_biu_flags_at(r"{\b1\i1}Hello{\b0}", "Default", &script, 18),
        [false, true, false, false]
    );
}

#[test]
fn p8_12_video_time_frame_box_seek_parsing() {
    let app = EditorApp::new(sample_script());
    let pb = app.shell.playback.as_ref().expect("playback");
    assert_eq!(parse_video_seek_input("42", 0, pb, 500), Some(42));
    assert_eq!(
        parse_video_seek_input("0:00:01.000 - 48", 0, pb, 500),
        Some(48)
    );
    let f = parse_video_seek_input("0:00:02.000", 0, pb, 500).expect("time parse");
    assert!(f > 0 && f < 500);
}

#[test]
fn p8_13_title_brand_version_and_indexing_progress() {
    let mut app = EditorApp::new(sample_script());
    assert_eq!(EditorApp::app_display_title(), "HLouisSub Beta 16");
    app.shell.script_name = "Episode - 08.ass".to_owned();
    assert_eq!(
        app.shell.window_title(),
        "Episode - 08.ass - HLouisSub Beta 16"
    );

    // Title bar never appends indexing text; media progress lives on ratio fields.
    app.shell.indexing_progress = Some("Indexing video 42%".to_owned());
    app.shell.video_indexing_progress = Some("Indexing video 42%".to_owned());
    assert_eq!(
        app.shell.window_title(),
        "Episode - 08.ass - HLouisSub Beta 16"
    );
}

#[test]
fn p8_14_grid_row_height_auto_hide_empty_cols_and_actor_always_shown() {
    let mut app = EditorApp::new(sample_script());
    assert!((app.shell.grid.row_height - 20.85).abs() < 1e-3);
    assert!(!app.shell.grid.is_column_shown(GridColumn::Actor));
    assert!(!app.shell.grid.is_column_shown(GridColumn::Layer));
    assert!(!app.shell.grid.is_column_shown(GridColumn::Effect));
    assert!(!app.shell.grid.is_column_shown(GridColumn::MarginL));

    // Entering a non-zero Layer / Effect / MarginL immediately reveals those columns.
    let mut ev = app
        .shell
        .doc
        .script()
        .events_section()
        .and_then(|s| s.get_event(0))
        .expect("ev 0")
        .clone();
    ev.set_layer(2);
    ev.set_effect("fx".to_owned());
    ev.set_margin_l(10);
    app.shell.grid.sync_row(0, &ev);
    assert!(app.shell.grid.is_column_shown(GridColumn::Layer));
    assert!(app.shell.grid.is_column_shown(GridColumn::Effect));
    assert!(app.shell.grid.is_column_shown(GridColumn::MarginL));
}
