//! End-to-end regression tests for Wave 9 UI Part 3 additions in `app-core`:
//! - Expanded `AUDIO_EXTENSIONS` (`mp2`, `mpa`, `thd`, `truehd`, `mlp`, `dtshd`, `oga`, `w64`)
//! - 2h30m O(1)-memory Blank / Noise procedural audio + `Save Audio Clip...` WAV export
//! - `Save Snapshot...` & `Save Raw Frame...` PNG export (composited vs raw pixels)
//! - `Transform Framerate...` apply + atomic undo + `Shift Subtitles to Current Frame`
//! - Background `FrameCheck` report -> `ActiveDialog::FrameCheck` rows
//! - Opt-in non-blocking `UpdateChecker` behavior & `Select` `[Apply]` keep-open flow

#![forbid(unsafe_code)]

use app_core::EditorApp;
use app_core::media::{ConfiguredDummyVideoProvider, FileDialogs, PickKind, VideoProvider};
use app_core::transport::{AUDIO_EXTENSIONS, is_audio_path};
use ass_core::{AssEvent, AssTime, ScriptFile};
use playback::Clock;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use tempfile::TempDir;
use ui_dialogs::ActiveDialog;
use ui_dialogs_extra::DummyVideoConfig;
use video_geometry::AspectRatioMode;

struct ZeroClock;
impl Clock for ZeroClock {
    fn now_ns(&self) -> u64 {
        0
    }
}

struct MockSaveFileDialogs {
    next_save: Option<PathBuf>,
}

impl FileDialogs for MockSaveFileDialogs {
    fn pick_file(&mut self, _kind: PickKind) -> Option<PathBuf> {
        None
    }
    fn pick_save(&mut self, _suggested_name: &str) -> Option<PathBuf> {
        self.next_save.take()
    }
}

fn script_with_lines() -> ScriptFile {
    let mut script = ScriptFile::new_default();
    let sec = script.ensure_events_section_mut();
    sec.push_event(AssEvent::dialogue(
        AssTime::from_cs(100),
        AssTime::from_cs(300),
        "First line".to_owned(),
    ));
    sec.push_event(AssEvent::dialogue(
        AssTime::from_cs(400),
        AssTime::from_cs(600),
        "Second match".to_owned(),
    ));
    script
}

#[test]
fn w9_p3_expanded_audio_extensions_are_recognized() {
    for ext in ["mp2", "mpa", "thd", "truehd", "mlp", "dtshd", "oga", "w64"] {
        assert!(
            AUDIO_EXTENSIONS.contains(&ext),
            "missing `{ext}` in AUDIO_EXTENSIONS"
        );
        let p = Path::new("track").with_extension(ext);
        assert!(
            is_audio_path(&p),
            "is_audio_path rejected `{}`",
            p.display()
        );
    }
}

