//! End-to-end Wave 12 Video Menu + App/Dialog Polish regression tests in `app-core`:
//! - Sync & async Multi-Audio Track Chooser (preselect, OK if same vs switch if different, Cancel/Esc keeps video open & detaches audio)
//! - `close_video` keeps audio open & playable
//! - `DummyVideoConfig` 1080p default & `VideoDetailsInfo` extended metadata
//! - `Reset Video Pan` & `Custom Aspect Ratio` (`2.39` / `16:9`)
//! - `Deinterlaced` `Off` default & live propagation to `VideoProvider::set_deinterlace_mode`
//! - Eyedropper `\c&HBBGGRR&` / `\3c` / `\4c` commit + Undo + clipboard hex
//! - `gpu_target_format` preservation & `recent_videos` / `recent_timecodes` / `recent_keyframes` persistence

#![forbid(unsafe_code)]

use app_core::EditorApp;
use app_core::media::{
    AudioProvider, AudioTrackEntry, DummyVideoProvider, FileDialogs, MediaEvent, MediaFactory,
    PickKind, VideoMeta, VideoProvider, WavAudioProvider,
};
use app_core::visual_tools_bridge::process_pending_visual_events;
use ass_core::{AssEvent, AssTime, ScriptFile};
use egui_kittest::Harness;
use egui_kittest::kittest::Queryable as _;
use keyframes::Timecodes;
use playback::Clock;
use settings::DeinterlaceMode;
use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use tempfile::TempDir;
use ui_dialogs::ActiveDialog;
use ui_dialogs_extra::DummyVideoConfig;
use ui_video::{AspectRatioMode, EyedropperPick, EyedropperTarget, ZoomMode};

struct ZeroClock;
impl Clock for ZeroClock {
    fn now_ns(&self) -> u64 {
        0
    }
}

struct SpyVideoProvider {
    inner: DummyVideoProvider,
    deinterlace_history: Arc<Mutex<Vec<DeinterlaceMode>>>,
}

impl VideoProvider for SpyVideoProvider {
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
    fn set_deinterlace_mode(&mut self, mode: DeinterlaceMode) {
        self.deinterlace_history.lock().expect("lock").push(mode);
    }
}

struct MultiAudioFactory {
    async_discovery: bool,
    opened_streams: Arc<Mutex<Vec<i32>>>,
    entries: Vec<AudioTrackEntry>,
}

impl MediaFactory for MultiAudioFactory {
    fn open_video(
        &mut self,
        _path: &Path,
        _ctx: &egui::Context,
        _ass_text: String,
    ) -> Result<Box<dyn VideoProvider>, String> {
        Ok(Box::new(DummyVideoProvider::new(1920, 1080, 24_000, 240)))
    }

    fn open_audio(
        &mut self,
        path: &Path,
        ctx: &egui::Context,
    ) -> Result<Box<dyn AudioProvider>, String> {
        self.open_audio_track(path, -1, ctx)
    }

    fn list_audio_tracks(&self, _path: &Path) -> Result<Vec<AudioTrackEntry>, String> {
        Ok(self.entries.clone())
    }

    fn populates_audio_tracks_async(&self) -> bool {
        self.async_discovery
    }

    fn open_audio_track(
        &mut self,
        _path: &Path,
        track: i32,
        _ctx: &egui::Context,
    ) -> Result<Box<dyn AudioProvider>, String> {
        self.opened_streams.lock().expect("lock").push(track);
        Ok(Box::new(WavAudioProvider::synthetic(12_000, 48_000)))
    }
}

fn sample_audio_entries() -> Vec<AudioTrackEntry> {
    vec![
        AudioTrackEntry {
            stream_index: 1,
            label: "#1: eac3 [jpn]".to_owned(),
            channels: 2,
            sample_rate: 48_000,
            codec: "eac3".to_owned(),
            language: "jpn".to_owned(),
            title: String::new(),
            is_default: true,
        },
        AudioTrackEntry {
            stream_index: 2,
            label: "#2: eac3 [eng]".to_owned(),
            channels: 2,
            sample_rate: 48_000,
            codec: "eac3".to_owned(),
            language: "eng".to_owned(),
            title: "Commentary".to_owned(),
            is_default: false,
        },
    ]
}

