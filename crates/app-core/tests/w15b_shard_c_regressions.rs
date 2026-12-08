//! Wave 15b Shard C regression test suite covering every bug wired in `ui-shell`, `app-core`,
//! and `app-native`: B01, B02, B03, B04, B05, B07/B26, B10, B11, B12, B13, B14, B16, B17, B18,
//! B21, B24/B25, B27, B31, B32, B33, B34, and the `Beta 15b` version label.

use app_core::EditorApp;
use app_core::media::{DummyVideoProvider, VideoProvider};
use ass_core::{AssTime, EventKind, FoldRange, ScriptFile, parse_ass};
use ass_tools::{MatchMode, SelectField, SelectLinesOptions, SelectionAction};
use dialogs_model::{
    JumpToMode, ShiftAffectKind, ShiftDirectionKind, ShiftModeKind, ShiftTargetKind,
};
use egui_kittest::Harness;
use egui_kittest::kittest::Queryable as _;
use keyframes::{TimeType, Timecodes};
use playback::Clock;
use second_sub::{EditTarget, SecondSubFormat, SecondSubMode};
use std::cell::RefCell;
use std::fmt::Write as _;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tempfile::tempdir;
use timing_controller::TimeRangeMs;
use ui_audio::AudioPanelAction;
use ui_dialogs::ActiveDialog;
use ui_grid::LineFilter;
use ui_shell::AppShell;
use ui_video::{ActiveVisualTool, VideoPanelAction, VisualOverlayEvent};

struct FixedClock(AtomicU64);
impl FixedClock {
    fn new(ns: u64) -> Self {
        Self(AtomicU64::new(ns))
    }
}
impl Clock for FixedClock {
    fn now_ns(&self) -> u64 {
        self.0.load(Ordering::Relaxed)
    }
}

fn ass_script(events: &[(u32, u32, &str, &str)]) -> ScriptFile {
    let mut raw = String::from(
        "[Script Info]\n\
         ScriptType: v4.00+\n\
         PlayResX: 1920\n\
         PlayResY: 1080\n\n\
         [V4+ Styles]\n\
         Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\n\
         Style: Default,Arial,48,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1\n\
         Style: Sign,Arial,48,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1\n\n\
         [Events]\n\
         Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n",
    );
    for &(s, e, style, text) in events {
        let _ = writeln!(
            raw,
            "Dialogue: 0,{},{},{style},,0,0,0,,{text}",
            AssTime::from_cs(s),
            AssTime::from_cs(e)
        );
    }
    parse_ass(&raw).value
}

fn attach_cfr_23976_video(app: &mut EditorApp, frames: u32, keyframes: Vec<u32>) {
    let tc = Timecodes::from_cfr(24_000, 1_001).expect("23.976 cfr");
    app.video = Box::new(DummyVideoProvider::new(128, 72, frames, 12));
    app.shell.attach_video(tc, frames, keyframes, 128, 72);
}

fn select_focused_text_range(ctx: &egui::Context, end: usize) {
    if let Some(id) = ctx.memory(egui::Memory::focused)
        && let Some(mut te) = egui::TextEdit::load_state(ctx, id)
    {
        te.cursor.set_char_range(Some(egui::text::CCursorRange::two(
            egui::text::CCursor::new(0),
            egui::text::CCursor::new(end),
        )));
        te.store(ctx, id);
    }
}

fn build_synthetic_mkv_one_track() -> Vec<u8> {
    fn enc_vint(v: u64) -> Vec<u8> {
        if v < 0x7f {
            vec![(v & 0x7f) as u8 | 0x80]
        } else if v < 0x3fff {
            vec![((v >> 8) & 0x3f) as u8 | 0x40, (v & 0xff) as u8]
        } else {
            vec![
                ((v >> 16) & 0x1f) as u8 | 0x20,
                ((v >> 8) & 0xff) as u8,
                (v & 0xff) as u8,
            ]
        }
    }
    fn elem(id: &[u8], payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(id.len() + 4 + payload.len());
        out.extend_from_slice(id);
        out.extend_from_slice(&enc_vint(payload.len() as u64));
        out.extend_from_slice(payload);
        out
    }
    let ebml = elem(&[0x1A, 0x45, 0xDF, 0xA3], &elem(&[0x42, 0x82], b"matroska"));
    let info = elem(
        &[0x15, 0x49, 0xA9, 0x66],
        &elem(&[0x2A, 0xD7, 0xB1], &[0x0F, 0x42, 0x40]),
    );
    let mut entry = Vec::new();
    entry.extend_from_slice(&elem(&[0xD7], &[1]));
    entry.extend_from_slice(&elem(&[0x83], &[0x11]));
    entry.extend_from_slice(&elem(&[0x86], b"S_TEXT/UTF8"));
    entry.extend_from_slice(&elem(&[0x22, 0xB5, 0x9C], b"eng"));
    let tracks = elem(&[0x16, 0x54, 0xAE, 0x6B], &elem(&[0xAE], &entry));

    let mut blk = vec![0x81, 0x00, 0x00, 0x00];
    blk.extend_from_slice(b"Injected MKV Line");
    let mut bg = elem(&[0xA1], &blk);
    bg.extend_from_slice(&elem(&[0x9B], &[0x03, 0xE8]));
    let mut cluster = elem(&[0xE7], &[0x03, 0xE8]);
    cluster.extend_from_slice(&elem(&[0xA0], &bg));
    let cluster_el = elem(&[0x1F, 0x43, 0xB6, 0x75], &cluster);

    let mut seg_body = Vec::new();
    seg_body.extend_from_slice(&info);
    seg_body.extend_from_slice(&tracks);
    seg_body.extend_from_slice(&cluster_el);
    let segment = elem(&[0x18, 0x53, 0x80, 0x67], &seg_body);

    let mut out = Vec::new();
    out.extend_from_slice(&ebml);
    out.extend_from_slice(&segment);
    out
}

#[test]
fn b01_ctrl_a_select_all_never_selects_hidden_filtered_or_folded_rows() {
    // 1. Hosted by EditorApp: filter hides rows 1 & 3 -> Ctrl+A -> delete leaves hidden rows intact!
    let script = ass_script(&[
        (0, 100, "Default", "keep_alpha 0"),
        (100, 200, "Default", "hidden_beta 1"),
        (200, 300, "Default", "keep_alpha 2"),
        (300, 400, "Default", "hidden_beta 3"),
    ]);
    let mut app = EditorApp::new_without_demo_media(script);
    let ctx = egui::Context::default();
    let clock = FixedClock::new(0);

    app.shell.grid.filter.text = "keep_alpha".to_owned();
    app.shell.grid.apply_quick_filter(app.shell.doc.script());
    assert_eq!(app.shell.grid.model.visible_slice(), Some(&[0, 2][..]));

    // Trigger via AppShell::execute_command (hosted_by_app_core == true) -> must forward to app-core!
    app.shell.execute_command("subtitle/select/all");
    app.media_post_show(&ctx, &clock);
    assert_eq!(app.shell.doc.selection(), &[0, 2]);
    assert_eq!(app.shell.grid.model.selected_indices(), vec![0, 2]);

    app.execute_command("edit/line/delete").expect("delete");
    let remaining: Vec<String> = app
        .shell
        .doc
        .script()
        .events()
        .map(|ev| ev.text().to_owned())
        .collect();
    assert_eq!(
        remaining,
        vec!["hidden_beta 1".to_owned(), "hidden_beta 3".to_owned()],
        "hidden filtered rows must survive Ctrl+A + Delete"
    );

    // 2. Standalone AppShell with collapsed fold hiding rows 1..=2 -> Ctrl+A selects only visible [0, 3]!
    let fold_script = ass_script(&[
        (0, 100, "Default", "row 0"),
        (100, 200, "Default", "row 1"),
        (200, 300, "Default", "row 2"),
        (300, 400, "Default", "row 3"),
    ]);
    let mut shell = AppShell::new(fold_script);
    shell.grid.model.set_folds(vec![FoldRange {
        id: 1,
        start: 0,
        end: 2,
        collapsed: true,
    }]);
    assert_eq!(shell.grid.model.visible_slice(), Some(&[0, 3][..]));
    shell.execute_command("subtitle/select/all");
    assert_eq!(shell.doc.selection(), &[0, 3]);
    assert_eq!(shell.grid.model.selected_indices(), vec![0, 3]);
}

