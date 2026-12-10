use app_core::EditorApp;
use app_core::media::{
    DummyVideoProvider, FileDialogs, PickKind, PlainTextBoxRenderer, SubtitleRenderer,
    VideoProvider,
};
use ass_core::parse_ass;
use playback::Clock;
use settings::AppSettings;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use ui_dialogs::ActiveDialog;
use ui_grid::{SubtitleGridState, is_cps_exempt_line};
use ui_preferences::PrefsPage;

struct TestClock(AtomicU64);
impl TestClock {
    fn new(ns: u64) -> Self {
        Self(AtomicU64::new(ns))
    }
    fn advance_ms(&self, ms: u64) {
        self.0.fetch_add(ms * 1_000_000, Ordering::Relaxed);
    }
}
impl Clock for TestClock {
    fn now_ns(&self) -> u64 {
        self.0.load(Ordering::Relaxed)
    }
}

struct MockFileDialogs {
    save_result: Option<PathBuf>,
}

impl FileDialogs for MockFileDialogs {
    fn pick_file(&mut self, _kind: PickKind) -> Option<PathBuf> {
        None
    }
    fn pick_save(&mut self, _suggested: &str) -> Option<PathBuf> {
        self.save_result.clone()
    }
}

fn script_with_render_features(total_lines: usize) -> String {
    let mut s = String::from(
        "[Script Info]\n\
         Title: P14 Render Parity\n\
         ScriptType: v4.00+\n\
         PlayResX: 1920\n\
         PlayResY: 1080\n\
         LayoutResX: 1920\n\
         LayoutResY: 1080\n\
         WrapStyle: 2\n\
         ScaledBorderAndShadow: yes\n\
         YCbCr Matrix: TV.709\n\n\
         [V4+ Styles]\n\
         Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\n\
         Style: Default,Arial,48,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1\n\
         Style: EmbeddedFontStyle,MyEmbeddedFont,54,&H0000FFFF,&H000000FF,&H00000000,&H00000000,-1,0,0,0,100,100,0,0,1,2,2,8,10,10,10,1\n\n\
         [Fonts]\n\
         fontname: MyEmbeddedFont_0.ttf\n\
         AAAA\n\n\
         [Events]\n\
         Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n",
    );
    s.push_str(
        "Dialogue: 0,0:00:01.00,0:00:04.00,EmbeddedFontStyle,,0,0,0,,{\\move(100,100,400,200)\\t(0,1000,\\fs60)}Moving title\n",
    );
    s.push_str("Dialogue: 0,0:00:02.00,0:00:04.00,Default,,0,0,0,,Simultaneous line\n");
    for i in 2..total_lines {
        let start_s = i * 5;
        let end_s = start_s + 2;
        let sm = start_s / 60;
        let ss = start_s % 60;
        let em = end_s / 60;
        let es = end_s % 60;
        let _ = writeln!(
            s,
            "Dialogue: 0,0:{sm:02}:{ss:02}.00,0:{em:02}:{es:02}.00,Default,,0,0,0,,Background line {i}"
        );
    }
    s
}

#[test]
fn item2_snippet_preserves_headers_fonts_and_matches_full_script_bitmap_identically() {
    let raw = script_with_render_features(300);
    let mut app = EditorApp::new(parse_ass(&raw).value);
    app.shell
        .doc
        .amend_text(
            0,
            "typing",
            r"{\move(100,100,400,200)\t(0,1000,\fs60)}Moving title EDITED",
        )
        .expect("amend");

    let frame_time_ms = 2_500i64;
    let frame_cs = 250u32;
    let full_ass = app.render_ass_text();
    let snippet_ass = app.render_ass_snippet_for_time_cs(frame_cs);

    assert!(snippet_ass.contains("PlayResX: 1920"));
    assert!(snippet_ass.contains("LayoutResY: 1080"));
    assert!(snippet_ass.contains("WrapStyle: 2"));
    assert!(snippet_ass.contains("ScaledBorderAndShadow: yes"));
    assert!(snippet_ass.contains("YCbCr Matrix: TV.709"));
    assert!(snippet_ass.contains("Style: EmbeddedFontStyle,MyEmbeddedFont"));
    assert!(snippet_ass.contains("[Fonts]"));
    assert!(snippet_ass.contains("Moving title EDITED"));
    assert!(snippet_ass.len() < full_ass.len() / 4);

    let full_parsed = parse_ass(&full_ass).value;
    let snippet_parsed = parse_ass(&snippet_ass).value;
    let renderer = PlainTextBoxRenderer;
    let (w, h) = (320u32, 180u32);
    let mut bmp_full = vec![40u8; (w * h * 4) as usize];
    let mut bmp_snippet = vec![40u8; (w * h * 4) as usize];

    let boxes_full = renderer.render_over_frame(&full_parsed, frame_time_ms, w, h, &mut bmp_full);
    let boxes_snip =
        renderer.render_over_frame(&snippet_parsed, frame_time_ms, w, h, &mut bmp_snippet);

    assert_eq!(boxes_full.len(), 2);
    assert_eq!(boxes_snip.len(), 2);
    assert_eq!(
        bmp_full, bmp_snippet,
        "snippet render bitmap must be byte-for-byte identical to full-script render bitmap"
    );
}