struct MockSaveDialogs(Option<PathBuf>);
impl FileDialogs for MockSaveDialogs {
    fn pick_file(&mut self, _kind: PickKind) -> Option<PathBuf> {
        None
    }
    fn pick_save(&mut self, _suggested_name: &str) -> Option<PathBuf> {
        self.0.take()
    }
}

fn build_app_harness(app: EditorApp) -> (Rc<RefCell<EditorApp>>, Harness<'static>) {
    let shared = Rc::new(RefCell::new(app));
    let ui_app = Rc::clone(&shared);
    let harness = Harness::builder()
        .with_size(egui::Vec2::new(1280.0, 800.0))
        .with_accessibility_check(false)
        .build_ui(move |ui| {
            ui_app.borrow_mut().show(ui, &ZeroClock);
        });
    (shared, harness)
}

#[test]
fn w12_multi_audio_chooser_sync_confirm_and_switch() {
    let entries = sample_audio_entries();

    // 1. W18-UI-03: Header-only track discovery on open_video -> ChooseAudioTrack opens IMMEDIATELY
    // preselecting Track 01 (stream 1) WITHOUT spawning audio decode before confirmation, and
    // clicking OK opens the chosen track (stream 1) once.
    let opened_same = Arc::new(Mutex::new(Vec::new()));
    let mut app_same = EditorApp::new_without_demo_media(ScriptFile::new_default());
    app_same.factory = Some(Box::new(MultiAudioFactory {
        async_discovery: false,
        opened_streams: Arc::clone(&opened_same),
        entries: entries.clone(),
    }));
    let (shared_same, mut h_same) = build_app_harness(app_same);
    {
        let mut s = shared_same.borrow_mut();
        s.open_video(Path::new("sample_dual_audio.mkv"), &h_same.ctx)
            .expect("open video");
        assert_eq!(s.shell.dialogs.open, Some(ActiveDialog::ChooseAudioTrack));
        assert_eq!(s.shell.dialogs.choose_audio_track.tracks.len(), 2);
        assert_eq!(s.shell.dialogs.choose_audio_track_meta.len(), 2);
        assert_eq!(
            s.shell.dialogs.choose_audio_track.tracks[0].format_label(0),
            "Track 01: eac3 - [jpn]"
        );
        assert_eq!(
            s.shell.dialogs.choose_audio_track.tracks[1].format_label(1),
            "Track 02: eac3 - [eng] - Commentary"
        );
        assert_eq!(s.shell.active_audio_track, Some(1));
        assert_eq!(
            *opened_same.lock().expect("lock"),
            Vec::<i32>::new(),
            "W18-UI-03: multi-track video open must defer opening audio until user confirms"
        );
        assert!(s.audio.is_none());
    }
    h_same.run();
    h_same.get_by_label("OK").click();
    h_same.run_steps(2);
    assert_eq!(shared_same.borrow().shell.dialogs.open, None);
    assert!(shared_same.borrow().audio.is_some());
    assert_eq!(*opened_same.lock().expect("lock"), vec![1]);

    // 2. Selecting Track 02 and clicking OK opens stream 2 directly (zero wasted stream 1 open).
    let opened_switch = Arc::new(Mutex::new(Vec::new()));
    let mut app_switch = EditorApp::new_without_demo_media(ScriptFile::new_default());
    app_switch.factory = Some(Box::new(MultiAudioFactory {
        async_discovery: false,
        opened_streams: Arc::clone(&opened_switch),
        entries: entries.clone(),
    }));
    let (shared_switch, mut h_switch) = build_app_harness(app_switch);
    shared_switch
        .borrow_mut()
        .open_video(Path::new("sample_dual_audio_switch.mkv"), &h_switch.ctx)
        .expect("open video switch");
    assert_eq!(*opened_switch.lock().expect("lock"), Vec::<i32>::new());
    h_switch.run();
    h_switch
        .get_by_label("Track 02: eac3 - [eng] - Commentary")
        .click();
    h_switch.run();
    h_switch.get_by_label("OK").click();
    h_switch.run_steps(2);
    assert_eq!(shared_switch.borrow().shell.dialogs.open, None);
    assert_eq!(shared_switch.borrow().shell.active_audio_track, Some(2));
    assert_eq!(*opened_switch.lock().expect("lock"), vec![2]);

    // 3. Single-track video opens track 0 directly without popping up ChooseAudioTrack.
    let opened_single = Arc::new(Mutex::new(Vec::new()));
    let mut app_single = EditorApp::new_without_demo_media(ScriptFile::new_default());
    app_single.factory = Some(Box::new(MultiAudioFactory {
        async_discovery: false,
        opened_streams: Arc::clone(&opened_single),
        entries: vec![entries[0].clone()],
    }));
    let (shared_single, h_single) = build_app_harness(app_single);
    shared_single
        .borrow_mut()
        .open_video(Path::new("sample_single_audio.mkv"), &h_single.ctx)
        .expect("open single track");
    assert_eq!(shared_single.borrow().shell.dialogs.open, None);
    assert_eq!(shared_single.borrow().shell.active_audio_track, Some(1));
    assert_eq!(*opened_single.lock().expect("lock"), vec![1]);
}