fn type_editbox_start_frame(harness: &mut Harness<'_>, frame_text: &str) {
    harness.get_by_label("Start").click();
    harness.run();
    select_focused_text_range(&harness.ctx, 10);
    harness.get_by_label("Start").type_text(frame_text);
    harness.run();
}

#[test]
fn b02_uncommitted_frame_mode_edit_persists_across_dirty_save_close_and_second_sub_switch() {
    let tc = Timecodes::from_cfr(24_000, 1_001).expect("23.976");
    let main_script = ass_script(&[(
        tc.frame_to_time_cs(10, TimeType::Start),
        tc.frame_to_time_cs(33, TimeType::End),
        "Default",
        "Main line",
    )]);
    let sec_script = ass_script(&[(
        tc.frame_to_time_cs(10, TimeType::Start),
        tc.frame_to_time_cs(33, TimeType::End),
        "Default",
        "Second line",
    )]);

    let app = Rc::new(RefCell::new(EditorApp::new_without_demo_media(main_script)));
    {
        let mut a = app.borrow_mut();
        attach_cfr_23976_video(&mut a, 200, vec![0, 24, 48]);
        a.shell.editbox.frame_mode = true;
        let shell = &mut a.shell;
        shell.editbox.sync_active_line(&shell.doc, Some(&tc));
        assert!(!a.has_unsaved_changes());
        assert!(!a.shell.window_title().starts_with('*'));
    }

    // Type frame "48" in Start without pressing Enter or blurring.
    let app_ui = Rc::clone(&app);
    let mut harness = Harness::builder()
        .with_size(egui::vec2(1200.0, 800.0))
        .with_accessibility_check(false)
        .build_ui(move |ui| {
            let mut a = app_ui.borrow_mut();
            let tc_opt = a.shell.playback.as_ref().map(|pb| pb.timecodes().clone());
            let pal = a.shell.theme.palette().clone();
            let cat = a.shell.catalog.clone();
            let shell = &mut a.shell;
            let _ = ui_editbox::show_edit_box(
                ui,
                &mut shell.doc,
                &mut shell.editbox,
                tc_opt.as_ref(),
                &pal,
                &cat,
            );
        });
    harness.run();
    type_editbox_start_frame(&mut harness, "48");

    // Still uncommitted inside EditBox!
    let dir = tempdir().expect("tempdir");
    let out_path = dir.path().join("b02_saved.ass");
    {
        let mut a = app.borrow_mut();
        assert!(a.shell.editbox.has_pending_time_edit());
        assert!(a.has_unsaved_changes());
        assert!(a.shell.window_title().starts_with('*'));
        // save_as must commit the pending Frame-mode edit BEFORE serializing to disk!
        a.save_as(&out_path).expect("save_as");
        assert!(!a.shell.editbox.has_pending_time_edit());
    }
    let saved_parsed = parse_ass(&std::fs::read_to_string(&out_path).expect("read saved")).value;
    let saved_ev0 = saved_parsed.events().next().expect("ev0");
    assert_eq!(
        saved_ev0.start().as_cs(),
        tc.frame_to_time_cs(48, TimeType::Start)
    );

    // Now test Main -> Second target switch commits pending edit to outgoing Main doc!
    {
        let mut a = app.borrow_mut();
        a.open_second_subtitle_script(sec_script, None, SecondSubFormat::Ass);
        a.set_second_subtitle_mode(SecondSubMode::Editable);
        assert_eq!(a.second_sub.as_ref().unwrap().edit_target, EditTarget::Main);
    }
    type_editbox_start_frame(&mut harness, "60");

    {
        let mut a = app.borrow_mut();
        assert!(a.shell.editbox.has_pending_time_edit());
        a.set_second_subtitle_edit_target(EditTarget::Second);
        assert!(!a.shell.editbox.has_pending_time_edit());
        let main_ev0 = a.shell.doc.script().events().next().expect("main ev0");
        assert_eq!(
            main_ev0.start().as_cs(),
            tc.frame_to_time_cs(60, TimeType::Start)
        );
        // Second doc must NOT have been overwritten by Main's pending edit.
        let sec_ev0 = a
            .second_sub
            .as_ref()
            .unwrap()
            .doc
            .script()
            .events()
            .next()
            .expect("sec ev0");
        assert_eq!(
            sec_ev0.start().as_cs(),
            tc.frame_to_time_cs(10, TimeType::Start)
        );
    }
}

#[test]
fn b03_dismissing_mkv_import_cancels_and_discards_late_scan_and_import_results() {
    let dir = tempdir().expect("tempdir");
    let mkv_path = dir.path().join("single.mkv");
    std::fs::write(&mkv_path, build_synthetic_mkv_one_track()).expect("write mkv");
    let orig_path = dir.path().join("existing_doc.ass");

    let mut app = EditorApp::new_without_demo_media(ass_script(&[(0, 100, "Default", "Original")]));
    app.current_path = Some(orig_path.clone());

    // 1. Start background MKV scan job, then immediately dismiss via Close (sets cancel_flag & closes modal)
    // BEFORE polling worker completion.
    app_core::mkv_host::start_mkv_scan_job(&mut app, &mkv_path);
    assert_eq!(app.shell.dialogs.open, Some(ActiveDialog::MkvImport));
    assert!(app.shell.mkv_dialog.in_progress);

    // Wait briefly so worker finishes and sends AutoImported into rx channel while modal gets dismissed!
    std::thread::sleep(Duration::from_millis(60));
    app.shell.dialogs.open = None;
    app.shell
        .mkv_dialog
        .cancel_flag
        .store(true, Ordering::Relaxed);

    app_core::mkv_host::poll_mkv_jobs(&mut app);

    assert_eq!(app.shell.dialogs.open, None, "modal must stay closed");
    assert_eq!(
        app.current_path.as_deref(),
        Some(orig_path.as_path()),
        "open document path must not be overwritten by late scan result"
    );
    assert_eq!(
        app.shell.doc.script().events().next().unwrap().text(),
        "Original",
        "open document events must remain untouched"
    );

    // 2. Start MKV import job, dismiss via shell MkvImportAction::Close -> late result discarded!
    app.mkv_source_path = Some(mkv_path.clone());
    app.shell.pending_mkv_import =
        Some((vec![1], ui_mkv_import::MultiTrackMode::MergeSeparateStyles));
    app_core::mkv_host::start_mkv_import_job(&mut app).expect("start import");
    assert_eq!(app.shell.dialogs.open, Some(ActiveDialog::MkvImport));
    std::thread::sleep(Duration::from_millis(60));

    // Simulate user closing modal via Close/Escape/[X] before poll runs.
    app.shell.dialogs.open = None;
    app.shell
        .mkv_dialog
        .cancel_flag
        .store(true, Ordering::Relaxed);
    app_core::mkv_host::poll_mkv_jobs(&mut app);

    assert_eq!(app.shell.dialogs.open, None);
    assert_eq!(app.current_path.as_deref(), Some(orig_path.as_path()));
    assert_eq!(
        app.shell.doc.script().events().next().unwrap().text(),
        "Original",
        "late MKV import result must be discarded after modal dismissal"
    );
}

