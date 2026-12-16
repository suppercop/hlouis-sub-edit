//! Cross-crate Wave 14 Shard 6B glue integration regression tests covering every wired
//! `BOTH` boundary (`#31`, `#49`, `#50`, `#53`, `#57`, `#61`, `#69`, `#80`, `#93`, `#94`,
//! `#116`, `#123`, `#124`, `#126`, `#131`, `#136`, `#152`, `#157`, `#181`, `#184`, `#188`).

#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use app_core::EditorApp;
use app_core::media::{
    AudioProvider, FileDialogs, FontProvider, FontProviderFactory, PickKind, RawFrameSource,
    VideoProvider, VideoSupplierAdapter,
};
use ass_core::{AssEvent, AssTime, ScriptFile, Section, parse_ass, serialize_ass};
use audio_peaks::PeakBucket;
use commands::{HotkeyContext, KeyChord};
use edit_ops::SortKey;
use keyframes::Timecodes;
use playback::Clock;
use second_sub::SecondSubFormat;
use tempfile::tempdir;
use ui_dialogs::ActiveDialog;
use ui_dialogs_extra::FontsCollectorMode;
use ui_video::{VideoFrameSupplier, VideoPanelAction};

struct StepClock(u64);
impl Clock for StepClock {
    fn now_ns(&self) -> u64 {
        self.0
    }
}

fn pump_frame(app: &mut EditorApp, ctx: &egui::Context, ns: u64) {
    let mut out = ctx.run_ui(
        egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::Vec2::new(1280.0, 800.0),
            )),
            ..Default::default()
        },
        |ui| app.show(ui, &StepClock(ns)),
    );
    out.textures_delta.clear();
}

struct MockSavePicker {
    save_path: Option<PathBuf>,
    saved_names: Arc<std::sync::Mutex<Vec<String>>>,
}

impl FileDialogs for MockSavePicker {
    fn pick_file(&mut self, _kind: PickKind) -> Option<PathBuf> {
        None
    }
    fn pick_save(&mut self, suggested_name: &str) -> Option<PathBuf> {
        self.saved_names
            .lock()
            .expect("lock")
            .push(suggested_name.to_owned());
        self.save_path.take()
    }
}

fn encode_id(element_id: u32, out: &mut Vec<u8>) {
    let bytes = element_id.to_be_bytes();
    let first = bytes.iter().position(|&b| b != 0).unwrap_or(3);
    out.extend_from_slice(&bytes[first..]);
}

fn encode_vint(val: u64, out: &mut Vec<u8>) {
    if val < 0x7F {
        #[allow(clippy::cast_possible_truncation)]
        out.push(0x80 | (val as u8));
    } else if val < 0x3FFF {
        #[allow(clippy::cast_possible_truncation)]
        {
            out.push(0x40 | ((val >> 8) as u8));
            out.push((val & 0xFF) as u8);
        }
    } else {
        #[allow(clippy::cast_possible_truncation)]
        {
            out.push(0x20 | ((val >> 16) as u8));
            out.push(((val >> 8) & 0xFF) as u8);
            out.push((val & 0xFF) as u8);
        }
    }
}

fn elem(element_id: u32, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    encode_id(element_id, &mut out);
    encode_vint(payload.len() as u64, &mut out);
    out.extend_from_slice(payload);
    out
}

fn elem_uint(element_id: u32, val: u64) -> Vec<u8> {
    let bytes = val.to_be_bytes();
    let first = bytes.iter().position(|&b| b != 0).unwrap_or(7);
    elem(element_id, &bytes[first..])
}

fn elem_str(element_id: u32, s: &str) -> Vec<u8> {
    elem(element_id, s.as_bytes())
}

fn build_multi_track_mkv(track_count: u64, cluster_count: usize) -> Vec<u8> {
    let mut ebml_body = Vec::new();
    ebml_body.extend(elem_str(0x4282, "matroska"));
    let ebml = elem(0x1A45_DFA3, &ebml_body);
    let info = elem(0x1549_A966, &elem_uint(0x002A_D7B1, 1_000_000));

    let mut tracks_body = Vec::new();
    for i in 1..=track_count {
        let mut entry = Vec::new();
        entry.extend(elem_uint(0xD7, i));
        entry.extend(elem_uint(0x83, 0x11));
        entry.extend(elem_str(0x86, "S_TEXT/UTF8"));
        entry.extend(elem_str(0x22_B59C, if i == 1 { "eng" } else { "vie" }));
        entry.extend(elem_str(0x536E, &format!("SubTrack {i}")));
        tracks_body.extend(elem(0xAE, &entry));
    }
    let tracks = elem(0x1654_AE6B, &tracks_body);

    let mut seg_body = Vec::new();
    seg_body.extend(info);
    seg_body.extend(tracks);

    for c in 0..cluster_count {
        let mut cluster_body = Vec::new();
        let ts_ms = (c as u64) * 1_000;
        cluster_body.extend(elem_uint(0xE7, ts_ms));
        for tr in 1..=track_count {
            let mut blk = Vec::new();
            encode_vint(tr, &mut blk);
            blk.extend_from_slice(&0i16.to_be_bytes());
            blk.push(0x80);
            blk.extend_from_slice(format!("Track{tr} Line{}", c + 1).as_bytes());
            let mut group = Vec::new();
            group.extend(elem(0xA1, &blk));
            group.extend(elem_uint(0x9B, 900));
            cluster_body.extend(elem(0xA0, &group));
        }
        seg_body.extend(elem(0x1F43_B675, &cluster_body));
    }

    let seg = elem(0x1853_8067, &seg_body);
    let mut file = Vec::new();
    file.extend(ebml);
    file.extend(seg);
    file
}

fn attached_fonts_count(script: &ScriptFile) -> usize {
    script
        .sections
        .iter()
        .find_map(|s| match s {
            Section::Fonts(raw) => Some(
                raw.lines
                    .iter()
                    .filter(|l| l.starts_with("fontname:"))
                    .count(),
            ),
            _ => None,
        })
        .unwrap_or(0)
}