#[test]
fn item2_typing_pushes_subtitle_immediately_without_100ms_debounce() {
    let raw = script_with_render_features(300);
    let mut app = EditorApp::new(parse_ass(&raw).value);
    let ctx = egui::Context::default();
    let clock = TestClock::new(0);
    let mut o = ctx.run_ui(egui::RawInput::default(), |ui| app.show(ui, &clock));
    o.textures_delta.clear();

    let before_epoch = app.video.last_subtitle_epoch();
    app.shell
        .doc
        .amend_text(0, "typing", "Instant keystroke")
        .expect("amend");
    // 0 ms elapsed (NO 100 ms wait!) -> subtitle push must happen immediately.
    let mut o = ctx.run_ui(egui::RawInput::default(), |ui| app.show(ui, &clock));
    o.textures_delta.clear();
    assert!(
        app.video.last_subtitle_epoch() > before_epoch,
        "subtitle push must happen immediately on keystroke without 100 ms debounce"
    );
}

#[test]
fn item1_neighbor_video_prefetch_and_same_frame_line_change() {
    let mut v = DummyVideoProvider::new(64, 36, 200, 4);
    assert!(!v.is_prefetched(48));
    v.prefetch_frame(48);
    assert!(v.is_prefetched(48));
    v.seek_and_present_frame(24);
    assert_eq!(v.presented_frame(), Some(24));
}

#[test]
fn item3_three_audio_sliders_persist_across_restart() {
    let raw = script_with_render_features(4);
    let mut app = EditorApp::new_without_demo_media(parse_ass(&raw).value);
    app.shell.audio.h_zoom = 3.0;
    app.shell.audio.viewport.ms_per_px = 4.0;
    app.shell.audio.v_zoom = 2.25;
    app.shell.audio.volume = 0.65;
    app.snapshot_ui_state_into_settings();

    let json = app.shell.settings.save_json().expect("save_json");
    let loaded = AppSettings::load_json(&json).expect("load_json");
    let mut app2 = EditorApp::new_without_demo_media(parse_ass(&raw).value);
    app2.shell.settings = loaded;
    app2.restore_ui_state_from_settings();

    assert!((app2.shell.audio.viewport.ms_per_px - 4.0).abs() < 1e-6);
    assert!((app2.shell.audio.h_zoom - 3.0).abs() < 1e-3);
    assert!((app2.shell.audio.v_zoom - 2.25).abs() < 1e-6);
    assert!((app2.shell.audio.volume - 0.65).abs() < 1e-6);
}

#[test]
fn item6_playback_never_moves_audio_viewport() {
    let raw = script_with_render_features(4);
    let mut app = EditorApp::new(parse_ass(&raw).value);
    let ctx = egui::Context::default();
    let clock = TestClock::new(0);
    let mut o = ctx.run_ui(egui::RawInput::default(), |ui| app.show(ui, &clock));
    o.textures_delta.clear();

    app.shell.audio.viewport.scroll_ms = 8_000.0;
    app.shell.audio.viewport.target_scroll_ms = 8_000.0;
    app.play_range(1_000, 4_000, &clock);
    for _ in 0..5 {
        clock.advance_ms(500);
        let mut o = ctx.run_ui(egui::RawInput::default(), |ui| app.show(ui, &clock));
        o.textures_delta.clear();
    }
    assert!(
        (app.shell.audio.viewport.scroll_ms - 8_000.0).abs() < 1e-6,
        "playback must never jump or page-scroll the audio viewport"
    );
}