#[test]
fn w12_multi_audio_chooser_async_cancel_preserves_video() {
    let entries = sample_audio_entries();
    let mut app_async = EditorApp::new_without_demo_media(ScriptFile::new_default());
    app_async.factory = Some(Box::new(MultiAudioFactory {
        async_discovery: true,
        opened_streams: Arc::new(Mutex::new(Vec::new())),
        entries: Vec::new(),
    }));
    let (shared_async, mut h_async) = build_app_harness(app_async);
    {
        let mut s = shared_async.borrow_mut();
        s.open_video(Path::new("sample_async_audio.mkv"), &h_async.ctx)
            .expect("open video async");
        assert_eq!(s.shell.dialogs.open, None);
        s.handle_media_event(MediaEvent::VideoReady(VideoMeta {
            width: 1920,
            height: 1080,
            frame_count: 240,
            timecodes: Timecodes::from_cfr(24_000, 1_001).expect("cfr"),
            keyframes: vec![0, 24],
            sar: (1, 1),
        }));
        s.handle_media_event(MediaEvent::AudioTracks {
            entries,
            active_stream_index: Some(1),
        });
        assert_eq!(s.shell.dialogs.open, Some(ActiveDialog::ChooseAudioTrack));
    }
    h_async.run();
    h_async.key_press(egui::Key::Escape);
    h_async.run_steps(2);
    let s_async = shared_async.borrow();
    assert_eq!(s_async.shell.dialogs.open, None);
    assert!(s_async.audio.is_none());
    assert!(s_async.audio_path.is_none());
    assert_eq!(s_async.shell.audio_tracks, [] as [(i32, String); 0]);
    assert!(
        s_async.video_path.is_some() && s_async.shell.has_loaded_video(),
        "cancelling ChooseAudioTrack must keep video open"
    );
}

#[test]
fn w12_close_video_keeps_audio_open_and_playable() {
    let mut app = EditorApp::new_without_demo_media(ScriptFile::new_default());
    let tc = Timecodes::from_cfr(24_000, 1_001).expect("cfr");
    app.shell.attach_video(tc, 240, vec![0], 1920, 1080);
    app.video_path = Some(PathBuf::from("sample_video.mkv"));
    app.audio = Some(Box::new(WavAudioProvider::synthetic(10_000, 48_000)));
    app.audio_path = Some(PathBuf::from("sample_video.mkv"));
    app.shell.audio_tracks = vec![(1, "#1: aac [jpn]".to_owned())];
    app.shell.active_audio_track = Some(1);

    app.execute_command("video/close").expect("close video");
    assert!(app.video_path.is_none());
    assert!(!app.shell.has_loaded_video());
    assert!(
        app.audio.is_some() && app.audio_path.is_some(),
        "video/close must keep loaded audio open"
    );
    app.execute_command("audio/play/selection")
        .expect("audio remains playable after closing video");
}