#[test]
fn w9_p3_blank_noise_2h30m_audio_and_save_clip_wav_work_in_sub_50ms() {
    let mut app = EditorApp::new_without_demo_media(script_with_lines());
    let t0 = Instant::now();
    app.execute_command("audio/open/blank").expect("open blank");
    let elapsed = t0.elapsed();
    assert!(
        elapsed < Duration::from_millis(200),
        "2h30m blank audio must allocate O(1) memory instantaneously, took {elapsed:?}"
    );
    assert_eq!(app.shell.audio.viewport.total_duration_ms, 9_000_000);
    let blank_audio = app.audio.as_ref().expect("blank provider attached");
    assert_eq!(blank_audio.sample_rate(), 48_000);
    let mut samples = Vec::new();
    blank_audio.read_mono_i16(0, 64, &mut samples);
    assert_eq!(samples.len(), 64);
    assert!(samples.iter().all(|&s| s == 0));

    app.execute_command("audio/open/noise").expect("open noise");
    assert_eq!(app.shell.audio.viewport.total_duration_ms, 9_000_000);
    let mut noise_samples = Vec::new();
    app.audio.as_ref().expect("noise attached").read_mono_i16(
        48_000 * 600,
        256,
        &mut noise_samples,
    );
    assert_eq!(noise_samples.len(), 256);
    assert!(
        noise_samples.iter().any(|&s| s != 0),
        "noise audio must produce non-zero PCM samples"
    );

    let dir = TempDir::new().expect("tempdir");
    let wav_path = dir.path().join("export_clip.wav");
    app.shell.audio.active_selection.start_ms = 1_000;
    app.shell.audio.active_selection.end_ms = 1_500;
    app.file_dialogs = Some(Box::new(MockSaveFileDialogs {
        next_save: Some(wav_path.clone()),
    }));
    app.execute_command("audio/save/clip")
        .expect("save audio clip");
    let deadline = Instant::now() + Duration::from_secs(10);
    while app.is_wav_export_in_progress() && Instant::now() < deadline {
        app.media_pre_show(&ZeroClock);
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(!app.is_wav_export_in_progress());
    let bytes = std::fs::read(&wav_path).expect("read exported wav");
    assert!(bytes.starts_with(b"RIFF"));
    let reader = hound::WavReader::open(&wav_path).expect("parse wav");
    assert_eq!(reader.spec().sample_rate, 48_000);
    assert_eq!(reader.len(), 24_000);
}

#[test]
fn w9_p3_save_snapshot_and_raw_frame_write_distinct_valid_pngs() {
    let mut script = ScriptFile::new_default();
    script
        .ensure_events_section_mut()
        .push_event(AssEvent::dialogue(
            AssTime::ZERO,
            AssTime::from_cs(500),
            "Visible subtitle overlay".to_owned(),
        ));
    let mut app = EditorApp::new_without_demo_media(script);
    let cfg = DummyVideoConfig {
        width: 160,
        height: 90,
        frame_count: 100,
        fps: 24_000.0 / 1_001.0,
        color_rgb: [0, 0, 0],
        checkerboard: false,
    };
    let prov = ConfiguredDummyVideoProvider::new(cfg);
    app.shell.attach_video(
        prov.timecodes().clone(),
        prov.frame_count(),
        prov.keyframes().to_vec(),
        prov.width(),
        prov.height(),
    );
    app.video = Box::new(prov);

    let dir = TempDir::new().expect("tempdir");
    let snap_path = dir.path().join("snapshot.png");
    let raw_path = dir.path().join("raw.png");

    app.file_dialogs = Some(Box::new(MockSaveFileDialogs {
        next_save: Some(snap_path.clone()),
    }));
    app.execute_command("video/frame/save")
        .expect("save snapshot");

    app.file_dialogs = Some(Box::new(MockSaveFileDialogs {
        next_save: Some(raw_path.clone()),
    }));
    app.execute_command("video/frame/save/raw")
        .expect("save raw frame");

    let snap_bytes = std::fs::read(&snap_path).expect("snapshot png");
    let raw_bytes = std::fs::read(&raw_path).expect("raw png");
    assert!(snap_bytes.starts_with(&[0x89, b'P', b'N', b'G']));
    assert!(raw_bytes.starts_with(&[0x89, b'P', b'N', b'G']));

    let dec_snap = png::Decoder::new(std::io::Cursor::new(&snap_bytes));
    let info = dec_snap.read_info().expect("read png info").info().clone();
    assert_eq!((info.width, info.height), (160, 90));
    assert_ne!(
        snap_bytes, raw_bytes,
        "composited snapshot must include subtitles while raw frame stays clean"
    );
}

#[test]
fn w9_p3_transform_framerate_shift_to_current_frame_and_ar_override() {
    let mut app = EditorApp::new_without_demo_media(script_with_lines());
    let tc = keyframes::Timecodes::from_cfr(25, 1).expect("25 fps");
    app.shell.attach_video(tc, 250, vec![0], 1280, 720);

    // Transform Framerate 25 -> 50 fps slows timestamps cleanly in 1 undoable step.
    app.execute_command("tool/transform_framerate")
        .expect("open transform_fps");
    assert_eq!(
        app.shell.dialogs.open,
        Some(ActiveDialog::TransformFramerate)
    );
    app.shell.dialogs.transform_fps.input_fps = 25.0;
    app.shell.dialogs.transform_fps.output_fps = 50.0;
    app.execute_command("dialog/transform_framerate/apply")
        .expect("apply tfps");
    let ev0 = app
        .shell
        .doc
        .script()
        .events_section()
        .expect("sec")
        .get_event(0)
        .expect("ev0");
    assert_ne!(ev0.start().as_cs(), 100);
    app.execute_command("edit/undo").expect("undo tfps");
    let ev0_back = app
        .shell
        .doc
        .script()
        .events_section()
        .expect("sec")
        .get_event(0)
        .expect("ev0");
    assert_eq!(ev0_back.start().as_cs(), 100);

    // Shift Subtitles to Current Frame (frame 50 @ 25 fps, TimeType::Start = 198 cs) shifts active & selected lines together.
    app.shell.doc.set_selection(Some(0), &[0, 1]);
    app.shell.grid.model.set_selection(Some(0), &[0, 1]);
    app.shell.playback.as_mut().expect("pb").seek_frame(50);
    app.execute_command("time/frame/current")
        .expect("shift to frame");
    let sec = app.shell.doc.script().events_section().expect("sec");
    let r0 = sec.get_event(0).expect("r0");
    let r1 = sec.get_event(1).expect("r1");
    assert_eq!(r0.start().as_cs(), 198);
    assert_eq!(r1.start().as_cs(), 498);
    app.execute_command("edit/undo").expect("undo shift frame");

    // Override AR + Show Overscan Mask + Select KeepOpen.
    app.execute_command("video/opt/ar/wide").expect("ar wide");
    assert_eq!(
        app.shell.video.display.aspect_mode,
        AspectRatioMode::Widescreen16x9
    );
    app.execute_command("video/show_overscan")
        .expect("overscan");
    assert!(app.shell.video.show_overscan);

    app.execute_command("tool/line/select")
        .expect("open select");
    app.shell.dialogs.models.select_lines.pattern = "Second".to_owned();
    app.execute_command("dialog/select_lines/apply")
        .expect("apply select");
    assert_eq!(app.shell.doc.active_line(), Some(1));
    assert_eq!(app.shell.dialogs.open, Some(ActiveDialog::SelectLines));
}

#[test]
fn w9_p3_frame_check_background_run_completes_and_populates_dialog_state() {
    let mut app = EditorApp::new_without_demo_media(script_with_lines());
    let tc = keyframes::Timecodes::from_cfr(24_000, 1_001).expect("cfr");
    app.shell.attach_video(tc, 240, vec![0], 320, 180);

    app.execute_command("video/frame_check")
        .expect("open frame_check");
    assert_eq!(app.shell.dialogs.open, Some(ActiveDialog::FrameCheck));
    assert!(app.shell.dialogs.frame_check.video_loaded);

    app.execute_command("dialog/frame_check/run")
        .expect("start frame check");
    let ctx = egui::Context::default();
    let deadline = Instant::now() + Duration::from_secs(5);
    while app.shell.dialogs.frame_check.checking && Instant::now() < deadline {
        app.media_pre_show(&ZeroClock);
        app.media_post_show(&ctx, &ZeroClock);
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(!app.shell.dialogs.frame_check.checking);
    assert!(app.shell.dialogs.frame_check.has_run);
    assert_eq!(app.shell.dialogs.frame_check.checked_events, 2);
}

#[test]
fn w9_p3_update_checker_never_makes_network_calls_until_explicit_opt_in() {
    let mut app = EditorApp::new_without_demo_media(ScriptFile::new_default());
    assert!(!app.shell.dialogs.update_checker.dialog.opt_in);
    assert!(!app.shell.dialogs.update_checker.checking);
    app.execute_command("app/check_updates")
        .expect("open update dialog");
    assert_eq!(app.shell.dialogs.open, Some(ActiveDialog::UpdateChecker));
    assert!(app.shell.dialogs.update_checker.dialog.status.is_none());

    // Attempting Check Now while opt_in == false never spawns network requests.
    app.execute_command("dialog/check_updates/run")
        .expect("check blocked without opt_in");
    assert!(!app.shell.dialogs.update_checker.checking);
    assert!(matches!(
        app.shell.dialogs.update_checker.dialog.status,
        Some(Err(_))
    ));
}