#[test]
fn item9_item14_item15_item16_grid_dialogs_autosave_and_smart_cps() {
    let grid = SubtitleGridState::default();
    assert!((grid.row_height - 20.85).abs() < 1e-3);

    for dlg in [
        ActiveDialog::StyleManager,
        ActiveDialog::Preferences,
        ActiveDialog::MkvImport,
        ActiveDialog::TemplateDoctor,
        ActiveDialog::ShiftTimes,
    ] {
        let sz = dlg.default_size();
        let ratio = sz.x / sz.y;
        assert!(
            (ratio - (16.0 / 9.0)).abs() < 0.02,
            "dialog {dlg:?} size {sz:?} is not 16:9 (ratio={ratio})"
        );
    }
    assert_eq!(
        ActiveDialog::StyleEditor.default_size(),
        egui::Vec2::new(700.0, 445.0)
    );
    assert_eq!(
        ActiveDialog::Hotkeys.default_size(),
        egui::Vec2::new(780.0, 540.0)
    );

    assert_eq!(PrefsPage::ALL.len(), 6);
    assert!(!PrefsPage::ALL.contains(&PrefsPage::Hotkeys));
    assert!(settings::AppSettings::default().general.save_on_close);

    let raw = script_with_render_features(3);
    let mut app = EditorApp::new_without_demo_media(parse_ass(&raw).value);
    app.shell
        .doc
        .amend_text(0, "edit", "Dirty untitled")
        .expect("amend");
    app.file_dialogs = Some(Box::new(MockFileDialogs { save_result: None }));
    assert!(!app.request_close());
    assert!(app.close_prompt_open);

    let tmp_dir = std::env::var_os("TMPDIR").map_or_else(std::env::temp_dir, PathBuf::from);
    let dest = tmp_dir.join("p14_autosave_untitled.ass");
    app.file_dialogs = Some(Box::new(MockFileDialogs {
        save_result: Some(dest.clone()),
    }));
    assert!(!app.request_close());
    assert!(app.close_prompt_open);
    assert!(app.save_or_save_as().expect("save as"));
    assert!(Path::new(&dest).exists());
    let _ = std::fs::remove_file(&dest);

    // Auto Save on + pathed save failure must keep app open and show error notice.
    // Use a regular file as the parent component so every OS refuses the write deterministically.
    let blocker = tmp_dir.join(format!("p14_autosave_blocker_{}.tmp", std::process::id()));
    std::fs::write(&blocker, b"not a directory").expect("create blocker file");
    let mut fail_app = EditorApp::new_without_demo_media(parse_ass(&raw).value);
    fail_app
        .shell
        .doc
        .amend_text(0, "edit", "Dirty pathed")
        .expect("amend");
    fail_app.current_path = Some(blocker.join("x.ass"));
    assert!(!fail_app.request_close());
    assert!(!fail_app.close_confirmed);
    assert!(fail_app.shell.doc.is_dirty());
    assert!(fail_app.notice.is_some());
    let _ = std::fs::remove_file(&blocker);

    assert_eq!(grid.cps_warn_threshold, 16);
    assert_eq!(grid.cps_error_threshold, 25);
    assert!(!is_cps_exempt_line(false, "", "Normal spoken dialogue"));
    assert!(is_cps_exempt_line(true, "", "Comment line"));
    assert!(is_cps_exempt_line(false, "fx", "Patto maebure mo naku"));
    assert!(is_cps_exempt_line(false, "karaoke", "{\\k20}Ka{\\k20}se"));
    assert!(is_cps_exempt_line(false, "template line", "!retime()!"));
    assert!(is_cps_exempt_line(false, "", "{\\p1}m 0 0 l 100 0 100 100"));
    assert!(is_cps_exempt_line(false, "", "{\\an8\\pos(640,360)}"));
}

#[test]
fn item12_play_range_on_keyframe_presents_exact_start_frame_before_playback() {
    let raw = script_with_render_features(4);
    let mut app = EditorApp::new(parse_ass(&raw).value);
    let clock = TestClock::new(0);
    let kf_ms = app
        .shell
        .playback
        .as_ref()
        .expect("pb")
        .timecodes()
        .frame_to_time_ms(24, keyframes::TimeType::Start);
    app.play_range(kf_ms, kf_ms + 2_000, &clock);
    assert_eq!(
        app.shell.playback.as_ref().expect("pb").current_frame(),
        24,
        "playback must start on exact keyframe 24 without flashing an earlier scene"
    );
}