#[test]
fn w12_deinterlace_defaults_off_and_propagates_and_pan_reset_custom_ar_dummy_work() {
    struct SpyFactory {
        deinterlace_history: Arc<Mutex<Vec<DeinterlaceMode>>>,
    }
    impl MediaFactory for SpyFactory {
        fn open_video(
            &mut self,
            _path: &Path,
            _ctx: &egui::Context,
            _ass_text: String,
        ) -> Result<Box<dyn VideoProvider>, String> {
            Ok(Box::new(SpyVideoProvider {
                inner: DummyVideoProvider::new(1920, 1080, 24_000, 240),
                deinterlace_history: Arc::clone(&self.deinterlace_history),
            }))
        }
        fn open_audio(
            &mut self,
            _path: &Path,
            _ctx: &egui::Context,
        ) -> Result<Box<dyn AudioProvider>, String> {
            Ok(Box::new(WavAudioProvider::synthetic(12_000, 48_000)))
        }
    }

    let mut app = EditorApp::new_without_demo_media(ScriptFile::new_default());
    assert_eq!(
        app.shell.settings.video.deinterlace_mode,
        DeinterlaceMode::Off
    );
    assert_eq!(
        (
            DummyVideoConfig::default().width,
            DummyVideoConfig::default().height
        ),
        (1920, 1080)
    );

    let history = Arc::new(Mutex::new(Vec::new()));
    app.factory = Some(Box::new(SpyFactory {
        deinterlace_history: Arc::clone(&history),
    }));
    let ctx = egui::Context::default();
    app.open_video(Path::new("sample_deint.mkv"), &ctx)
        .expect("open video pushes settings deinterlace_mode");
    app.execute_command("video/deinterlace/tff").expect("tff");
    app.execute_command("video/deinterlace/bff").expect("bff");
    app.execute_command("video/deinterlace/auto").expect("auto");
    app.execute_command("video/deinterlace/off").expect("off");
    assert_eq!(
        *history.lock().expect("lock"),
        vec![
            DeinterlaceMode::Off,
            DeinterlaceMode::TopFieldFirst,
            DeinterlaceMode::BottomFieldFirst,
            DeinterlaceMode::Auto,
            DeinterlaceMode::Off,
        ]
    );

    // Dummy video default opens 1920x1080 and populates extended VideoDetailsInfo.
    app.open_dummy_video(DummyVideoConfig::default());
    assert_eq!(app.shell.video_details.width, 1920);
    assert_eq!(app.shell.video_details.height, 1080);
    assert_eq!(app.shell.video_details.decoder_name, "Dummy Video");
    assert_eq!(app.shell.video_details.codec_name, "RGBA8");

    // Reset Video Pan & Custom Aspect Ratio.
    app.shell.video.display.pan.x = 64.0;
    app.shell.video.display.pan.y = -48.0;
    app.shell.video.zoom_mode = ZoomMode::Fixed;
    app.execute_command("video/pan/reset").expect("reset pan");
    assert_eq!(app.shell.video.display.pan.x, 0.0);
    assert_eq!(app.shell.video.display.pan.y, 0.0);
    assert_eq!(app.shell.video.zoom_mode, ZoomMode::Fit);

    app.execute_command("video/opt/ar/custom")
        .expect("open custom ar");
    assert_eq!(
        app.shell.dialogs.open,
        Some(ActiveDialog::CustomAspectRatio)
    );
    app.shell.dialogs.custom_ar_input = "2.39".to_owned();
    let shared_ar = Rc::new(RefCell::new(app));
    let ui_ar = Rc::clone(&shared_ar);
    let mut h_ar = Harness::builder()
        .with_size(egui::Vec2::new(1280.0, 800.0))
        .with_accessibility_check(false)
        .build_ui(move |ui| {
            ui_ar.borrow_mut().show(ui, &ZeroClock);
        });
    h_ar.run();
    h_ar.get_by_label("OK").click();
    h_ar.run_steps(2);
    match shared_ar.borrow().shell.video.display.aspect_mode {
        AspectRatioMode::Custom(r) => assert!((r - 2.39).abs() < 1e-6),
        other => panic!("expected Custom(2.39), got {other:?}"),
    }
}