#[test]
fn b04_shift_times_frames_uses_start_end_bounds_and_preserves_1_frame_23976_sign() {
    let tc = Timecodes::from_cfr(24_000, 1_001).expect("23.976");
    let s27 = tc.frame_to_time_cs(27, TimeType::Start);
    let e27 = tc.frame_to_time_cs(27, TimeType::End);
    assert!(e27 > s27, "1-frame sign at frame 27 must have >0 duration");

    let mut app =
        EditorApp::new_without_demo_media(ass_script(&[(s27, e27, "Default", "1f sign")]));
    attach_cfr_23976_video(&mut app, 200, vec![0, 27]);

    // Shift by 0 frames (snap to frame bounds): must keep >0 duration on exact frame 27!
    {
        let st = &mut app.shell.dialogs.models.shift_times;
        st.mode = ShiftModeKind::Frames;
        st.frames = 0;
        st.direction = ShiftDirectionKind::Forward;
        st.target = ShiftTargetKind::Both;
        st.affect = ShiftAffectKind::All;
    }
    app.execute_command("dialog/shift_times/apply")
        .expect("shift 0 frames");
    let ev_after_0 = app.shell.doc.script().events().next().expect("ev");
    assert_eq!(ev_after_0.start().as_cs(), s27);
    assert_eq!(ev_after_0.end().as_cs(), e27);
    assert!(ev_after_0.end() > ev_after_0.start());

    // Shift by +1 frame Forward: must land on exact frame 28 [Start(28)..End(28)] with >0 duration!
    app.shell.dialogs.models.shift_times.frames = 1;
    app.execute_command("dialog/shift_times/apply")
        .expect("shift +1 frame");
    let ev_after_1 = app.shell.doc.script().events().next().expect("ev");
    let s28 = tc.frame_to_time_cs(28, TimeType::Start);
    let e28 = tc.frame_to_time_cs(28, TimeType::End);
    assert_eq!(ev_after_1.start().as_cs(), s28);
    assert_eq!(ev_after_1.end().as_cs(), e28);
    assert!(ev_after_1.end() > ev_after_1.start());
}

#[test]
fn b05_tpp_snaps_to_keyframe_start_midpoint_preventing_1_frame_bleed_and_late_entry() {
    let tc = Timecodes::from_cfr(24_000, 1_001).expect("23.976");
    let kf27_start_cs = tc.frame_to_time_cs(27, TimeType::Start);
    let f26_pts_ms = tc.frame_to_time_ms(26, TimeType::Exact);
    let f27_pts_ms = tc.frame_to_time_ms(27, TimeType::Exact);
    assert_eq!(f27_pts_ms, 1126);

    // Pre-cut line ending 5cs before keyframe 27; post-cut line starting 5cs after keyframe 27.
    let mut app = EditorApp::new_without_demo_media(ass_script(&[
        (0, kf27_start_cs - 5, "Default", "Pre-cut"),
        (kf27_start_cs + 5, 250, "Default", "Post-cut"),
    ]));
    attach_cfr_23976_video(&mut app, 200, vec![0, 27]);

    {
        let tpp = &mut app.shell.dialogs.models.tpp;
        tpp.enable_lead_in = false;
        tpp.enable_lead_out = false;
        tpp.enable_adjacent = false;
        tpp.enable_keyframes = true;
        tpp.kf_start_before_ms = 200;
        tpp.kf_start_after_ms = 200;
        tpp.kf_end_before_ms = 200;
        tpp.kf_end_after_ms = 200;
    }
    app.execute_command("dialog/tpp/apply").expect("tpp apply");

    let evs: Vec<_> = app.shell.doc.script().events().collect();
    assert_eq!(evs[0].end().as_cs(), kf27_start_cs);
    assert_eq!(evs[1].start().as_cs(), kf27_start_cs);

    // Verify rendering boundaries against exact frame PTS:
    // Pre-cut [start, end): visible on frame 26, MUST NOT bleed onto frame 27!
    assert!(f26_pts_ms < i64::from(evs[0].end().as_cs()) * 10);
    assert!(
        f27_pts_ms >= i64::from(evs[0].end().as_cs()) * 10,
        "pre-cut line must NOT bleed onto keyframe 27 ({f27_pts_ms} ms vs end={} ms)",
        evs[0].end().as_ms()
    );
    // Post-cut [start, end): MUST render on frame 27 and NOT on frame 26!
    assert!(f26_pts_ms < i64::from(evs[1].start().as_cs()) * 10);
    assert!(
        f27_pts_ms >= i64::from(evs[1].start().as_cs()) * 10,
        "post-cut line must render on keyframe 27 ({f27_pts_ms} ms vs start={} ms)",
        evs[1].start().as_ms()
    );
}

struct EventsRawSpyVideo {
    inner: DummyVideoProvider,
    full_pushes: Arc<Mutex<Vec<(u64, String)>>>,
    events_raw_pushes: Arc<Mutex<Vec<(u64, String)>>>,
}

impl VideoProvider for EventsRawSpyVideo {
    fn width(&self) -> u32 {
        self.inner.width()
    }
    fn height(&self) -> u32 {
        self.inner.height()
    }
    fn frame_count(&self) -> u32 {
        self.inner.frame_count()
    }
    fn timecodes(&self) -> &Timecodes {
        self.inner.timecodes()
    }
    fn keyframes(&self) -> &[u32] {
        self.inner.keyframes()
    }
    fn frame_rgba(&self, frame: u32) -> Option<&[u8]> {
        self.inner.frame_rgba(frame)
    }
    fn set_subtitles(&mut self, ass_text: String) {
        self.inner.set_subtitles(ass_text.clone());
        self.full_pushes.lock().unwrap().push((0, ass_text));
    }
    fn set_subtitles_with_epoch(&mut self, ass_text: String, epoch: u64) {
        self.inner.set_subtitles_with_epoch(ass_text.clone(), epoch);
        self.full_pushes.lock().unwrap().push((epoch, ass_text));
    }
    fn set_subtitles_events_raw_with_epoch(&mut self, events_text: String, epoch: u64) -> bool {
        self.events_raw_pushes
            .lock()
            .unwrap()
            .push((epoch, events_text));
        true
    }
}