fn wait_macro_idle(app: &mut EditorApp, ctx: &egui::Context, ns: u64) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline && app.automation.active_runner.is_some() {
        pump_frame(app, ctx, ns);
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn glue_31_background_macro_runs_nonblocking_cancels_and_wakes_ui() {
    let dir = tempdir().expect("tempdir");
    let autoload = dir.path().join("autoload");
    fs::create_dir_all(&autoload).expect("mkdir");
    fs::write(
        autoload.join("01_bg_glue.lua"),
        r#"
script_name = "BG Glue"
aegisub.register_macro("Tools/BG Apply", "Edits quickly", function(subs, sel)
    aegisub.progress.title("BG Work")
    aegisub.progress.task("Applying")
    aegisub.progress.set(50)
    local idx = sel[1]
    local l = subs[idx]
    l.text = "Background Applied"
    subs[idx] = l
end)
aegisub.register_macro("Tools/BG Spin", "Waits for cancel", function(subs, sel)
    aegisub.progress.title("BG Spin")
    aegisub.progress.task("Spinning")
    for i = 1, 200000 do
        aegisub.progress.set((i % 100))
        if aegisub.progress.is_cancelled() then
            aegisub.cancel()
        end
    end
end)
"#,
    )
    .expect("write lua");

    let mut script = ScriptFile::new_default();
    script
        .ensure_events_section_mut()
        .push_event(AssEvent::dialogue(
            AssTime::ZERO,
            AssTime::from_cs(200),
            "Before".to_owned(),
        ));
    let mut app = EditorApp::new_without_demo_media(script);
    app.shell.headless_no_rfd = true;
    app.shell.doc.set_selection(Some(0), &[0]);
    app.shell.settings.automation.autoload_dirs = vec![autoload.to_string_lossy().into_owned()];
    app.apply_settings_to_shell();

    let ctx = egui::Context::default();
    pump_frame(&mut app, &ctx, 1_000_000);
    app_core::automation_bridge::on_automation_menu_open(&mut app);

    let spin_id = app
        .shell
        .automation_macros
        .iter()
        .find(|m| m.menu_path.ends_with("BG Spin"))
        .expect("BG Spin")
        .macro_id
        .clone();
    let apply_id = app
        .shell
        .automation_macros
        .iter()
        .find(|m| m.menu_path.ends_with("BG Apply"))
        .expect("BG Apply")
        .macro_id
        .clone();

    // 1. Start slow spin macro -> must return non-blockingly and expose auto_running_macro.
    app.shell.pending_automation_macro_id = Some(spin_id);
    app.execute_command("automation/run_macro")
        .expect("start bg spin");
    assert!(
        app.automation.active_runner.is_some(),
        "slow macro must execute in BackgroundMacroRunner instead of blocking UI thread"
    );
    assert!(app.shell.auto_running_macro.is_some());

    // Cancel via host command `"automation/cancel_running"`.
    app.execute_command("automation/cancel_running")
        .expect("cancel running");
    wait_macro_idle(&mut app, &ctx, 2_000_000);
    assert!(
        app.automation.active_runner.is_none(),
        "cancelled macro runner must settle promptly"
    );
    assert!(app.shell.auto_running_macro.is_none());
    assert_eq!(app.shell.doc.undo_len(), 0);

    // 2. Run fast edit macro -> completes on background thread with atomic Undo.
    app.shell.pending_automation_macro_id = Some(apply_id);
    app.execute_command("automation/run_macro")
        .expect("start bg apply");
    wait_macro_idle(&mut app, &ctx, 3_000_000);
    assert!(app.automation.active_runner.is_none());
    assert_eq!(
        app.shell.doc.script().events().next().expect("line").text(),
        "Background Applied"
    );
    assert_eq!(app.shell.doc.undo_len(), 1);
    app.execute_command("edit/undo").expect("undo");
    assert_eq!(
        app.shell.doc.script().events().next().expect("line").text(),
        "Before"
    );
}

struct MultiFontProvider {
    files: BTreeMap<String, PathBuf>,
    started: Option<Arc<AtomicBool>>,
    gate: Option<Arc<AtomicBool>>,
}

impl FontProvider for MultiFontProvider {
    fn has_font(&self, family: &str) -> bool {
        if let Some(ref s) = self.started {
            s.store(true, Ordering::Release);
        }
        if let Some(ref g) = self.gate {
            let dl = Instant::now() + Duration::from_secs(2);
            while !g.load(Ordering::Acquire) && Instant::now() < dl {
                std::thread::sleep(Duration::from_millis(2));
            }
        }
        self.files.contains_key(&family.to_ascii_lowercase())
    }
    fn available_fonts(&self) -> Vec<String> {
        self.files.keys().cloned().collect()
    }
    fn font_file(&self, family: &str, _weight: u16, _italic: bool) -> Option<PathBuf> {
        self.files.get(&family.to_ascii_lowercase()).cloned()
    }
    fn worker_factory(&self) -> Option<FontProviderFactory> {
        let cloned = self.files.clone();
        let started = self.started.clone();
        let gate = self.gate.clone();
        Some(Box::new(move || {
            Some(Box::new(MultiFontProvider {
                files: cloned,
                started,
                gate,
            }))
        }))
    }
}

#[test]
fn glue_49_and_152_fonts_collector_single_undo_multi_attach_and_cancel() {
    let dir = tempdir().expect("tempdir");
    let f1 = dir.path().join("AlphaFont.ttf");
    let f2 = dir.path().join("BetaFont.ttf");
    fs::write(&f1, b"FAKE_TTF_ALPHA_BYTES").expect("write f1");
    fs::write(&f2, b"FAKE_TTF_BETA_BYTES").expect("write f2");

    let mut files = BTreeMap::new();
    files.insert("alphafont".to_owned(), f1);
    files.insert("betafont".to_owned(), f2);

    let raw = "[Script Info]\nScriptType: v4.00+\n\n[V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\nStyle: StyleA,AlphaFont,20,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1\nStyle: StyleB,BetaFont,20,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:01.00,0:00:02.00,StyleA,,0,0,0,,Hello\nDialogue: 0,0:00:02.00,0:00:03.00,StyleB,,0,0,0,,World\n";

    // 1. Mid-flight cancellation via file/fonts_collector/cancel cancels cleanly without attaching (#152).
    let started = Arc::new(AtomicBool::new(false));
    let gate = Arc::new(AtomicBool::new(false));
    let mut app = EditorApp::new_without_demo_media(parse_ass(raw).value);
    app.shell.headless_no_rfd = true;
    app.fonts = Box::new(MultiFontProvider {
        files: files.clone(),
        started: Some(Arc::clone(&started)),
        gate: Some(Arc::clone(&gate)),
    });
    app.shell.fonts_check.mode = FontsCollectorMode::AttachToSubtitles;
    let ctx = egui::Context::default();

    app.shell
        .pending_commands
        .push("file/fonts_collector/start".to_owned());
    pump_frame(&mut app, &ctx, 50);
    let wait_start = Instant::now() + Duration::from_secs(2);
    while !started.load(Ordering::Acquire) && Instant::now() < wait_start {
        std::thread::sleep(Duration::from_millis(2));
    }
    app.shell
        .pending_commands
        .push("file/fonts_collector/cancel".to_owned());
    pump_frame(&mut app, &ctx, 75);
    assert!(app.shell.fonts_check.cancel_requested);
    gate.store(true, Ordering::Release);

    let deadline1 = Instant::now() + Duration::from_secs(5);
    loop {
        pump_frame(&mut app, &ctx, 100);
        if !app.shell.fonts_check.running {
            break;
        }
        assert!(Instant::now() < deadline1, "fonts cancel timed out");
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(!app.shell.fonts_check.running);
    assert_eq!(app.shell.doc.undo_len(), 0);
    assert_eq!(attached_fonts_count(app.shell.doc.script()), 0);

    // 2. Uncancelled multi-font attach commits BOTH fonts in ONE atomic Undo step (#49).
    app.fonts = Box::new(MultiFontProvider {
        files,
        started: None,
        gate: None,
    });
    app.shell.fonts_check.cancel_requested = false;
    app.shell
        .pending_commands
        .push("file/fonts_collector/start".to_owned());
    let deadline2 = Instant::now() + Duration::from_secs(5);
    loop {
        pump_frame(&mut app, &ctx, 200);
        if !app.shell.fonts_check.running {
            break;
        }
        assert!(Instant::now() < deadline2, "fonts attach timed out");
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(!app.shell.fonts_check.running);
    assert_eq!(
        app.shell.doc.undo_len(),
        1,
        "multi-font attach via build_attach_many_command must produce 1 Undo step"
    );
    assert_eq!(attached_fonts_count(app.shell.doc.script()), 2);

    // 1 Undo removes BOTH fonts cleanly.
    app.execute_command("edit/undo").expect("undo");
    assert_eq!(attached_fonts_count(app.shell.doc.script()), 0);
}

#[test]
fn glue_50_and_53_nonblocking_mkv_preview_import_warnings_and_separate_scripts() {
    use ui_mkv_import::MultiTrackMode::SeparateScripts;

    let dir = tempdir().expect("tempdir");
    let mkv_path = dir.path().join("multi3.mkv");
    let (track_numbers, expected_texts) = prepare_three_track_fixture(&mkv_path);

    let mut primary = ScriptFile::new_default();
    primary
        .ensure_events_section_mut()
        .push_event(AssEvent::dialogue(
            AssTime::ZERO,
            AssTime::from_cs(100),
            "keep primary",
        ));
    let mut secondary = primary.clone();
    secondary
        .ensure_events_section_mut()
        .push_event(AssEvent::dialogue(
            AssTime::from_cs(100),
            AssTime::from_cs(200),
            "keep secondary",
        ));
    let dir_path = dir.path();
    let primary_path = dir_path.join("existing-primary.ass");
    let secondary_path = dir_path.join("existing-secondary.ass");
    let mut app = EditorApp::new_without_demo_media(primary.clone());
    app.current_path = Some(primary_path.clone());
    app.shell.file_menu.recent_files.push(primary_path.clone());
    app.open_second_subtitle_script(
        secondary.clone(),
        Some(secondary_path.clone()),
        SecondSubFormat::Ass,
    );
    app.shell.headless_no_rfd = true;
    let ctx = egui::Context::default();

    let old_main = app.shell.doc.instance_id();
    let old_secondary = app.second_sub.as_ref().unwrap().doc.instance_id();
    let assert_unmodified = |app: &EditorApp| {
        assert_eq!(app.shell.doc.instance_id(), old_main);
        assert_eq!(
            serialize_ass(app.shell.doc.script()),
            serialize_ass(&primary)
        );
        assert_eq!(app.current_path.as_ref(), Some(&primary_path));
        assert_eq!(
            app.shell.file_menu.recent_files.as_slice(),
            std::slice::from_ref(&primary_path)
        );
        let current_secondary = app
            .second_sub
            .as_ref()
            .expect("preserve existing secondary");
        assert_eq!(current_secondary.doc.instance_id(), old_secondary);
        assert_eq!(
            serialize_ass(current_secondary.doc.script()),
            serialize_ass(&secondary)
        );
        assert_eq!(current_secondary.path.as_ref(), Some(&secondary_path));
    };

    assert_mkv_scan_and_preview(&mut app, &ctx, &mkv_path, track_numbers[1]);

    // 3. The host rejects an oversized request before any changes, irrespective of whether
    // it came from a direct caller or a queued UI action.
    for row in app.shell.mkv_dialog.picker.rows_mut() {
        row.selected = true;
    }
    app.shell.mkv_dialog.multi_mode = SeparateScripts;
    let sync_error = app
        .import_selected_mkv_tracks()
        .expect_err("sync Separate must reject three");
    assert!(sync_error.to_string().contains("at most 2"), "{sync_error}");
    assert_unmodified(&app);

    app.shell.pending_mkv_import = Some((track_numbers.clone(), SeparateScripts));
    let async_error = app_core::mkv_host::start_mkv_import_job(&mut app)
        .expect_err("async Separate must reject three before creating a worker");
    assert!(
        async_error.to_string().contains("at most 2"),
        "{async_error}"
    );
    assert!(!app.shell.mkv_dialog.in_progress);
    assert_unmodified(&app);

    // 4. Cancel a valid, asynchronously running job before its worker result is applied.
    app.shell.pending_mkv_import = Some((track_numbers[..2].to_vec(), SeparateScripts));
    app_core::mkv_host::start_mkv_import_job(&mut app).expect("start two-track import");
    app_core::mkv_host::cancel_mkv_jobs(&mut app);
    app_core::mkv_host::poll_mkv_jobs(&mut app);
    assert!(!app.shell.mkv_dialog.in_progress);
    assert!(app.shell.mkv_dialog.cancel_flag.load(Ordering::Relaxed));
    assert_unmodified(&app);

    assert_mkv_retry_and_merge(&mut app, &ctx, &mkv_path, track_numbers, expected_texts);
}

fn prepare_three_track_fixture(mkv_path: &Path) -> (Vec<u64>, Vec<Vec<String>>) {
    let mkv = match std::env::var_os("HLOUIS_F05_TEST_MKV") {
        Some(path) => fs::read(path).expect("read external three-track fixture"),
        None => build_multi_track_mkv(3, 2),
    };
    fs::write(mkv_path, &mkv).expect("write temporary mkv copy");
    let track_numbers: Vec<_> = mkv_subs::list_tracks(std::io::Cursor::new(&mkv))
        .expect("read fixture tracks")
        .into_iter()
        .filter(|track| track.track_type == mkv_subs::TrackType::Subtitle)
        .map(|track| track.number)
        .collect();
    assert_eq!(track_numbers.len(), 3, "fixture has three subtitle tracks");
    let mkv_import::ImportOutput::Separate(expected) = mkv_import::import_tracks(
        std::io::Cursor::new(&mkv),
        &track_numbers,
        mkv_import::MultiTrackMode::SeparateScripts,
    )
    .expect("read all fixture subtitles") else {
        panic!("expected separate tracks");
    };
    let expected_texts: Vec<_> = expected
        .iter()
        .map(|(_, script)| event_texts(script))
        .collect();
    (track_numbers, expected_texts)
}

fn assert_mkv_scan_and_preview(
    app: &mut EditorApp,
    ctx: &egui::Context,
    mkv_path: &Path,
    preview_track: u64,
) {
    // 1. Background scan opens MkvImport cleanly and populates 3 tracks.
    app_core::mkv_host::start_mkv_scan_job(app, mkv_path);
    assert_eq!(app.shell.dialogs.open, Some(ActiveDialog::MkvImport));
    assert!(app.shell.mkv_dialog.in_progress);
    let dl1 = Instant::now() + Duration::from_secs(5);
    while Instant::now() < dl1 && app.shell.mkv_dialog.in_progress {
        pump_frame(app, ctx, 1_000);
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(!app.shell.mkv_dialog.in_progress);
    assert_eq!(app.shell.mkv_dialog.picker.rows().len(), 3);

    // 2. Non-blocking background preview request on track #2.
    app.shell.pending_mkv_preview_track = Some(preview_track);
    app.shell
        .pending_commands
        .push("mkv/request_preview".to_owned());
    let dl2 = Instant::now() + Duration::from_secs(5);
    while Instant::now() < dl2
        && app.shell.mkv_dialog.picker.rows()[1]
            .preview_lines
            .is_empty()
    {
        pump_frame(app, ctx, 2_000);
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_ne!(app.shell.mkv_dialog.picker.rows()[1].preview_lines.len(), 0);
}

fn assert_mkv_retry_and_merge(
    app: &mut EditorApp,
    ctx: &egui::Context,
    mkv_path: &Path,
    track_numbers: Vec<u64>,
    expected_texts: Vec<Vec<String>>,
) {
    use ui_mkv_import::MultiTrackMode::SeparateScripts;

    // 5. Retry two through the async UI command path. Both tracks must arrive intact.
    app.shell.pending_mkv_import = Some((track_numbers[..2].to_vec(), SeparateScripts));
    "Ready".clone_into(&mut app.shell.status_message);
    app.shell.pending_commands.push("mkv/import".to_owned());
    app.media_post_show(ctx, &StepClock(2_500));
    assert!(app.shell.mkv_dialog.in_progress);
    assert!(
        !app.shell.status_message.contains("Imported"),
        "status must not claim Imported before worker finishes: {}",
        app.shell.status_message
    );

    let dl3 = Instant::now() + Duration::from_secs(5);
    while Instant::now() < dl3 && app.shell.mkv_dialog.in_progress {
        pump_frame(app, ctx, 3_000);
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(!app.shell.mkv_dialog.in_progress);
    assert!(app.shell.status_message.contains("Imported"));
    assert_eq!(event_texts(app.shell.doc.script()), expected_texts[0]);
    let second = app.second_sub.as_ref().expect("selected second track");
    assert_eq!(event_texts(second.doc.script()), expected_texts[1]);
    assert_eq!(second.mode, second_sub::SecondSubMode::Editable);
    assert!(app.shell.mkv_dialog.status_warning.is_none());

    // 6. One track still imports in Separate mode, without carrying over a secondary.
    app.open_mkv_subtitles(mkv_path).expect("reopen picker");
    app.shell.pending_mkv_import = Some((track_numbers[2..].to_vec(), SeparateScripts));
    app.import_selected_mkv_tracks()
        .expect("separate single track");
    assert_eq!(event_texts(app.shell.doc.script()), expected_texts[2]);
    assert!(app.second_sub.is_none());

    // 7. The capacity guard applies only to Separate, not Merge.
    app.open_mkv_subtitles(mkv_path).expect("reopen picker");
    app.shell.pending_mkv_import = Some((
        track_numbers,
        mkv_import::MultiTrackMode::MergeSeparateStyles,
    ));
    app.import_selected_mkv_tracks()
        .expect("merge three tracks");
    let mut actual = event_texts(app.shell.doc.script());
    let mut expected: Vec<_> = expected_texts.into_iter().flatten().collect();
    actual.sort_unstable();
    expected.sort_unstable();
    assert_eq!(actual, expected);
}

/// Returns the selected path to the same File > Open host command used on desktop.
struct OnceSubtitlePicker(Option<PathBuf>);

impl FileDialogs for OnceSubtitlePicker {
    fn pick_file(&mut self, kind: PickKind) -> Option<PathBuf> {
        assert!(matches!(kind, PickKind::Subtitles));
        self.0.take()
    }

    fn pick_save(&mut self, _suggested_name: &str) -> Option<PathBuf> {
        panic!("unexpected save picker")
    }
}

fn open_mkv_from_file_menu(app: &mut EditorApp, ctx: &egui::Context, path: PathBuf) {
    app.file_dialogs = Some(Box::new(OnceSubtitlePicker(Some(path))));
    app.shell.pending_commands.push("subtitle/open".to_owned());
    app.media_post_show(ctx, &StepClock(1_000));
}

fn wait_mkv_idle(app: &mut EditorApp) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while app.shell.mkv_dialog.in_progress {
        app_core::mkv_host::poll_mkv_jobs(app);
        assert!(Instant::now() < deadline, "MKV worker did not finish");
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn mkv_direct_open_mru_waits_for_successful_picker_import() {
    use mkv_import::MultiTrackMode::SeparateScripts;

    let dir = tempdir().expect("tempdir");
    let path = dir.path().join("direct.mkv");
    let backup = dir.path().join("direct.unavailable");
    fs::write(&path, build_multi_track_mkv(3, 2)).expect("write fixture");
    let mut app = EditorApp::new_without_demo_media(ScriptFile::new_default());
    let old_path = dir.path().join("old.ass");
    let older_path = dir.path().join("older.ass");
    let recent = vec![old_path, older_path];
    app.shell.file_menu.recent_files.clone_from(&recent);
    let origin = app.shell.doc.instance_id();
    let original = serialize_ass(app.shell.doc.script());
    let ctx = egui::Context::default();

    open_mkv_from_file_menu(&mut app, &ctx, path.clone());
    assert_eq!(app.shell.dialogs.open, Some(ActiveDialog::MkvImport));
    assert_eq!(app.shell.mkv_dialog.picker.rows().len(), 3);
    // Mirror the native Cancel button and dispatch its command.
    app.shell.dialogs.open = None;
    app.shell
        .pending_commands
        .push("mkv/cancel_reading".to_owned());
    app.media_post_show(&ctx, &StepClock(2_000));
    assert_eq!(app.shell.doc.instance_id(), origin);
    assert_eq!(serialize_ass(app.shell.doc.script()), original);
    assert_eq!(
        app.shell.file_menu.recent_files, recent,
        "cancelling a direct-open picker must not publish a Recent entry"
    );

    open_mkv_from_file_menu(&mut app, &ctx, path.clone());
    app.shell.pending_mkv_import = Some((vec![1, 2, 3], SeparateScripts));
    app_core::mkv_host::start_mkv_import_job(&mut app)
        .expect_err("three tracks in separate mode fail validation");
    assert_eq!(app.shell.file_menu.recent_files, recent);
    assert_eq!(app.shell.doc.instance_id(), origin);

    fs::rename(&path, &backup).expect("make the temp fixture unavailable for the worker");
    app.shell.pending_mkv_import = Some((vec![1, 2], SeparateScripts));
    app_core::mkv_host::start_mkv_import_job(&mut app).expect("start missing-source import");
    wait_mkv_idle(&mut app);
    assert!(app.shell.mkv_dialog.status_warning.is_some());
    assert_eq!(app.shell.file_menu.recent_files, recent);
    assert_eq!(app.shell.doc.instance_id(), origin);
    fs::rename(&backup, &path).expect("restore temp fixture");

    app.shell.pending_mkv_import = Some((vec![1, 2], SeparateScripts));
    app_core::mkv_host::start_mkv_import_job(&mut app).expect("start cancellable import");
    app_core::mkv_host::cancel_mkv_jobs(&mut app);
    app_core::mkv_host::poll_mkv_jobs(&mut app);
    assert_eq!(app.shell.file_menu.recent_files, recent);
    assert_eq!(app.shell.doc.instance_id(), origin);

    app.shell.pending_mkv_import = Some((vec![1, 2], SeparateScripts));
    app_core::mkv_host::start_mkv_import_job(&mut app).expect("start separate import");
    assert_eq!(app.shell.file_menu.recent_files, recent);
    wait_mkv_idle(&mut app);
    assert_ne!(app.shell.doc.instance_id(), origin);
    assert_eq!(
        event_texts(app.shell.doc.script()),
        ["Track1 Line1", "Track1 Line2"]
    );
    let second = app.second_sub.as_ref().expect("import second track");
    assert_eq!(
        event_texts(second.doc.script()),
        ["Track2 Line1", "Track2 Line2"]
    );
    let with_direct = [std::slice::from_ref(&path), &recent].concat();
    assert_eq!(app.shell.file_menu.recent_files, with_direct);

    // The explicit merge is an edit of Main, not a new session for Second.
    let merge = dir.path().join("merge.mks");
    fs::write(&merge, build_multi_track_mkv(3, 1)).expect("write merge fixture");
    assert_mkv_mru_main_merge_preserves_second(&mut app, &ctx, &merge, &with_direct);
}

fn assert_mkv_mru_main_merge_preserves_second(
    app: &mut EditorApp,
    ctx: &egui::Context,
    merge: &Path,
    previous_recent: &[PathBuf],
) {
    let second_snapshot = |app: &EditorApp| {
        let sec = app.second_sub.as_ref().expect("keep existing Second");
        (
            sec.doc.instance_id(),
            sec.path.clone(),
            sec.doc.path().map(Path::to_path_buf),
            serialize_ass(sec.doc.script()),
            sec.doc.is_dirty(),
            sec.doc.undo_len(),
            sec.doc.can_redo(),
        )
    };
    let second_before = second_snapshot(app);
    let main_before = serialize_ass(app.shell.doc.script());
    let earlier_undo_steps = app.shell.doc.undo_len();
    open_mkv_from_file_menu(app, ctx, merge.to_path_buf());
    assert_eq!(app.shell.file_menu.recent_files.as_slice(), previous_recent);
    app.shell.pending_mkv_import = Some((
        vec![1, 2, 3],
        mkv_import::MultiTrackMode::MergeSeparateStyles,
    ));
    assert_eq!(app.import_selected_mkv_tracks().expect("merge import"), 3);
    let expected_recent = [&[merge.to_path_buf()][..], previous_recent].concat();
    assert_eq!(app.shell.file_menu.recent_files, expected_recent);
    assert_eq!(app.shell.doc.undo_len(), earlier_undo_steps + 1);
    assert_eq!(second_snapshot(app), second_before);

    let main_merged = serialize_ass(app.shell.doc.script());
    app.execute_command("edit/undo").expect("undo Main only");
    assert_eq!(serialize_ass(app.shell.doc.script()), main_before);
    assert_eq!(second_snapshot(app), second_before);
    assert_eq!(app.shell.file_menu.recent_files, expected_recent);

    app.execute_command("edit/redo").expect("redo Main only");
    assert_eq!(serialize_ass(app.shell.doc.script()), main_merged);
    assert_eq!(second_snapshot(app), second_before);
    assert_eq!(app.shell.file_menu.recent_files, expected_recent);
}

#[test]
fn mkv_direct_open_mru_preserves_single_track_and_video_open_behavior() {
    use mkv_import::MultiTrackMode::MergeSeparateStyles;

    let dir = tempdir().expect("tempdir");
    let single = dir.path().join("single.mka");
    let multi = dir.path().join("video.mkv");
    fs::write(&single, build_multi_track_mkv(1, 1)).expect("write single-track fixture");
    fs::write(&multi, build_multi_track_mkv(3, 1)).expect("write multi-track fixture");
    let mut app = EditorApp::new_without_demo_media(ScriptFile::new_default());
    let ctx = egui::Context::default();

    open_mkv_from_file_menu(&mut app, &ctx, single.clone());
    assert_eq!(app.shell.dialogs.open, None);
    assert_eq!(event_texts(app.shell.doc.script()), ["Track1 Line1"]);
    assert_eq!(
        app.shell.file_menu.recent_files.as_slice(),
        std::slice::from_ref(&single)
    );

    // A from-video scan of the same path must not inherit Recent intent from a direct picker.
    open_mkv_from_file_menu(&mut app, &ctx, multi.clone());
    let before = app.shell.doc.instance_id();
    app_core::mkv_host::start_mkv_scan_job(&mut app, &multi);
    wait_mkv_idle(&mut app);
    app.shell.pending_mkv_import = Some((vec![1, 2, 3], MergeSeparateStyles));
    app_core::mkv_host::start_mkv_import_job(&mut app).expect("start from-video import");
    wait_mkv_idle(&mut app);
    assert_ne!(app.shell.doc.instance_id(), before);
    assert_eq!(event_texts(app.shell.doc.script()).len(), 3);
    assert_eq!(app.shell.file_menu.recent_files, [single]);
}

#[test]
fn mkv_direct_open_mru_discards_work_from_replaced_picker() {
    use app_core::file_menu::open_subtitle_interactive;
    use mkv_import::MultiTrackMode::MergeSeparateStyles;

    let dir = tempdir().expect("tempdir");
    let first = dir.path().join("first.mkv");
    let second = dir.path().join("second.mkv");
    fs::write(&first, build_multi_track_mkv(2, 1)).expect("write first fixture");
    fs::write(&second, build_multi_track_mkv(3, 1)).expect("write second fixture");
    let mut app = EditorApp::new_without_demo_media(ScriptFile::new_default());
    let original = app.shell.doc.instance_id();

    open_subtitle_interactive(&mut app, &first, None).expect("open first direct picker");
    app.shell.pending_mkv_import = Some((vec![1], MergeSeparateStyles));
    app_core::mkv_host::start_mkv_import_job(&mut app).expect("start first import");
    open_subtitle_interactive(&mut app, &second, None).expect("replace picker before polling");
    app_core::mkv_host::poll_mkv_jobs(&mut app);
    assert_eq!(app.shell.doc.instance_id(), original);
    assert_eq!(app.shell.file_menu.recent_files, [] as [PathBuf; 0]);
    assert_eq!(app.shell.mkv_dialog.picker.rows().len(), 3);

    app.shell.pending_mkv_import = Some((vec![3], MergeSeparateStyles));
    app_core::mkv_host::start_mkv_import_job(&mut app).expect("start second import");
    wait_mkv_idle(&mut app);
    assert_eq!(event_texts(app.shell.doc.script()), ["Track3 Line1"]);
    assert_eq!(app.shell.file_menu.recent_files, [second]);
}

fn event_texts(script: &ScriptFile) -> Vec<String> {
    script.events().map(|ev| ev.text().to_string()).collect()
}

#[test]
fn glue_57_save_as_preserves_utf16_bom_and_encoding() {
    let dir = tempdir().expect("tempdir");
    let src_path = dir.path().join("utf16le_bom.ass");
    let out_path = dir.path().join("saved_utf16le_bom.ass");

    let ass = "[Script Info]\nScriptType: v4.00+\nTitle: BomTest\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,Xin chào UTF-16\n";
    let mut raw_le = vec![0xFFu8, 0xFEu8];
    for u in ass.encode_utf16() {
        raw_le.extend_from_slice(&u.to_le_bytes());
    }
    fs::write(&src_path, &raw_le).expect("write utf16le bom ass");

    let mut app = EditorApp::new_without_demo_media(ScriptFile::new_default());
    app.shell.headless_no_rfd = true;
    app.open_file(&src_path).expect("open utf16le bom ass");
    app.save_as(&out_path)
        .expect("save_as preserving UTF-16LE + BOM");

    let saved = fs::read(&out_path).expect("read saved");
    assert!(
        saved.starts_with(&[0xFF, 0xFE]),
        "saved ASS must preserve UTF-16LE BOM, prefix={:?}",
        &saved[..saved.len().min(6)]
    );
}

#[test]
fn glue_61_numpad_chords_route_to_medusa_and_hotkey_editor() {
    let mut app = EditorApp::new_without_demo_media(EditorApp::default_untitled_script());
    app.shell.headless_no_rfd = true;
    let play_calls = Arc::new(AtomicUsize::new(0));
    let stop_calls = Arc::new(AtomicUsize::new(0));
    let playing = Arc::new(AtomicBool::new(false));
    app.audio = Some(Box::new(SpyAudioProvider {
        play_calls: Arc::clone(&play_calls),
        stop_calls: Arc::clone(&stop_calls),
        playing: Arc::clone(&playing),
    }));
    app.shell.settings.audio.medusa_hotkeys = true;

    // 1. Pre-captured KP_5 triggers `audio/play/selection` cleanly through AppShell routing.
    app.push_packed_win32_numpad_chords(&[305]);
    assert_eq!(app.shell.pending_numpad_chords.len(), 1);
    let ctx = egui::Context::default();
    pump_frame(&mut app, &ctx, 1_000_000);
    assert!(
        app.shell.pending_numpad_chords.is_empty(),
        "pending_numpad_chords must drain cleanly"
    );
    assert_eq!(
        play_calls.load(Ordering::Relaxed),
        1,
        "KP_5 must execute `audio/play/selection` via Medusa routing"
    );

    // 2. When standalone Hotkeys dialog is recording a chord, KP_8 is captured instead.
    app.shell.dialogs.open = Some(ActiveDialog::Hotkeys);
    app.shell.hotkeys_dialog.begin_session(&app.shell.commands);
    app.shell.hotkeys_dialog.selected_row = Some((HotkeyContext::Always, "audio/stop"));
    app.shell.hotkeys_dialog.capturing = true;
    app.push_packed_win32_numpad_chords(&[308]);
    pump_frame(&mut app, &ctx, 2_000_000);
    assert_eq!(
        app.shell.hotkeys_dialog.key_name, "KP_8",
        "hotkey editor must capture forwarded Win32 KP_8 chord"
    );
    assert_eq!(
        KeyChord::from_parts(0, &app.shell.hotkeys_dialog.key_name),
        KeyChord::from_parts(0, "KP_8")
    );
}

struct SpyCancelRawSource(Arc<AtomicBool>);
impl RawFrameSource for SpyCancelRawSource {
    fn width(&self) -> u32 {
        32
    }
    fn height(&self) -> u32 {
        24
    }
    fn frame_count(&self) -> u32 {
        4
    }
    fn read_raw_rgba_frame(&mut self, _frame: u32, out_rgba: &mut Vec<u8>) -> bool {
        if self.0.load(Ordering::Relaxed) {
            return false;
        }
        out_rgba.resize(32 * 24 * 4, 128);
        true
    }
}

struct SpyVideoProvider {
    tc: Timecodes,
    kfs: Vec<u32>,
    got_cancel: Arc<std::sync::Mutex<Option<Arc<AtomicBool>>>>,
    sample_px: [u8; 4],
    patch: [[u8; 4]; 81],
}

impl VideoProvider for SpyVideoProvider {
    fn width(&self) -> u32 {
        32
    }
    fn height(&self) -> u32 {
        24
    }
    fn frame_count(&self) -> u32 {
        4
    }
    fn timecodes(&self) -> &Timecodes {
        &self.tc
    }
    fn keyframes(&self) -> &[u32] {
        &self.kfs
    }
    fn frame_rgba(&self, _frame: u32) -> Option<&[u8]> {
        None
    }
    fn raw_frame_source_with_cancel(
        &self,
        cancel: Arc<AtomicBool>,
    ) -> Option<Box<dyn RawFrameSource>> {
        *self.got_cancel.lock().expect("lock") = Some(Arc::clone(&cancel));
        Some(Box::new(SpyCancelRawSource(cancel)))
    }
    fn sample_current_uv_rgba(&self, _u: f32, _v: f32) -> Option<[u8; 4]> {
        Some(self.sample_px)
    }
    fn sample_current_uv_patch_9x9(&self, _u: f32, _v: f32) -> Option<[[u8; 4]; 81]> {
        Some(self.patch)
    }
}

#[test]
fn glue_80_and_93_sign_tracker_cancel_and_uv_eyedropper_loupe() {
    let raw = "[Script Info]\nScriptType: v4.00+\nPlayResX: 32\nPlayResY: 24\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:00.00,0:00:01.00,Default,,0,0,0,,Sign\n";
    let mut app = EditorApp::new_without_demo_media(parse_ass(raw).value);
    let tc = Timecodes::from_cfr(24, 1).expect("cfr");
    let captured_cancel = Arc::new(std::sync::Mutex::new(None));
    let mut patch = [[0u8; 4]; 81];
    patch[40] = [12, 34, 56, 255];
    patch[41] = [99, 88, 77, 255];

    app.attach_video_provider(
        Box::new(SpyVideoProvider {
            tc,
            kfs: vec![0, 2],
            got_cancel: Arc::clone(&captured_cancel),
            sample_px: [12, 34, 56, 255],
            patch,
        }),
        None,
    );

    // #93: VideoSupplierAdapter forwards GPU/HDR sample_uv_rgba & sample_uv_patch_9x9.
    let adapter = VideoSupplierAdapter(app.video.as_ref());
    assert_eq!(adapter.sample_uv_rgba(0.5, 0.5), Some([12, 34, 56, 255]));
    let got_patch = adapter.sample_uv_patch_9x9(0.5, 0.5).expect("patch");
    assert_eq!(got_patch[40], [12, 34, 56, 255]);
    assert_eq!(got_patch[41], [99, 88, 77, 255]);

    // #80: Starting sign tracker threads shared cancel into `raw_frame_source_with_cancel`.
    app.shell.dialogs.motion_tracker.start_frame = 0;
    app.shell.dialogs.motion_tracker.end_frame = 3;
    app.execute_command("dialog/automation/run_sign_tracker")
        .expect("start sign tracker");
    let flag = captured_cancel
        .lock()
        .expect("lock")
        .take()
        .expect("raw_frame_source_with_cancel must receive cancel token");
    app.execute_command("dialog/automation/cancel_sign_tracker")
        .expect("cancel sign tracker");
    assert!(
        flag.load(Ordering::Relaxed),
        "cancelling sign tracker must flip raw source AtomicBool"
    );
    app_core::wait_for_sign_tracker_job(&mut app);
}

struct SpyAudioProvider {
    play_calls: Arc<AtomicUsize>,
    stop_calls: Arc<AtomicUsize>,
    playing: Arc<AtomicBool>,
}

impl AudioProvider for SpyAudioProvider {
    fn sample_rate(&self) -> u32 {
        16_000
    }
    fn channels(&self) -> u16 {
        1
    }
    fn duration_ms(&self) -> i64 {
        10_000
    }
    fn read_mono_i16(&self, _start: usize, count: usize, out: &mut Vec<i16>) {
        out.resize(count, 0);
    }
    fn query_peaks_into(&self, _s: i64, _e: i64, width: usize, out: &mut Vec<PeakBucket>) {
        out.resize(width, PeakBucket::default());
    }
    fn play(&mut self, _s: i64, _e: i64) {
        self.play_calls.fetch_add(1, Ordering::Relaxed);
        self.playing.store(true, Ordering::Relaxed);
    }
    fn stop(&mut self) {
        self.stop_calls.fetch_add(1, Ordering::Relaxed);
        self.playing.store(false, Ordering::Relaxed);
    }
    fn position_ms(&self) -> Option<i64> {
        self.playing.load(Ordering::Relaxed).then_some(500)
    }
}

#[test]
fn glue_94_seekbar_drag_and_wheel_step_transport() {
    let mut app = EditorApp::new_without_demo_media(EditorApp::default_untitled_script());
    app.shell.headless_no_rfd = true;
    app.shell.playback = Some(playback::PlaybackController::new(
        Timecodes::from_cfr(24, 1).expect("cfr"),
        240,
        vec![0],
        playback::PlaybackConfig::default(),
    ));
    let play_calls = Arc::new(AtomicUsize::new(0));
    let stop_calls = Arc::new(AtomicUsize::new(0));
    let playing = Arc::new(AtomicBool::new(false));
    app.audio = Some(Box::new(SpyAudioProvider {
        play_calls: Arc::clone(&play_calls),
        stop_calls: Arc::clone(&stop_calls),
        playing: Arc::clone(&playing),
    }));

    let ctx = egui::Context::default();
    if let Some(ref mut pb) = app.shell.playback {
        pb.play(&StepClock(0));
    }
    app.shell.last_video_action = Some(VideoPanelAction::PlayToggle);
    app.media_post_show(&ctx, &StepClock(10_000_000));
    assert_eq!(play_calls.load(Ordering::Relaxed), 1);

    // SeekDragStart pauses playback + stops audio without resuming prematurely during SeekDrag.
    app.shell.last_video_action = Some(VideoPanelAction::SeekDragStart);
    app.media_post_show(&ctx, &StepClock(20_000_000));
    assert!(!playing.load(Ordering::Relaxed));

    let stops_after_start = stop_calls.load(Ordering::Relaxed);
    app.shell.last_video_action = Some(VideoPanelAction::SeekDrag(15));
    app.media_post_show(&ctx, &StepClock(30_000_000));
    app.shell.last_video_action = Some(VideoPanelAction::SeekDrag(25));
    app.media_post_show(&ctx, &StepClock(40_000_000));
    assert_eq!(
        play_calls.load(Ordering::Relaxed),
        1,
        "must NOT restart audio during drag"
    );
    assert_eq!(app.shell.playback.as_ref().expect("pb").current_frame(), 25);

    // SeekDragEnd resumes playback and audio ONCE.
    app.shell.last_video_action = Some(VideoPanelAction::SeekDragEnd(25));
    app.media_post_show(&ctx, &StepClock(50_000_000));
    assert_eq!(play_calls.load(Ordering::Relaxed), 2);
    assert!(app.shell.playback.as_ref().expect("pb").is_playing());
    assert!(stops_after_start >= 1);

    // WheelStep pauses cleanly.
    app.shell.last_video_action = Some(VideoPanelAction::WheelStep(1));
    app.media_post_show(&ctx, &StepClock(60_000_000));
    assert!(!playing.load(Ordering::Relaxed));
}

#[test]
fn glue_69_tpp_selected_only_snaps_only_selection_and_skips_empty_commit() {
    let raw = "[Script Info]\nScriptType: v4.00+\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:01.02,0:00:02.00,Default,,0,0,0,,Line 0 selected\nDialogue: 0,0:00:01.02,0:00:03.00,Default,,0,0,0,,Line 1 unselected\n";
    let mut app = EditorApp::new_without_demo_media(parse_ass(raw).value);
    // Attach Stage-1 video with keyframes at frames 0, 25 (1000ms), 125 (5000ms).
    app.attach_video_provider(
        Box::new(SpyVideoProvider {
            tc: Timecodes::from_cfr(25, 1).expect("cfr"),
            kfs: vec![0, 25, 125],
            got_cancel: Arc::new(std::sync::Mutex::new(None)),
            sample_px: [0, 0, 0, 255],
            patch: [[0, 0, 0, 255]; 81],
        }),
        None,
    );
    app.stage1_tracker.begin_stage1();
    app.shell.doc.set_selection(Some(0), &[0]);
    app.sync_ui_from_doc();

    app.shell.dialogs.tpp_selected_only = true;
    app.shell.dialogs.models.tpp.enable_lead_in = false;
    app.shell.dialogs.models.tpp.enable_lead_out = false;
    app.shell.dialogs.models.tpp.enable_adjacent = false;
    app.shell.dialogs.models.tpp.enable_keyframes = true;
    app.shell.dialogs.models.tpp.kf_start_before_ms = 250;
    app.shell.dialogs.models.tpp.kf_start_after_ms = 250;
    app.shell.dialogs.models.tpp.kf_end_before_ms = 0;
    app.shell.dialogs.models.tpp.kf_end_after_ms = 0;

    app.execute_command("dialog/tpp/apply").expect("tpp apply");
    let evs: Vec<_> = app.shell.doc.script().events().collect();
    assert_eq!(
        evs[0].start(),
        AssTime::from_cs(98),
        "selected line must snap to keyframe 25 TimeType::Start midpoint at 25 fps (midpoint(960ms, 1000ms) = 980ms = 98cs; B05)"
    );
    assert_eq!(
        evs[1].start(),
        AssTime::from_cs(102),
        "unselected line must stay untouched"
    );
    assert_eq!(app.shell.doc.undo_len(), 1);
    assert_eq!(
        app.stage1_tracker.tracked_line_count(),
        1,
        "keyframe snap provenance must be recorded on selected line"
    );

    // Repeating TPP when nothing more changes skips creating an empty undo entry.
    app.execute_command("dialog/tpp/apply").expect("tpp noop");
    assert_eq!(app.shell.doc.undo_len(), 1);
}

#[test]
fn glue_116_and_126_sort_dialog_main_and_second_sub_preserve_folds_and_selection() {
    let raw = "[Script Info]\nScriptType: v4.00+\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nComment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,,{Folds: Group 1}\nDialogue: 0,0:00:03.00,0:00:04.00,Default,,0,0,0,,Later\nDialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,Earlier\n";
    let mut app = EditorApp::new_without_demo_media(parse_ass(raw).value);
    app.shell.doc.set_selection(Some(1), &[1]);
    let tracked_id = app
        .shell
        .doc
        .script()
        .events()
        .nth(1)
        .expect("ev1")
        .stable_id();

    // 1. Sort main script via dialog/sort/apply.
    app.shell.pending_sort_request = Some((SortKey::Start, false, false, false));
    app.execute_command("dialog/sort/apply").expect("sort main");
    let main_texts: Vec<_> = app
        .shell
        .doc
        .script()
        .events()
        .map(|e| e.text().to_owned())
        .collect();
    assert_eq!(main_texts, vec!["{Folds: Group 1}", "Earlier", "Later"]);
    assert_eq!(
        app.shell
            .doc
            .script()
            .events()
            .nth(2)
            .expect("ev2")
            .stable_id(),
        tracked_id
    );
    assert_eq!(app.shell.doc.active_line(), Some(2));

    // 2. Sort Editable second_sub via dialog/sort/apply with sort_targets_second = true.
    let sec_raw = "[Script Info]\nScriptType: v4.00+\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:05.00,0:00:06.00,Default,,0,0,0,,Sec B\nDialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,Sec A\n";
    app.open_second_subtitle_script(parse_ass(sec_raw).value, None, SecondSubFormat::Ass);
    app.set_second_subtitle_mode(second_sub::SecondSubMode::Editable);
    app.shell.pending_sort_request = Some((SortKey::Start, false, false, true));
    app.execute_command("dialog/sort/apply")
        .expect("sort second_sub");
    let sec_texts: Vec<_> = app
        .second_sub
        .as_ref()
        .expect("sec")
        .doc
        .script()
        .events()
        .map(|e| e.text().to_owned())
        .collect();
    assert_eq!(sec_texts, vec!["Sec A", "Sec B"]);
}

#[test]
fn glue_123_124_157_second_sub_dirty_prefs_and_problem_report() {
    let dir = tempdir().expect("tempdir");

    // #123 & #157: dirty second_sub_dirty_label + typed second_sub_per_file roundtrip.
    let main_path = dir.path().join("ep01.ass");
    let sec_path = dir.path().join("ep01.en.ass");
    let mut main_s = ScriptFile::new_default();
    main_s
        .ensure_events_section_mut()
        .push_event(AssEvent::dialogue(
            AssTime::ZERO,
            AssTime::from_cs(200),
            "Main 1".to_owned(),
        ));
    let sec_s = serialize_ass(&main_s);
    fs::write(&main_path, serialize_ass(&main_s)).expect("write main");
    fs::write(&sec_path, sec_s).expect("write sec");

    let mut app = EditorApp::new_without_demo_media(ScriptFile::new_default());
    app.shell.headless_no_rfd = true;
    app.shell.settings.general.save_on_close = false;
    app.apply_prefs_to_shell();
    app.open_file(&main_path).expect("open main");
    app.open_second_subtitle(&sec_path).expect("open sec");
    app.set_second_subtitle_mode(second_sub::SecondSubMode::Editable);
    app.set_second_subtitle_edit_target(second_sub::EditTarget::Second);
    let sec_mut = app.second_sub.as_mut().expect("sec");
    sec_mut
        .doc
        .commit(
            "edit sec",
            ass_core::EditCommand::ModifyEventText {
                index: 0,
                before: "Main 1".to_owned(),
                after: "Dirty Sec".to_owned(),
            },
            document::CommitType::TEXT,
        )
        .expect("commit sec");
    assert!(!app.request_close());
    assert!(app.shell.file_menu.second_sub_dirty);
    assert!(
        app.shell
            .file_menu
            .second_sub_dirty_label
            .as_deref()
            .is_some_and(|l| l.contains("ep01.en")),
        "label missing: {:?}",
        app.shell.file_menu.second_sub_dirty_label
    );
    app.save_second_subtitle().expect("save sec");
    assert!(!app.shell.file_menu.second_sub_dirty);
    assert!(app.shell.file_menu.second_sub_dirty_label.is_none());

    // #157: reload typed per-file prefs in new EditorApp carrying same settings.
    let saved_settings = app.shell.settings.clone();
    let mut app2 = EditorApp::new_without_demo_media(ScriptFile::new_default());
    app2.shell.settings = saved_settings;
    app2.open_file(&main_path).expect("open main2");
    assert!(
        app2.second_sub.is_some(),
        "typed second_sub_per_file prefs must auto-reattach second subtitle"
    );

    // #124: Export problem report via FileDialogs and clipboard fallback.
    let saved_report_path = dir.path().join("problem_report.txt");
    let saved_names = Arc::new(std::sync::Mutex::new(Vec::new()));
    app.file_dialogs = Some(Box::new(MockSavePicker {
        save_path: Some(saved_report_path.clone()),
        saved_names,
    }));
    app.shell.pending_problem_report_export = Some("HLouis Report Body".to_owned());
    app.execute_command("app/export_problem_report")
        .expect("export report");
    assert_eq!(
        fs::read_to_string(&saved_report_path).expect("read report"),
        "HLouis Report Body"
    );
    app.file_dialogs = None;
    app.shell.pending_problem_report_export = Some("Fallback Report".to_owned());
    app.execute_command("app/export_problem_report")
        .expect("export fallback");
    assert_eq!(app.clipboard, "Fallback Report");
}

#[test]
fn glue_131_136_181_184_select_recent_karaoke_and_dialog_errors() {
    let dir = tempdir().expect("tempdir");

    // #131: Select all via `subtitle/select/all` selects every row in document order.
    let mut multi = ScriptFile::new_default();
    for i in 0..5 {
        multi
            .ensure_events_section_mut()
            .push_event(AssEvent::dialogue(
                AssTime::from_cs(i * 100),
                AssTime::from_cs((i + 1) * 100),
                format!("L{i}"),
            ));
    }
    let mut sel_app = EditorApp::new_without_demo_media(multi);
    sel_app.shell.headless_no_rfd = true;
    sel_app
        .execute_command("subtitle/select/all")
        .expect("select all");
    assert_eq!(sel_app.shell.doc.selection(), &[0, 1, 2, 3, 4]);

    // #136: Changing settings.general.max_recent_files + apply_prefs_to_shell syncs file_menu.max_recent_files.
    sel_app.shell.file_menu.recent_files = (0..10)
        .map(|i| dir.path().join(format!("r{i}.ass")))
        .collect();
    sel_app.shell.settings.general.max_recent_files = 4;
    sel_app.apply_prefs_to_shell();
    assert_eq!(sel_app.shell.file_menu.max_recent_files, 4);

    // #181: sync_ui_from_doc clears stale karaoke state.
    let ev0 = sel_app.shell.doc.script().events().next().expect("ev0");
    sel_app.shell.karaoke = Some(ui_audio::KaraokeTimingController::from_event(0, ev0));
    sel_app.sync_ui_from_doc();
    assert!(sel_app.shell.karaoke.is_none());

    // #184: Failed dialog/* keeps dialog open with inline pending_error & NO notice overlay;
    // SelectLines KeepOpen leaves dialog open while Ok closes it.
    let ctx = egui::Context::default();
    sel_app.shell.dialogs.open = Some(ActiveDialog::FindReplace);
    sel_app.shell.dialogs.models.find_replace.query = "[unclosed".to_owned();
    sel_app.shell.dialogs.models.find_replace.use_regex = true;
    sel_app
        .shell
        .pending_commands
        .push("dialog/find/replace_all".to_owned());
    pump_frame(&mut sel_app, &ctx, 1_000_000);
    assert_eq!(sel_app.shell.dialogs.open, Some(ActiveDialog::FindReplace));
    assert!(sel_app.shell.pending_error.is_some());
    assert!(
        sel_app.notice.is_none(),
        "inline dialog error must not raise blocking external notice modal over active dialog"
    );

    sel_app.shell.pending_error = None;
    sel_app.shell.dialogs.open = Some(ActiveDialog::SelectLines);
    sel_app.shell.dialogs.models.select_lines.pattern = "L1".to_owned();
    sel_app
        .shell
        .pending_commands
        .push("dialog/select_lines/apply".to_owned());
    pump_frame(&mut sel_app, &ctx, 2_000_000);
    assert_eq!(
        sel_app.shell.dialogs.open,
        Some(ActiveDialog::SelectLines),
        "ApplySelectLinesKeepOpen must keep SelectLines open"
    );
    sel_app
        .shell
        .pending_commands
        .push("dialog/select_lines/apply_and_close".to_owned());
    pump_frame(&mut sel_app, &ctx, 3_000_000);
    assert_eq!(
        sel_app.shell.dialogs.open, None,
        "ApplySelectLines OK must close SelectLines"
    );
}