#[test]
fn w12_eyedropper_applies_undoable_c_3c_4c_and_copies_hex_to_clipboard() {
    let mut script = ScriptFile::new_default();
    script
        .ensure_events_section_mut()
        .push_event(AssEvent::dialogue(
            AssTime::ZERO,
            AssTime::from_cs(200),
            "Styled line".to_owned(),
        ));
    let mut app = EditorApp::new_without_demo_media(script);
    app.shell.doc.set_selection(Some(0), &[0]);

    // Primary color -> `\c&HBBGGRR&` + copies `#RRGGBB`
    app.shell.video.last_eyedropper_pick = Some(EyedropperPick {
        target: EyedropperTarget::Primary,
        script_x: 100,
        script_y: 200,
        rgba: [0xAB, 0x12, 0x34, 0xFF],
        hex_rgb: "#AB1234".to_owned(),
        ass_bgr: "&H3412AB&".to_owned(),
        ass_tag: r"\1c&H3412AB&".to_owned(),
    });
    process_pending_visual_events(&mut app);
    let txt_after_primary = app
        .shell
        .doc
        .script()
        .events_section()
        .expect("sec")
        .get_event(0)
        .expect("ev0")
        .text()
        .to_owned();
    assert_eq!(txt_after_primary, r"{\c&H3412AB&}Styled line");
    assert_eq!(app.clipboard, "#AB1234");
    assert_eq!(app.shell.pending_copy_text.as_deref(), Some("#AB1234"));

    // Outline color -> `\3c&HBBGGRR&`
    app.shell.video.last_eyedropper_pick = Some(EyedropperPick {
        target: EyedropperTarget::Outline,
        script_x: 100,
        script_y: 200,
        rgba: [0x10, 0x20, 0x30, 0xFF],
        hex_rgb: "#102030".to_owned(),
        ass_bgr: "&H302010&".to_owned(),
        ass_tag: r"\3c&H302010&".to_owned(),
    });
    process_pending_visual_events(&mut app);
    let txt_after_outline = app
        .shell
        .doc
        .script()
        .events_section()
        .expect("sec")
        .get_event(0)
        .expect("ev0")
        .text()
        .to_owned();
    assert!(txt_after_outline.contains(r"\3c&H302010&"));
    assert!(txt_after_outline.contains(r"\c&H3412AB&"));

    // Shadow color -> `\4c&HBBGGRR&`
    app.shell.video.last_eyedropper_pick = Some(EyedropperPick {
        target: EyedropperTarget::Shadow,
        script_x: 100,
        script_y: 200,
        rgba: [0x01, 0x02, 0x03, 0xFF],
        hex_rgb: "#010203".to_owned(),
        ass_bgr: "&H030201&".to_owned(),
        ass_tag: r"\4c&H030201&".to_owned(),
    });
    process_pending_visual_events(&mut app);
    let txt_after_shadow = app
        .shell
        .doc
        .script()
        .events_section()
        .expect("sec")
        .get_event(0)
        .expect("ev0")
        .text()
        .to_owned();
    assert!(txt_after_shadow.contains(r"\4c&H030201&"));

    // Undo reverts each eyedropper step cleanly back to original line text.
    app.execute_command("edit/undo").expect("undo shadow");
    app.execute_command("edit/undo").expect("undo outline");
    app.execute_command("edit/undo").expect("undo primary");
    let reverted = app
        .shell
        .doc
        .script()
        .events_section()
        .expect("sec")
        .get_event(0)
        .expect("ev0")
        .text()
        .to_owned();
    assert_eq!(reverted, "Styled line");
}

#[test]
fn w12_gpu_spectrum_flag_preserved_and_video_tc_kf_recent_lists_persist_across_restart() {
    let dir = TempDir::new().expect("tempdir");
    let settings_path = dir.path().join("settings.json");

    let mut app = EditorApp::new_without_demo_media(ScriptFile::new_default());
    app.settings_path = Some(settings_path.clone());
    app.shell.audio.use_gpu_spectrum = true;

    let wav_path = dir.path().join("tone.wav");
    {
        let spec = hound::WavSpec {
            channels: 1,
            sample_rate: 48_000,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        };
        let mut writer = hound::WavWriter::create(&wav_path, spec).expect("wav");
        for _ in 0..4_800 {
            writer.write_sample(0i16).expect("sample");
        }
        writer.finalize().expect("finalize");
    }
    let ctx = egui::Context::default();
    app.open_audio(&wav_path, &ctx).expect("open wav");
    assert!(app.shell.audio.use_gpu_spectrum);
    app.shell.detach_audio();
    assert!(app.shell.audio.use_gpu_spectrum);

    // Record real recent video/timecodes/keyframes/audio + verify `?dummy:` & procedural Blank/Noise never get stored.
    app.shell
        .record_recent_video(PathBuf::from("?dummy:23.976:100:1920:1080:0:0:0:"));
    app.shell
        .record_recent_video(PathBuf::from("sample_ep01.mkv"));
    app.shell
        .record_recent_timecodes(PathBuf::from("sample_tc.txt"));
    app.shell
        .record_recent_keyframes(PathBuf::from("sample_kf.txt"));
    app.execute_command("audio/open/blank").expect("open blank");
    app.execute_command("audio/open/noise").expect("open noise");
    app.flush_ui_state_save();

    let mut app2 = EditorApp::new_without_demo_media(ScriptFile::new_default());
    app2.load_settings(&settings_path).expect("reload settings");
    assert_eq!(
        app2.shell.file_menu.recent_videos,
        vec![PathBuf::from("sample_ep01.mkv")]
    );
    assert_eq!(
        app2.shell.file_menu.recent_timecodes,
        vec![PathBuf::from("sample_tc.txt")]
    );
    assert_eq!(
        app2.shell.file_menu.recent_keyframes,
        vec![PathBuf::from("sample_kf.txt")]
    );
    assert_eq!(app2.shell.file_menu.recent_audios, vec![wav_path]);
}