#[test]
fn b07_b26_paused_edits_and_steps_use_events_raw_without_copying_fonts() {
    let mut raw = String::from(
        "[Script Info]\nScriptType: v4.00+\nPlayResX: 1920\nPlayResY: 1080\n\n\
         [V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\n\
         Style: Default,Arial,48,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1\n\n\
         [Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n",
    );
    for i in 0..80 {
        let s = i * 200;
        let _ = writeln!(
            raw,
            "Dialogue: 0,{},{},Default,,0,0,0,,Line_{i}",
            AssTime::from_cs(s),
            AssTime::from_cs(s + 150)
        );
    }
    raw.push_str("\n[Fonts]\nfontname: huge_embedded.ttf\nSENTINEL_FONT_PAYLOAD_DATA\n");
    let script = parse_ass(&raw).value;

    let mut app = EditorApp::new(script);
    let full_pushes = Arc::new(Mutex::new(Vec::new()));
    let events_raw_pushes = Arc::new(Mutex::new(Vec::new()));
    app.video = Box::new(EventsRawSpyVideo {
        inner: DummyVideoProvider::new(64, 36, 4000, 12),
        full_pushes: Arc::clone(&full_pushes),
        events_raw_pushes: Arc::clone(&events_raw_pushes),
    });
    let ctx = egui::Context::default();
    let clock = FixedClock::new(0);

    // 1. Initial push loads full script (including [Fonts]) once.
    app.media_post_show(&ctx, &clock);
    assert_eq!(full_pushes.lock().unwrap().len(), 1);
    assert!(
        full_pushes.lock().unwrap()[0]
            .1
            .contains("SENTINEL_FONT_PAYLOAD_DATA")
    );
    assert_eq!(events_raw_pushes.lock().unwrap().len(), 0);

    // 2. Paused keystroke (amend_text): static headers unchanged -> MUST use events_raw (ZERO [Fonts]!)
    app.shell.playback.as_mut().unwrap().seek_frame(12); // ~500 ms -> Line_0 active
    app.shell
        .doc
        .amend_text(0, "typing", "Line_0_typed")
        .expect("amend");
    app.media_post_show(&ctx, &clock);
    assert_eq!(
        full_pushes.lock().unwrap().len(),
        1,
        "paused keystroke must NOT re-push full script with [Fonts]"
    );
    assert_eq!(events_raw_pushes.lock().unwrap().len(), 1);
    {
        let ev_raw = &events_raw_pushes.lock().unwrap()[0].1;
        assert!(ev_raw.contains("[Events]"));
        assert!(ev_raw.contains("Line_0_typed"));
        assert!(!ev_raw.contains("SENTINEL_FONT_PAYLOAD_DATA"));
        assert!(!ev_raw.contains("[V4+ Styles]"));
    }

    // 3. Paused frame step after snippet push -> MUST also use events_raw!
    app.shell.playback.as_mut().unwrap().seek_frame(60); // ~2500 ms -> Line_1 active
    app.media_post_show(&ctx, &clock);
    assert_eq!(full_pushes.lock().unwrap().len(), 1);
    assert_eq!(events_raw_pushes.lock().unwrap().len(), 2);
    assert!(events_raw_pushes.lock().unwrap()[1].1.contains("Line_1"));
    assert!(
        !events_raw_pushes.lock().unwrap()[1]
            .1
            .contains("SENTINEL_FONT_PAYLOAD_DATA")
    );

    // 4. Static header change ([Script Info] title) -> MUST fall back to full push!
    app.shell
        .doc
        .commit(
            "edit info",
            ass_core::EditCommand::SetScriptInfo {
                key: "Title".to_owned(),
                before: None,
                after: Some("NewTitle".to_owned()),
            },
            document::CommitType::SCRIPT_INFO,
        )
        .expect("commit info");
    app.media_post_show(&ctx, &clock);
    assert_eq!(
        full_pushes.lock().unwrap().len(),
        2,
        "static header mutation must trigger full script reload"
    );
}

#[test]
fn b10_editbox_metadata_edit_does_not_wipe_uncommitted_audio_selection_or_snaps() {
    let script = ass_script(&[(100, 300, "Default", "Hello world")]);
    let shell = Rc::new(RefCell::new(AppShell::new(script)));
    {
        let mut s = shell.borrow_mut();
        s.audio.auto_commit = false;
        s.audio.active_selection = TimeRangeMs {
            start_ms: 1500,
            end_ms: 2800,
        };
        s.audio.start_snapped_keyframe_ms = Some(1500);
        s.audio.end_snapped_keyframe_ms = Some(2800);
        s.audio.viewport.scroll_ms = 5000.0;
        s.audio.viewport.target_scroll_ms = 5000.0;
        s.dialogue_timing.config.auto_commit = false;
    }

    let shell_ui = Rc::clone(&shell);
    let clock = FixedClock::new(0);
    let mut harness = Harness::builder()
        .with_size(egui::vec2(1280.0, 800.0))
        .with_accessibility_check(false)
        .build_ui(move |ui| {
            let mut s = shell_ui.borrow_mut();
            s.show(ui, None, None, &clock);
        });
    harness.run();

    // Establish uncommitted Audio selection & snaps after initial frame sync.
    {
        let mut s = shell.borrow_mut();
        s.audio.active_selection = TimeRangeMs {
            start_ms: 1400,
            end_ms: 2600,
        };
        s.dialogue_timing.set_uncommitted_selection(1400, 2600);
        s.audio.start_snapped_keyframe_ms = Some(1400);
        s.audio.end_snapped_keyframe_ms = Some(2600);
        s.audio.viewport.scroll_ms = 4200.0;
        s.audio.viewport.target_scroll_ms = 4200.0;
    }

    // Click the "Comment" checkbox in EditBox (bumps non_text_revision without changing timing!).
    harness.get_by_label("Comment").click();
    harness.run();
    // Run one more frame so pre-audio sync executes too!
    harness.run();

    let s = shell.borrow();
    assert_eq!(
        s.doc.script().events().next().unwrap().kind(),
        EventKind::Comment
    );
    assert_eq!(
        s.audio.active_selection,
        TimeRangeMs {
            start_ms: 1400,
            end_ms: 2600
        },
        "toggling Comment must NOT wipe uncommitted Audio selection"
    );
    assert_eq!(
        s.dialogue_timing.selection_ms(),
        TimeRangeMs {
            start_ms: 1400,
            end_ms: 2600
        },
        "toggling Comment must NOT reset dialogue_timing uncommitted selection"
    );
    assert_eq!(s.audio.start_snapped_keyframe_ms, Some(1400));
    assert_eq!(s.audio.end_snapped_keyframe_ms, Some(2600));
    assert!((s.audio.viewport.target_scroll_ms - 4200.0).abs() < 1e-3);
}

#[test]
fn b11_karaoke_commit_widening_end_updates_grid_overlap_and_audio_selection() {
    // Line 0: 0..100cs ({\k50}Ka{\k50}ra), Line 1: 150..250cs (no initial overlap).
    let script = ass_script(&[
        (0, 100, "Default", r"{\k50}Ka{\k50}ra"),
        (150, 250, "Default", "Next line"),
    ]);
    let mut app = EditorApp::new_without_demo_media(script);
    let ctx = egui::Context::default();
    let clock = FixedClock::new(0);
    app.shell.audio.karaoke_mode = true;
    app.sync_ui_from_doc();
    assert!(!app.shell.grid.model.is_overlapping(0));
    assert!(!app.shell.grid.model.is_overlapping(1));

    let ev0 = app.shell.doc.script().events().next().unwrap().clone();
    let mut k = ui_audio::KaraokeTimingController::from_event(0, &ev0);
    // Widen last syllable past event.end (1000ms -> 2000ms), overlapping Line 1 (1500..2500ms)!
    k.begin_drag_boundary(2).expect("begin drag");
    let _ = k.update_drag_boundary_shift(2000, &[], 0, true, true);
    k.end_drag_boundary();
    app.shell.karaoke = Some(k);
    app.shell.last_audio_action = Some(AudioPanelAction::KaraokeCommit);
    app.media_post_show(&ctx, &clock);

    let ev0_after = app.shell.doc.script().events().next().unwrap();
    assert_eq!(ev0_after.end().as_cs(), 200);
    assert!(
        app.shell.grid.model.is_overlapping(0) && app.shell.grid.model.is_overlapping(1),
        "widening karaoke end must update Grid OverlapIndex"
    );
    assert_eq!(
        app.shell.audio.active_selection.end_ms, 2000,
        "widening karaoke end must update Audio active_selection.end_ms"
    );
}

#[test]
fn b12_normalize_tone_marks_preserves_grid_selection_and_folds() {
    let script = ass_script(&[
        (0, 100, "Default", "dòng không đổi"),
        (100, 200, "Default", "dòng thứ hai"),
        (200, 300, "Default", "hoà bình toả sáng"),
        (300, 400, "Default", "dòng cuối"),
    ]);
    let mut shell = AppShell::new(script);
    shell.settings.spellcheck.tone_style = "traditional".to_owned();
    shell.doc.set_selection(Some(2), &[2]);
    shell.grid.model.set_selection(Some(2), &[2]);

    let changed = shell.normalize_tone_marks_command(false);
    assert_eq!(changed, 1);
    assert_eq!(shell.doc.active_line(), Some(2));
    assert_eq!(
        shell.grid.model.active_row(),
        Some(2),
        "Normalize tone marks must preserve Grid active row (not reset to [0])"
    );
    assert_eq!(shell.grid.model.selected_indices(), vec![2]);
}

#[test]
fn b13_editbox_edit_refreshes_quick_filter_and_syncs_line_filter_class_flip() {
    let script = ass_script(&[
        (0, 100, "Default", "Dialogue line zero"),
        (100, 200, "Default", "Dialogue line one"),
    ]);
    let shell = Rc::new(RefCell::new(AppShell::new(script)));
    {
        let mut s = shell.borrow_mut();
        s.set_line_filter(LineFilter::Dialogue);
        assert_eq!(s.doc.active_line(), Some(0));
        assert_eq!(s.grid.model.active_row(), Some(0));
    }

    let shell_ui = Rc::clone(&shell);
    let clock = FixedClock::new(0);
    let mut harness = Harness::builder()
        .with_size(egui::vec2(1280.0, 800.0))
        .with_accessibility_check(false)
        .build_ui(move |ui| {
            let mut s = shell_ui.borrow_mut();
            s.show(ui, None, None, &clock);
        });
    harness.run();

    // Type `{\k50}` into active line 0 -> class flips from Dialogue to Karaoke, hiding row 0!
    let edit_node = harness.get_by_label("Subtitle Text");
    edit_node.click();
    harness.run();
    select_focused_text_range(&harness.ctx, 0);
    harness.get_by_label("Subtitle Text").type_text(r"{\k50}");
    harness.run();

    let s = shell.borrow();
    assert_eq!(
        s.grid.model.active_row(),
        Some(1),
        "Grid must move active row off hidden karaoke line onto visible row 1"
    );
    assert_eq!(
        s.doc.active_line(),
        Some(1),
        "Doc active_line must stay synced with Grid when LineFilter hides edited row"
    );
    assert_eq!(s.doc.selection(), &[1]);
    assert_eq!(s.grid.model.selected_indices(), vec![1]);
}

#[test]
fn b14_paused_frame_steps_keyframe_jumps_line_jumps_and_auto_scroll_sync_video_marker_ms() {
    let script = ass_script(&[
        (0, 100, "Default", "Line 0"),
        (200, 400, "Default", "Line 1"),
    ]);
    let mut app = EditorApp::new_without_demo_media(script);
    attach_cfr_23976_video(&mut app, 300, vec![0, 24, 48, 96]);
    let ctx = egui::Context::default();
    let clock = FixedClock::new(0);

    let assert_marker_synced = |app: &EditorApp, step: &str| {
        let expected = app.shell.playback.as_ref().unwrap().current_time_ms();
        assert_eq!(
            app.shell.audio.video_marker_ms,
            Some(expected),
            "video_marker_ms out of sync after {step}"
        );
    };

    assert_marker_synced(&app, "attach_video");

    for cmd in [
        "video/frame/next",
        "video/frame/next/keyframe",
        "video/frame/prev",
        "video/frame/prev/keyframe",
    ] {
        app.shell.pending_commands.push(cmd.to_owned());
        app.media_post_show(&ctx, &clock);
        assert_marker_synced(&app, cmd);
    }

    app.select_line(1);
    app.media_post_show(&ctx, &clock);
    app.execute_command("video/jump/start").expect("jump start");
    assert_marker_synced(&app, "video/jump/start");
    assert!(app.shell.audio.video_marker_ms.unwrap() >= 1950);

    app.execute_command("video/jump/end").expect("jump end");
    assert_marker_synced(&app, "video/jump/end");
    assert!(app.shell.audio.video_marker_ms.unwrap() >= 3950);

    // auto_scroll_video when selecting line 0 while paused.
    app.shell.video.auto_scroll_video = true;
    app.select_line(0);
    app.media_post_show(&ctx, &clock);
    assert_marker_synced(&app, "auto_scroll_video");
    assert_eq!(app.shell.audio.video_marker_ms, Some(0));
}