#[test]
fn w12_close_audio_keeps_video_loaded_and_playable() {
    let dir = TempDir::new().expect("tempdir");
    let wav_path = dir.path().join("close_audio_keep_video.wav");
    {
        let spec = hound::WavSpec {
            channels: 1,
            sample_rate: 48_000,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        };
        let mut writer = hound::WavWriter::create(&wav_path, spec).expect("wav");
        for _ in 0..4_800 {
            writer.write_sample(100i16).expect("sample");
        }
        writer.finalize().expect("finalize");
    }

    let mut app = EditorApp::new_without_demo_media(ScriptFile::new_default());
    let tc = Timecodes::from_cfr(24_000, 1_001).expect("cfr");
    app.shell.attach_video(tc, 240, vec![0, 24], 1920, 1080);
    app.video_path = Some(PathBuf::from("sample_video.mkv"));
    app.shell.file_menu.video_path_loaded = true;
    app.open_wav_audio(&wav_path).expect("open wav");
    assert!(app.audio.is_some());
    assert!(app.audio_path.is_some());
    app.shell.playback.as_mut().expect("pb").play(&ZeroClock);

    app.execute_command("audio/close").expect("close audio");
    assert!(app.audio.is_none());
    assert!(app.audio_path.is_none());
    assert_eq!(app.shell.audio_tracks, [] as [(i32, String); 0]);
    assert_eq!(app.shell.active_audio_track, None);
    assert!(app.video_path.is_some());
    assert!(app.shell.has_loaded_video());
    let pb = app.shell.playback.as_mut().expect("video playback intact");
    assert!(pb.is_playing(), "audio/close must not stop playing video");
    pb.seek_frame(24);
    assert_eq!(pb.current_frame(), 24);
}

fn write_stereo_test_wav_24bit(path: &Path) {
    let spec = hound::WavSpec {
        channels: 2,
        sample_rate: 48_000,
        bits_per_sample: 24,
        sample_format: hound::SampleFormat::Int,
    };
    let mut writer = hound::WavWriter::create(path, spec).expect("create 24-bit wav");
    // 1.0 s = 48,000 stereo frames: L = +4_000_000 (~+0.477), R = -2_000_000 (~-0.238)
    for _ in 0..48_000 {
        writer.write_sample(4_000_000i32).expect("L");
        writer.write_sample(-2_000_000i32).expect("R");
    }
    writer.finalize().expect("finalize");
}

fn write_stereo_test_wav_32f(path: &Path) {
    let spec = hound::WavSpec {
        channels: 2,
        sample_rate: 48_000,
        bits_per_sample: 32,
        sample_format: hound::SampleFormat::Float,
    };
    let mut writer = hound::WavWriter::create(path, spec).expect("create 32f wav");
    for _ in 0..48_000 {
        writer.write_sample(0.4f32).expect("L");
        writer.write_sample(-0.7f32).expect("R");
    }
    writer.finalize().expect("finalize");
}