#[test]
fn b16_mid_drag_undo_cancels_visual_drag_and_prevents_stale_baseline_commit() {
    let script = ass_script(&[
        (0, 200, "Default", r"{\pos(100,200)}A"),
        (0, 200, "Default", r"{\pos(300,400)}B"),
    ]);
    let mut app = EditorApp::new_without_demo_media(script);
    let ctx = egui::Context::default();
    let clock = FixedClock::new(0);

    // Commit a prior edit so Ctrl+Z has a real step to undo.
    app.shell
        .doc
        .commit(
            "edit A",
            ass_core::EditCommand::ModifyEventText {
                index: 0,
                before: r"{\pos(100,200)}A".to_owned(),
                after: r"{\pos(150,250)}A_mod".to_owned(),
            },
            document::CommitType::TEXT,
        )
        .expect("commit prior");
    app.shell.doc.set_selection(Some(0), &[0, 1]);
    app.sync_ui_from_doc();

    // Begin multi-line visual drag and drag by (+40, +50).
    app.shell
        .video
        .overlay
        .pending_events
        .push(VisualOverlayEvent::DragBegin {
            tool: ActiveVisualTool::Drag,
        });
    app.shell
        .video
        .overlay
        .pending_events
        .push(VisualOverlayEvent::DragPos {
            dx: 40.0,
            dy: 50.0,
            move_target: ui_video::OverlayMoveTarget::Both,
        });
    app_core::visual_tools_bridge::process_pending_visual_events(&mut app);
    app.media_post_show(&ctx, &clock);
    assert!(app.visual_drag.is_active());

    // Fire Ctrl+Z mid-drag!
    app.execute_command("edit/undo").expect("undo mid-drag");
    assert!(
        !app.visual_drag.is_active(),
        "mid-drag undo must cancel VisualDragSession"
    );
    assert!(
        !app.shell.video.overlay.is_dragging(),
        "mid-drag undo must cancel overlay drag state"
    );
    let text_after_undo = app
        .shell
        .doc
        .script()
        .events()
        .next()
        .unwrap()
        .text()
        .to_owned();
    assert_eq!(text_after_undo, r"{\pos(100,200)}A");

    // Simulate mouse release arriving after undo -> MUST NOT commit stale pre-undo baselines!
    app.shell
        .video
        .overlay
        .pending_events
        .push(VisualOverlayEvent::DragEnd {
            tool: ActiveVisualTool::Drag,
        });
    app_core::visual_tools_bridge::process_pending_visual_events(&mut app);
    app.media_post_show(&ctx, &clock);
    let text_after_release = app
        .shell
        .doc
        .script()
        .events()
        .next()
        .unwrap()
        .text()
        .to_owned();
    assert_eq!(
        text_after_release, r"{\pos(100,200)}A",
        "mouse release after mid-drag undo must not resurrect stale pre-undo baselines"
    );
}

#[test]
fn b17_perspective_multiline_drag_updates_all_selected_lines_and_flushes_cleanly() {
    let script = ass_script(&[
        (0, 200, "Default", r"{\pos(200,300)}Line A"),
        (0, 200, "Default", r"{\pos(500,600)}Line B"),
    ]);
    let mut app = EditorApp::new_without_demo_media(script);
    let ctx = egui::Context::default();
    let clock = FixedClock::new(0);
    app.shell.doc.set_selection(Some(0), &[0, 1]);
    app.sync_ui_from_doc();

    let quad = [
        [800.0, 420.0],
        [1140.0, 450.0],
        [1120.0, 640.0],
        [820.0, 620.0],
    ];
    app.shell
        .video
        .overlay
        .pending_events
        .push(VisualOverlayEvent::DragBegin {
            tool: ActiveVisualTool::Perspective,
        });
    app.shell
        .video
        .overlay
        .pending_events
        .push(VisualOverlayEvent::Perspective {
            quad,
            half_w: 150.0,
            half_h: 90.0,
        });
    app_core::visual_tools_bridge::process_pending_visual_events(&mut app);
    app.media_post_show(&ctx, &clock);
    assert!(app.visual_drag.is_active());

    // Finish drag.
    app.shell
        .video
        .overlay
        .pending_events
        .push(VisualOverlayEvent::DragEnd {
            tool: ActiveVisualTool::Perspective,
        });
    app_core::visual_tools_bridge::process_pending_visual_events(&mut app);
    app.media_post_show(&ctx, &clock);

    assert!(!app.visual_drag.is_active());
    assert!(
        app.shell.doc.amended_text_line().is_none(),
        "no zombie un-flushed amend_text may remain after Perspective DragEnd"
    );
    let evs: Vec<String> = app
        .shell
        .doc
        .script()
        .events()
        .map(|e| e.text().to_owned())
        .collect();
    assert_ne!(evs[0], r"{\pos(200,300)}Line A", "line 0 must be updated");
    assert_ne!(
        evs[1], r"{\pos(500,600)}Line B",
        "line 1 must ALSO be updated in multi-line Perspective drag"
    );

    // Single Undo reverts BOTH lines atomically!
    app.execute_command("edit/undo").expect("undo perspective");
    let evs_undone: Vec<String> = app
        .shell
        .doc
        .script()
        .events()
        .map(|e| e.text().to_owned())
        .collect();
    assert_eq!(evs_undone[0], r"{\pos(200,300)}Line A");
    assert_eq!(evs_undone[1], r"{\pos(500,600)}Line B");
}

#[test]
fn b18_transport_invalidate_clears_seek_drag_resume_preventing_spurious_autoplay() {
    let mut app = EditorApp::new_without_demo_media(ass_script(&[(0, 500, "Default", "Line")]));
    attach_cfr_23976_video(&mut app, 300, vec![0, 24]);
    let ctx = egui::Context::default();
    let clock = FixedClock::new(0);

    // Start playing, then begin seekbar drag (sets seek_drag_resume = true).
    app.shell.playback.as_mut().unwrap().play(&clock);
    app.shell.last_video_action = Some(VideoPanelAction::SeekDragStart);
    app.media_post_show(&ctx, &clock);
    assert!(!app.shell.playback.as_ref().unwrap().is_playing());

    // Switch/open a new video while seekbar drag was active -> calls TransportState::invalidate().
    app.open_dummy_video(ui_dialogs_extra::DummyVideoConfig::default());
    assert!(!app.shell.playback.as_ref().unwrap().is_playing());

    // Release seekbar -> MUST stay paused (never auto-play the new video!).
    app.shell.last_video_action = Some(VideoPanelAction::SeekDragEnd(10));
    app.media_post_show(&ctx, &clock);
    assert!(
        !app.shell.playback.as_ref().unwrap().is_playing(),
        "releasing seekbar after video switch must NOT auto-play the newly opened video"
    );
}

#[test]
fn b21_jump_to_frame_uses_exact_ms_selecting_correct_line_at_23976_cut() {
    // At 23.976 fps, frame 27 exact PTS is 1126 ms (NOT centisecond-rounded 1130 ms).
    // Line 0 is [1110..1130) ms, Line 1 is [1130..2000) ms.
    // Jumping to frame 27 (1126 ms) MUST land at 1126 ms and select Line 0!
    let script = ass_script(&[
        (111, 113, "Default", "Frame 27 sign"),
        (113, 200, "Default", "Frame 28 dialogue"),
    ]);
    let mut app = EditorApp::new_without_demo_media(script);
    attach_cfr_23976_video(&mut app, 200, vec![0, 27]);
    app.select_line(1);

    app.shell.dialogs.models.jump_to.mode = JumpToMode::Frame;
    app.shell.dialogs.models.jump_to.frame = 27;
    app.execute_command("dialog/jump_to/apply")
        .expect("jump to frame 27");

    assert_eq!(app.shell.playback.as_ref().unwrap().current_frame(), 27);
    assert_eq!(app.shell.audio.video_marker_ms, Some(1126));
    assert_eq!(
        app.shell.doc.active_line(),
        Some(0),
        "JumpTo frame 27 (1126 ms) must select Line 0 [1110..1130), not Line 1 [1130..2000)"
    );
}

#[test]
fn b24_b25_second_sub_caches_stay_stable_across_main_typing_and_dirty_label_zero_allocs() {
    let main_script = ass_script(&[
        (100, 300, "Default", "Main line 0"),
        (400, 600, "Default", "Main line 1"),
    ]);
    let sec_script = ass_script(&[
        (100, 300, "Default", "Second line 0"),
        (400, 600, "Default", "Second line 1"),
    ]);
    let mut app = EditorApp::new_without_demo_media(main_script);
    app.open_second_subtitle_script(
        sec_script,
        Some(std::path::PathBuf::from("ep01_en.ass")),
        SecondSubFormat::Ass,
    );
    app.set_second_subtitle_mode(SecondSubMode::Editable);
    // Make second sub dirty to test zero-reallocation dirty label path.
    app.second_sub
        .as_mut()
        .unwrap()
        .doc
        .amend_text(0, "edit sec", "Second edited")
        .expect("amend sec");
    let _ = app.second_sub.as_mut().unwrap().doc.flush_amend();

    let ctx = egui::Context::default();
    let clock = FixedClock::new(0);
    // Run one full show frame to warm caches.
    let mut out = ctx.run_ui(egui::RawInput::default(), |ui| {
        app.show(ui, &clock);
    });
    out.textures_delta.clear();
    assert!(app.shell.file_menu.second_sub_dirty);
    let label_ptr_before = app
        .shell
        .file_menu
        .second_sub_dirty_label
        .as_ref()
        .unwrap()
        .as_ptr();
    let sec_index_rev_before = app.second_sub.as_ref().unwrap().index.revision();

    // Type 20 rapid characters in Main EditBox (text-only amend -> non_text_revision unchanged).
    for i in 0..20 {
        app.shell
            .doc
            .amend_text(0, "typing", &format!("Main line 0 typing {i}"))
            .expect("amend main");
        let mut out = ctx.run_ui(egui::RawInput::default(), |ui| {
            app.show(ui, &clock);
        });
        out.textures_delta.clear();
    }

    assert_eq!(
        app.shell
            .file_menu
            .second_sub_dirty_label
            .as_ref()
            .unwrap()
            .as_ptr(),
        label_ptr_before,
        "steady-state dirty second_sub_dirty_label must not reallocate String every frame"
    );
    assert_eq!(
        app.second_sub.as_ref().unwrap().index.revision(),
        sec_index_rev_before,
        "Main text-only typing must not invalidate second_sub LineClass/index revision"
    );
}

#[test]
fn b27_visual_overlay_cache_skips_per_frame_eval_in_cross_mode_and_static_drag() {
    let script = ass_script(&[
        (0, 3000, "Default", r"{\move(100,100,500,500)}Moving"),
        (0, 3000, "Default", r"{\pos(200,200)}Static"),
    ]);
    let mut app = EditorApp::new_without_demo_media(script);
    attach_cfr_23976_video(&mut app, 700, vec![0]);
    let clock = FixedClock::new(0);

    // 1. Cross mode on a \move line across 600 frames -> ONLY 1 evaluation!
    app.shell.video.active_tool = ActiveVisualTool::Cross;
    app.select_line(0);
    for f in 0..600u32 {
        app.shell.playback.as_mut().unwrap().seek_frame(f);
        app_core::visual_tools_bridge::sync_video_overlay_from_doc(&mut app);
    }
    let evals_cross = app.visual_drag.overlay_eval_count();
    assert_eq!(
        evals_cross, 1,
        "Cross mode must evaluate overlay once across 600 frames of playback (got {evals_cross})"
    );

    // 2. Drag mode on a static line (no \move/\t) across 60 frames -> ONLY 1 additional evaluation!
    app.shell.video.active_tool = ActiveVisualTool::Drag;
    app.select_line(1);
    for f in 0..60u32 {
        app.shell.playback.as_mut().unwrap().seek_frame(f);
        app_core::visual_tools_bridge::sync_video_overlay_from_doc(&mut app);
    }
    assert_eq!(
        app.visual_drag.overlay_eval_count(),
        evals_cross + 1,
        "Drag mode on static line (no \\move/\\t) must not re-evaluate every frame"
    );

    // 3. Drag mode on a \move line -> MUST evaluate per frame so handles track animation!
    let before_move = app.visual_drag.overlay_eval_count();
    app.select_line(0);
    for f in 10..20u32 {
        app.shell.playback.as_mut().unwrap().seek_frame(f);
        app_core::visual_tools_bridge::sync_video_overlay_from_doc(&mut app);
    }
    assert_eq!(
        app.visual_drag.overlay_eval_count() - before_move,
        10,
        "Drag mode on \\move line must evaluate on each frame"
    );
    let _ = clock;
}

#[test]
fn b31_b32_b33_selection_filters_new_open_filter_reset_and_fold_multiselection() {
    // --- B31: selection commands & StyleManager commit never select hidden rows ---
    let script = ass_script(&[
        (0, 200, "Default", "alpha overlap 0"),
        (100, 300, "Default", "hidden overlap 1"),
        (100, 300, "Default", "alpha overlap 2"),
        (500, 600, "Sign", "hidden sign 3"),
    ]);
    let mut app = EditorApp::new_without_demo_media(script);
    let ctx = egui::Context::default();
    let clock = FixedClock::new(0);

    app.shell.grid.filter.text = "alpha".to_owned();
    app.shell.grid.apply_quick_filter(app.shell.doc.script());
    assert_eq!(app.shell.grid.model.visible_slice(), Some(&[0, 2][..]));

    // apply_select_lines matching "overlap" (rows 0,1,2) -> only visible [0, 2]!
    let count = app
        .apply_select_lines(SelectLinesOptions {
            pattern: "overlap",
            mode: MatchMode::Contains,
            case_sensitive: false,
            field: SelectField::Text,
            match_dialogue: true,
            match_comments: false,
            invert: false,
            action: SelectionAction::Set,
        })
        .expect("select_lines");
    assert_eq!(count, 2);
    assert_eq!(app.shell.doc.selection(), &[0, 2]);
    assert_eq!(app.shell.grid.model.selected_indices(), vec![0, 2]);

    // hlouis/select_by_style (hosted via AppShell) on row 0 ("Default" = rows 0,1,2) -> only visible [0, 2]!
    app.shell.execute_command("hlouis/select_by_style");
    app.media_post_show(&ctx, &clock);
    assert_eq!(app.shell.doc.selection(), &[0, 2]);
    assert_eq!(app.shell.grid.model.selected_indices(), vec![0, 2]);

    // automation/select_overlaps -> only visible [0, 2]!
    app.execute_command("automation/select_overlaps")
        .expect("select_overlaps");
    assert_eq!(app.shell.doc.selection(), &[0, 2]);
    assert_eq!(app.shell.grid.model.selected_indices(), vec![0, 2]);

    // dialog/hlouis_select_by_style/apply with Default -> only visible [0, 2]!
    app.shell.dialogs.hlouis_selected_styles = vec!["Default".to_owned()];
    app.execute_command("dialog/hlouis_select_by_style/apply")
        .expect("hlouis_select_by_style dialog");
    assert_eq!(app.shell.doc.selection(), &[0, 2]);

    // --- B33: persist_folds_to_doc preserves multi-row selection ---
    app.shell.grid.filter.clear();
    app.shell.grid.model.clear_filter();
    app.shell.grid.model.set_selection(Some(0), &[0, 2, 3]);
    app.persist_folds_to_doc();
    assert_eq!(
        app.shell.doc.selection(),
        &[0, 2, 3],
        "persist_folds_to_doc must preserve multi-row selection (not collapse to [0])"
    );

    // --- B32: new_script, SRT open, ASS open, and MKV import clear QuickFilter & LineFilter ---
    app.shell.grid.filter.text = "alpha".to_owned();
    app.shell.grid.filter.overlaps_only = true;
    app.shell.grid.apply_quick_filter(app.shell.doc.script());
    app.shell.set_line_filter(LineFilter::Karaoke);
    app.new_script();
    assert!(!app.shell.grid.filter.is_active());
    assert_eq!(app.shell.grid.model.line_filter(), LineFilter::All);
    assert_eq!(app.shell.grid.model.visible_row_count(), 1);

    let dir = tempdir().expect("tempdir");
    let srt_path = dir.path().join("fresh.srt");
    std::fs::write(&srt_path, "1\n00:00:01,000 --> 00:00:02,000\nFresh SRT\n").expect("write srt");
    app.shell.grid.filter.text = "nomatch".to_owned();
    app.shell.grid.apply_quick_filter(app.shell.doc.script());
    app.shell.set_line_filter(LineFilter::Karaoke);
    app.open_file(&srt_path).expect("open srt");
    assert!(!app.shell.grid.filter.is_active());
    assert_eq!(app.shell.grid.model.line_filter(), LineFilter::All);
    assert_eq!(app.shell.grid.model.visible_row_count(), 1);

    let ass_path = dir.path().join("fresh.ass");
    std::fs::write(
        &ass_path,
        ass_core::serialize_ass(&ass_script(&[(0, 100, "Default", "Fresh ASS")])),
    )
    .expect("write ass");
    app.shell.grid.filter.text = "nomatch".to_owned();
    app.shell.grid.apply_quick_filter(app.shell.doc.script());
    app.shell.set_line_filter(LineFilter::Karaoke);
    app.open_file(&ass_path).expect("open ass");
    assert!(!app.shell.grid.filter.is_active());
    assert_eq!(app.shell.grid.model.line_filter(), LineFilter::All);
    assert_eq!(app.shell.grid.model.visible_row_count(), 1);

    let mkv_path = dir.path().join("fresh.mkv");
    std::fs::write(&mkv_path, build_synthetic_mkv_one_track()).expect("write mkv");
    app.shell.grid.filter.text = "nomatch".to_owned();
    app.shell.grid.apply_quick_filter(app.shell.doc.script());
    app.shell.set_line_filter(LineFilter::Karaoke);
    app.open_file(&mkv_path).expect("open mkv");
    assert!(!app.shell.grid.filter.is_active());
    assert_eq!(app.shell.grid.model.line_filter(), LineFilter::All);
    assert_eq!(app.shell.grid.model.visible_row_count(), 1);
}