#[test]
fn w12_save_selected_line_audio_multiline_and_stereo_24bit_and_32f_lossless_export() {
    let dir = TempDir::new().expect("tempdir");
    let src_24 = dir.path().join("stereo_24.wav");
    let out_24 = dir.path().join("clip_24.wav");
    let src_32f = dir.path().join("stereo_32f.wav");
    let out_32f = dir.path().join("clip_32f.wav");
    let out_blank = dir.path().join("clip_blank.wav");
    write_stereo_test_wav_24bit(&src_24);
    write_stereo_test_wav_32f(&src_32f);

    let mut script = ScriptFile::new_default();
    let sec = script.ensure_events_section_mut();
    sec.push_event(AssEvent::dialogue(
        AssTime::from_cs(10),
        AssTime::from_cs(25),
        "Line 0".to_owned(),
    ));
    sec.push_event(AssEvent::dialogue(
        AssTime::from_cs(50),
        AssTime::from_cs(80),
        "Line 1".to_owned(),
    ));
    sec.push_event(AssEvent::dialogue(
        AssTime::from_cs(90),
        AssTime::from_cs(100),
        "Line 2".to_owned(),
    ));

    let wait_export = |app: &mut EditorApp| {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while app.is_wav_export_in_progress() && std::time::Instant::now() < deadline {
            app.media_pre_show(&ZeroClock);
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(!app.is_wav_export_in_progress());
    };

    // 1. Multi-line selection (lines 0 & 1 -> [100ms..800ms]) exports 700ms Stereo 48kHz 24-bit WAV.
    let mut app = EditorApp::new_without_demo_media(script);
    app.open_wav_audio(&src_24).expect("open 24bit wav");
    app.shell.doc.set_selection(Some(0), &[0, 1]);
    app.shell.grid.model.set_selection(Some(0), &[0, 1]);
    app.file_dialogs = Some(Box::new(MockSaveDialogs(Some(out_24.clone()))));
    app.execute_command("audio/save/clip")
        .expect("export 24bit clip");
    wait_export(&mut app);

    let mut r24 = hound::WavReader::open(&out_24).expect("read out_24");
    assert_eq!(r24.spec().channels, 2);
    assert_eq!(r24.spec().sample_rate, 48_000);
    assert_eq!(r24.spec().bits_per_sample, 24);
    assert_eq!(r24.spec().sample_format, hound::SampleFormat::Int);
    let s24: Vec<i32> = r24.samples::<i32>().map(|x| x.expect("sample")).collect();
    assert_eq!(s24.len(), 33_600 * 2); // 700ms * 48kHz * 2ch
    assert_eq!(s24[0], 4_000_000);
    assert_eq!(s24[1], -2_000_000);

    // 2. Single line (active selection) exports Stereo 48kHz 32-bit IEEE Float WAV.
    app.open_wav_audio(&src_32f).expect("open 32f wav");
    app.shell.doc.set_selection(Some(0), &[0]);
    app.shell.grid.model.set_selection(Some(0), &[0]);
    app.shell.audio.active_selection.start_ms = 100;
    app.shell.audio.active_selection.end_ms = 350;
    app.file_dialogs = Some(Box::new(MockSaveDialogs(Some(out_32f.clone()))));
    app.execute_command("audio/save/clip")
        .expect("export 32f clip");
    wait_export(&mut app);

    let mut r32f = hound::WavReader::open(&out_32f).expect("read out_32f");
    assert_eq!(r32f.spec().channels, 2);
    assert_eq!(r32f.spec().sample_rate, 48_000);
    assert_eq!(r32f.spec().bits_per_sample, 32);
    assert_eq!(r32f.spec().sample_format, hound::SampleFormat::Float);
    let s32f: Vec<f32> = r32f.samples::<f32>().map(|x| x.expect("sample")).collect();
    assert_eq!(s32f.len(), 12_000 * 2); // 250ms * 48kHz * 2ch
    assert!((s32f[0] - 0.4).abs() < 1e-6);
    assert!((s32f[1] + 0.7).abs() < 1e-6);

    // 3. Procedural 2h30 Blank Audio cleanly falls back to 1ch 16-bit PCM WAV.
    app.execute_command("audio/open/blank").expect("open blank");
    app.shell.audio.active_selection.start_ms = 0;
    app.shell.audio.active_selection.end_ms = 100;
    app.file_dialogs = Some(Box::new(MockSaveDialogs(Some(out_blank.clone()))));
    app.execute_command("audio/save/clip")
        .expect("export blank fallback clip");
    wait_export(&mut app);
    let rb = hound::WavReader::open(&out_blank).expect("read out_blank");
    assert_eq!(rb.spec().channels, 1);
    assert_eq!(rb.spec().bits_per_sample, 16);
    assert_eq!(rb.spec().sample_format, hound::SampleFormat::Int);
}