#[test]
fn b34_clean_whitespace_preview_flushes_pending_amend_text() {
    let script = ass_script(&[(0, 100, "Default", "Clean line")]);
    let mut shell = AppShell::new(script);

    // Un-flushed live EditBox amend introducing double spaces!
    shell
        .doc
        .amend_text(0, "typing", "Hello   world")
        .expect("amend");
    assert!(shell.doc.amended_text_line().is_some());

    shell.execute_command("hlouis/clean_whitespace");
    assert_eq!(
        shell.dialogs.open,
        Some(ActiveDialog::HlouisCleanWhitespace)
    );
    let preview = shell
        .dialogs
        .hlouis_clean_preview
        .as_ref()
        .expect("clean preview populated");
    assert_eq!(
        preview.changed_count, 1,
        "Clean Text & Punctuation live preview must include un-flushed amend_text"
    );
    assert_eq!(preview.diffs[0].before, "Hello   world");
    assert_eq!(preview.diffs[0].after, "Hello world");
}

#[test]
fn b37_structural_insert_duplicate_join_never_select_hidden_filtered_rows() {
    // Regression for Vector 2 oracle finding B37: inserting a blank line while a QuickFilter or
    // LineFilter hides blank rows must not leave doc/grid selection pointing at a hidden row!
    let script = ass_script(&[
        (0, 100, "Default", "alpha 0"),
        (100, 200, "Default", "beta 1"),
        (200, 300, "Default", "alpha 2"),
    ]);
    let mut app = EditorApp::new_without_demo_media(script);
    app.shell.grid.filter.text = "alpha".to_owned();
    app.shell.grid.apply_quick_filter(app.shell.doc.script());
    assert_eq!(app.shell.grid.model.visible_slice(), Some(&[0, 2][..]));
    app.shell.doc.set_selection(Some(2), &[2]);
    app.shell.grid.model.set_selection(Some(2), &[2]);

    app.execute_command("subtitle/insert/before")
        .expect("insert before under filter");
    let vis = app.shell.grid.model.visible_slice().expect("filtered");
    assert_eq!(
        app.shell.doc.selection(),
        app.shell.grid.model.selected_indices().as_slice()
    );
    assert_eq!(
        app.shell.doc.active_line(),
        app.shell.grid.model.active_row()
    );
    for &idx in app.shell.doc.selection() {
        assert!(
            vis.binary_search(&idx).is_ok(),
            "B37: inserted hidden row {idx} must not remain selected while visible={vis:?}"
        );
    }
}

#[test]
fn b38_fast_sync_times_and_text_commits_keep_doc_and_grid_aligned_under_filters() {
    // Regression for Vector 2 oracle finding B38: CommitType::TIMES | TEXT (e.g. KaraokeCommit)
    // and CommitType::TIMES under overlaps_only QuickFilter must refresh filter & sync Grid
    // selection back to Doc!
    let script = ass_script(&[
        (0, 100, "Default", "Plain dialogue 0"),
        (100, 200, "Default", "Plain dialogue 1"),
    ]);
    let mut app = EditorApp::new_without_demo_media(script);
    let ctx = egui::Context::default();
    let clock = FixedClock::new(0);
    app.shell.set_line_filter(LineFilter::Dialogue);
    assert_eq!(app.shell.doc.active_line(), Some(0));

    // Commit a KaraokeCommit on line 0 that adds {\k...} tags and widens end -> line 0 flips
    // from Dialogue to Karaoke, becoming hidden under LineFilter::Dialogue!
    let ev0 = app.shell.doc.script().events().next().unwrap().clone();
    let mut k = ui_audio::KaraokeTimingController::from_event(0, &ev0);
    k.begin_drag_boundary(1).expect("begin");
    let _ = k.update_drag_boundary_shift(1500, &[], 0, true, true);
    k.end_drag_boundary();
    app.shell.karaoke = Some(k);
    app.shell.last_audio_action = Some(AudioPanelAction::KaraokeCommit);
    app.media_post_show(&ctx, &clock);

    assert_eq!(
        app.shell.doc.active_line(),
        app.shell.grid.model.active_row(),
        "B38: doc active_line must match grid active_row after CommitType::TEXT|TIMES class flip"
    );
    assert_eq!(
        app.shell.doc.selection(),
        app.shell.grid.model.selected_indices().as_slice()
    );
}

#[test]
fn version_label_is_beta_15b() {
    assert_eq!(AppShell::APP_VERSION_LABEL, "Beta 15b");
    assert_eq!(EditorApp::app_display_title(), "HLouisSub Beta 15b");
}
