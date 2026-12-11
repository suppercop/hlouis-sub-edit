//! W19 P1 S2 regression tests (H-11, R-11, R-14). Every name and number is invented.
//!
//! This module is a child of `transport` so it can reach the private frame-sync functions.

use super::*;
use crate::media::{MediaFactory, VideoMeta, VideoProvider};
use std::fmt::Write as _;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

struct ManualClock;
impl Clock for ManualClock {
    fn now_ns(&self) -> u64 {
        0
    }
}

/// Video that records every subtitle text pushed to the renderer and can serve raw pixels.
struct SpyVideo {
    tc: keyframes::Timecodes,
    width: u32,
    height: u32,
    frames: u32,
    raw: Vec<u8>,
    pushed: Arc<Mutex<Vec<String>>>,
}

impl SpyVideo {
    fn new(width: u32, height: u32, frames: u32, pushed: Arc<Mutex<Vec<String>>>) -> Self {
        Self {
            tc: keyframes::Timecodes::from_cfr(24_000, 1_001).expect("cfr"),
            width,
            height,
            frames,
            raw: Vec::new(),
            pushed,
        }
    }
}

impl VideoProvider for SpyVideo {
    fn width(&self) -> u32 {
        self.width
    }
    fn height(&self) -> u32 {
        self.height
    }
    fn frame_count(&self) -> u32 {
        self.frames
    }
    fn timecodes(&self) -> &keyframes::Timecodes {
        &self.tc
    }
    fn keyframes(&self) -> &[u32] {
        &[0]
    }
    fn frame_rgba(&self, _frame: u32) -> Option<&[u8]> {
        None
    }
    fn raw_frame_rgba(&self, _frame: u32) -> Option<&[u8]> {
        (!self.raw.is_empty()).then_some(self.raw.as_slice())
    }
    fn set_subtitles_with_epoch(&mut self, ass_text: String, _epoch: u64) {
        self.pushed.lock().expect("lock").push(ass_text);
    }
}

struct SpyFactory;
impl MediaFactory for SpyFactory {
    fn open_video(
        &mut self,
        _path: &Path,
        _ctx: &egui::Context,
        _ass_text: String,
    ) -> Result<Box<dyn VideoProvider>, String> {
        Ok(Box::new(SpyVideo::new(
            640,
            360,
            1_000,
            Arc::new(Mutex::new(Vec::new())),
        )))
    }
    fn open_audio(
        &mut self,
        _path: &Path,
        _ctx: &egui::Context,
    ) -> Result<Box<dyn crate::media::AudioProvider>, String> {
        Err("no audio".to_owned())
    }
}

fn meta() -> VideoMeta {
    VideoMeta {
        width: 640,
        height: 360,
        frame_count: 1_000,
        timecodes: keyframes::Timecodes::from_cfr(24_000, 1_001).expect("cfr"),
        keyframes: vec![0],
        sar: (1, 1),
    }
}

const HEADER: &str = "[Script Info]\nScriptType: v4.00+\nPlayResX: 640\nPlayResY: 360\n\n\
[V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\n\
Style: Default,Arial,48,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1\n\n\
[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n";

/// Writes a subtitle whose project garbage links `video` (a file name next to it), with a saved
/// video position, zoom and active line.
fn write_linked_sub(
    dir: &Path,
    name: &str,
    video: Option<&str>,
    position: u32,
    extra_lines: usize,
) -> PathBuf {
    let mut text = String::from(HEADER);
    text.push_str("Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,line one\n");
    text.push_str("Dialogue: 0,0:00:05.00,0:00:06.00,Default,,0,0,0,,line two\n");
    text.push_str("Dialogue: 0,0:00:10.00,0:00:11.00,Default,,0,0,0,,line three\n");
    for i in 0..extra_lines {
        let _ = writeln!(
            text,
            "Dialogue: 0,0:01:00.00,0:01:01.00,Default,,0,0,0,,filler {i}"
        );
    }
    text.push_str("\n[Aegisub Project Garbage]\n");
    if let Some(v) = video {
        let _ = writeln!(text, "Video File: {v}");
    }
    let _ = write!(
        text,
        "Video Position: {position}\nVideo Zoom Percent: 0.5\nActive Line: 2\n"
    );
    let path = dir.join(name);
    std::fs::write(&path, text).expect("write sub");
    path
}

struct Setup {
    app: EditorApp,
    dir: tempfile::TempDir,
    ctx: egui::Context,
}

fn setup(mode: settings::LinkedFilesMode) -> Setup {
    let dir = tempfile::tempdir().expect("tempdir");
    for v in ["ep01.mkv", "ep02.mkv", "ep03.mkv"] {
        std::fs::write(dir.path().join(v), b"x").expect("write video");
    }
    let mut app = EditorApp::new_without_demo_media(ass_core::ScriptFile::new_default());
    app.autosave_cfg = autosave::AutosaveConfig::from_base_dir(dir.path());
    app.factory = Some(Box::new(SpyFactory));
    app.shell.settings.general.save_ui_state_in_script = true;
    app.shell.settings.general.autoload_linked_files = mode;
    app.shell.video.auto_scroll_video = true;
    Setup {
        app,
        dir,
        ctx: egui::Context::default(),
    }
}

impl Setup {
    /// Opens `name` as the current video and completes its attach, as the media poll does.
    fn open_and_attach(&mut self, name: &str) {
        let path = self.dir.path().join(name);
        self.app.open_video(&path, &self.ctx).expect("open video");
        self.app.apply_meta(&meta(), None, false);
        assert_eq!(self.app.video_path.as_deref(), Some(path.as_path()));
        assert_eq!(self.frame(), 0);
    }

    fn frame(&self) -> u32 {
        self.app
            .shell
            .playback
            .as_ref()
            .map_or(u32::MAX, playback::PlaybackController::current_frame)
    }

    fn zoom_tenths(&self) -> u16 {
        self.app.shell.video.zoom_tenths
    }
}

#[test]
fn h11_always_mode_view_goes_to_the_linked_video_not_the_open_one() {
    let mut t = setup(settings::LinkedFilesMode::Always);
    t.open_and_attach("ep01.mkv");
    let zoom_before = t.zoom_tenths();
    let sub = write_linked_sub(t.dir.path(), "ep02.ass", Some("ep02.mkv"), 7, 0);
    t.app.open_file(&sub).expect("open sub");
    // The linked video is now opening; its attach must receive the saved position and zoom.
    assert_eq!(
        t.app.video_path.as_deref(),
        Some(t.dir.path().join("ep02.mkv").as_path())
    );
    t.app.apply_meta(&meta(), None, false);
    assert_eq!(t.frame(), 7, "saved position lost to the previous video");
    assert_eq!(
        t.zoom_tenths(),
        500,
        "saved zoom lost to the previous video"
    );
    assert_ne!(zoom_before, 500);
}

#[test]
fn h11_ask_mode_open_video_is_not_moved_and_yes_applies_to_the_linked_video() {
    let mut t = setup(settings::LinkedFilesMode::Ask);
    t.open_and_attach("ep01.mkv");
    let sub = write_linked_sub(t.dir.path(), "ep02.ass", Some("ep02.mkv"), 7, 0);
    t.app.open_file(&sub).expect("open sub");
    assert_eq!(
        t.app.pending_remembered_video.as_deref(),
        Some(t.dir.path().join("ep02.mkv").as_path())
    );
    assert_eq!(
        t.frame(),
        0,
        "the previous video was seeked to another video's position"
    );
    assert_eq!(
        t.zoom_tenths(),
        1000,
        "the previous video took another video's zoom"
    );
    // The user answers Yes: the prompt opens the video and its attach applies the view.
    let vid = t.app.pending_remembered_video.take().expect("prompt");
    t.app.open_video(&vid, &t.ctx).expect("open linked");
    t.app.apply_meta(&meta(), None, false);
    assert_eq!(t.frame(), 7);
    assert_eq!(t.zoom_tenths(), 500);
}

#[test]
fn h11_declined_prompt_then_another_video_never_gets_the_view() {
    let mut t = setup(settings::LinkedFilesMode::Ask);
    t.open_and_attach("ep01.mkv");
    let sub = write_linked_sub(t.dir.path(), "ep02.ass", Some("ep02.mkv"), 7, 0);
    t.app.open_file(&sub).expect("open sub");
    t.app.pending_remembered_video = None; // user declines
    t.open_and_attach("ep03.mkv");
    assert_eq!(
        t.frame(),
        0,
        "a position saved for ep02 was applied to ep03"
    );
    assert_eq!(t.zoom_tenths(), 1000);
    assert!(t.app.transport.pending_project_video_pos.is_none());
    assert!(t.app.transport.pending_project_video_zoom.is_none());
}

#[test]
fn h11_never_mode_and_missing_link_do_not_apply_to_an_unrelated_open_video() {
    for (mode, link) in [
        (settings::LinkedFilesMode::Never, Some("ep02.mkv")),
        (settings::LinkedFilesMode::Always, None),
    ] {
        let mut t = setup(mode);
        t.open_and_attach("ep01.mkv");
        let sub = write_linked_sub(t.dir.path(), "ep02.ass", link, 7, 0);
        t.app.open_file(&sub).expect("open sub");
        assert_eq!(
            t.frame(),
            0,
            "{mode:?} {link:?}: ep01 must not take the view"
        );
        assert_eq!(t.zoom_tenths(), 1000, "{mode:?} {link:?}");
    }
}

#[test]
fn h11_same_video_is_seeked_and_the_active_line_does_not_seek_it_back() {
    for mode in [
        settings::LinkedFilesMode::Always,
        settings::LinkedFilesMode::Ask,
        settings::LinkedFilesMode::Never,
    ] {
        let mut t = setup(mode);
        t.open_and_attach("ep01.mkv");
        t.app.shell.last_pane_rects.audio = Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::vec2(800.0, 120.0),
        ));
        let sub = write_linked_sub(t.dir.path(), "ep01.ass", Some("ep01.mkv"), 7, 0);
        t.app.open_file(&sub).expect("open sub");
        assert_eq!(t.frame(), 7, "{mode:?}: saved position not applied");
        assert_eq!(t.app.shell.doc.active_line(), Some(2));
        // Next frame: the active line (about 10 s, frame ~240) must not override the position.
        t.app.sync_audio_pre_show();
        assert_eq!(
            t.frame(),
            7,
            "{mode:?}: active-line auto-seek overwrote the position"
        );
        // Later line changes still auto-seek.
        t.app.shell.doc.set_selection(Some(1), &[1]);
        t.app.sync_audio_pre_show();
        assert!(
            t.frame() > 100,
            "{mode:?}: normal auto-seek on a later line change is gone (frame {})",
            t.frame()
        );
    }
}

#[test]
fn h11_large_deferred_open_applies_after_the_hooks() {
    let mut t = setup(settings::LinkedFilesMode::Ask);
    t.open_and_attach("ep01.mkv");
    let sub = write_linked_sub(t.dir.path(), "big.ass", Some("ep02.mkv"), 7, 2_100);
    t.app.open_file(&sub).expect("open big sub");
    assert!(
        t.app.pending_post_open.is_some(),
        "must take the deferred route"
    );
    assert_eq!(t.frame(), 0);
    t.app.flush_pending_post_open();
    assert_eq!(
        t.frame(),
        0,
        "ep01 took ep02's position after the deferred hooks"
    );
    let vid = t
        .app
        .pending_remembered_video
        .take()
        .expect("prompt after hooks");
    t.app.open_video(&vid, &t.ctx).expect("open linked");
    t.app.apply_meta(&meta(), None, false);
    assert_eq!(t.frame(), 7);

    // Same video: applied once the deferred hooks ran.
    let mut t = setup(settings::LinkedFilesMode::Never);
    t.open_and_attach("ep02.mkv");
    let sub = write_linked_sub(t.dir.path(), "big.ass", Some("ep02.mkv"), 7, 2_100);
    t.app.open_file(&sub).expect("open big sub");
    t.app.flush_pending_post_open();
    assert_eq!(t.frame(), 7);
}

#[test]
fn h11_non_ass_import_clears_a_stale_pending_view() {
    let mut t = setup(settings::LinkedFilesMode::Ask);
    let sub = write_linked_sub(t.dir.path(), "ep02.ass", Some("ep02.mkv"), 7, 0);
    t.app.open_file(&sub).expect("open sub");
    assert_eq!(t.app.transport.pending_project_video_pos, Some(7));
    let srt = t.dir.path().join("plain.srt");
    std::fs::write(&srt, "1\n00:00:01,000 --> 00:00:02,000\nhello\n\n").expect("write srt");
    t.app.open_file(&srt).expect("open srt");
    assert!(t.app.transport.pending_project_video_pos.is_none());
    assert!(t.app.transport.pending_project_video_zoom.is_none());
}

// ---------------------------------------------------------------------------------------------
// R-11: a multi-line visual drag on the second subtitle reaches the renderer while paused.
// ---------------------------------------------------------------------------------------------

fn second_sub_app() -> (EditorApp, Arc<Mutex<Vec<String>>>, tempfile::TempDir) {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut app = EditorApp::new_without_demo_media(crate::build_demo_script(3));
    app.autosave_cfg = autosave::AutosaveConfig::from_base_dir(dir.path());
    let sec_path = dir.path().join("sec.ass");
    let mut text = String::from(HEADER);
    text.push_str("Dialogue: 0,0:00:00.00,0:00:30.00,Default,,0,0,0,,Second original\n");
    std::fs::write(&sec_path, text).expect("write second");
    app.set_second_subtitle_mode(second_sub::SecondSubMode::Editable);
    app.open_second_subtitle(&sec_path).expect("open second");
    {
        let sec = app.second_sub.as_mut().expect("second");
        sec.video_target = second_sub::VideoSubTarget::Second;
        sec.edit_target = second_sub::EditTarget::Second;
    }
    let pushed = Arc::new(Mutex::new(Vec::new()));
    app.video = Box::new(SpyVideo::new(640, 360, 1_000, Arc::clone(&pushed)));
    app.apply_meta(&meta(), None, false);
    (app, pushed, dir)
}

fn last_push(pushed: &Arc<Mutex<Vec<String>>>) -> String {
    pushed
        .lock()
        .expect("lock")
        .last()
        .cloned()
        .unwrap_or_default()
}

#[test]
fn r11_paused_second_subtitle_drag_preview_reaches_the_renderer() {
    let (mut app, pushed, _dir) = second_sub_app();
    let ctx = egui::Context::default();
    app.sync_script_outputs(&ctx, &ManualClock);
    assert!(last_push(&pushed).contains("Second original"));

    app.visual_drag
        .test_begin_preview(true, vec![(0, "Second DRAGGED".to_owned())]);
    app.sync_script_outputs(&ctx, &ManualClock);
    assert!(
        last_push(&pushed).contains("Second DRAGGED"),
        "paused second-subtitle drag preview never reached the renderer: {}",
        last_push(&pushed)
    );
    assert_eq!(
        app.transport.last_visual_preview_rev,
        app.visual_drag.multi_preview_rev()
    );

    // Drag ends: the committed text is pushed again, the preview does not stick.
    app.visual_drag.cancel_active_drag();
    app.sync_script_outputs(&ctx, &ManualClock);
    let after = last_push(&pushed);
    assert!(
        after.contains("Second original") && !after.contains("DRAGGED"),
        "{after}"
    );
}

#[test]
fn r11_main_document_drag_never_leaks_into_the_second_subtitle_video() {
    let (mut app, pushed, _dir) = second_sub_app();
    let ctx = egui::Context::default();
    app.sync_script_outputs(&ctx, &ManualClock);
    let before = pushed.lock().expect("lock").len();
    app.visual_drag
        .test_begin_preview(false, vec![(0, "MAIN DRAGGED".to_owned())]);
    app.sync_script_outputs(&ctx, &ManualClock);
    app.sync_script_outputs(&ctx, &ManualClock);
    let all = pushed.lock().expect("lock").join("\n");
    assert!(
        !all.contains("MAIN DRAGGED"),
        "main drag leaked into the second video"
    );
    assert_eq!(
        pushed.lock().expect("lock").len(),
        before,
        "no extra push expected"
    );
    assert_eq!(app.transport.last_visual_preview_rev, 0);
}

// ---------------------------------------------------------------------------------------------
// R-14: frame capture fallback and frame check use the upright size and the pending text.
// ---------------------------------------------------------------------------------------------

type RenderCall = (u32, u32, usize, String);
struct RecordingRenderer(Arc<Mutex<Vec<RenderCall>>>);
impl crate::media::SubtitleRenderer for RecordingRenderer {
    fn render_over_frame(
        &self,
        script: &ass_core::ScriptFile,
        _time_ms: i64,
        width: u32,
        height: u32,
        frame_rgba: &mut [u8],
    ) -> Vec<crate::media::SubtitleBBox> {
        let first = script
            .events()
            .next()
            .map_or_else(String::new, |e| e.text().to_owned());
        self.0
            .lock()
            .expect("lock")
            .push((width, height, frame_rgba.len(), first));
        Vec::new()
    }
}

/// A 4x2 coded frame whose pixel `i` has red channel `i`.
fn coded_4x2() -> Vec<u8> {
    (0..8u8).flat_map(|i| [i, 0, 0, 255]).collect()
}

#[test]
fn r14_capture_fallback_is_upright_and_draws_the_pending_text_at_that_size() {
    let mut script = crate::build_demo_script(2);
    script
        .events_section_mut()
        .expect("events")
        .get_event_mut(0)
        .expect("event 0")
        .set_text("committed text".to_owned());
    let mut app = EditorApp::new_without_demo_media(script);
    let tc = keyframes::Timecodes::from_cfr(24_000, 1_001).expect("tc");
    app.shell.attach_video(tc, 4, vec![0], 4, 2);
    let mut video = SpyVideo::new(4, 2, 4, Arc::new(Mutex::new(Vec::new())));
    video.raw = coded_4x2();
    app.video = Box::new(video);
    app.apply_auto_display_rotation(90);
    assert_eq!(app.upright_video_dimensions(), (2, 4));
    app.shell
        .doc
        .amend_text(0, "typing", "typed but not flushed")
        .expect("amend");
    let calls = Arc::new(Mutex::new(Vec::new()));
    app.renderer = Box::new(RecordingRenderer(Arc::clone(&calls)));

    let (w, h, rgba) =
        crate::tools_host::capture_video_frame_rgba(&mut app, false).expect("capture");
    assert_eq!((w, h), (2, 4), "returned size must be the upright size");
    assert_eq!(rgba.len(), 2 * 4 * 4, "buffer must match the returned size");
    // 90 degrees clockwise: the top row of the coded frame (pixels 0..4) becomes the right column.
    let red: Vec<u8> = rgba.chunks(4).map(|p| p[0]).collect();
    assert_eq!(
        red,
        vec![4, 0, 5, 1, 6, 2, 7, 3],
        "pixels not rotated upright"
    );
    let calls = calls.lock().expect("lock");
    assert_eq!(calls.len(), 1);
    assert_eq!((calls[0].0, calls[0].1, calls[0].2), (2, 4, 2 * 4 * 4));
    assert_eq!(calls[0].3, "typed but not flushed", "pending text missing");
}

#[test]
fn r14_capture_fallback_without_rotation_is_unchanged() {
    let mut app = EditorApp::new_without_demo_media(crate::build_demo_script(1));
    let tc = keyframes::Timecodes::from_cfr(24_000, 1_001).expect("tc");
    app.shell.attach_video(tc, 4, vec![0], 4, 2);
    let mut video = SpyVideo::new(4, 2, 4, Arc::new(Mutex::new(Vec::new())));
    video.raw = coded_4x2();
    app.video = Box::new(video);
    app.renderer = Box::new(RecordingRenderer(Arc::new(Mutex::new(Vec::new()))));
    let (w, h, rgba) = crate::tools_host::capture_video_frame_rgba(&mut app, false).expect("cap");
    assert_eq!((w, h), (4, 2));
    assert_eq!(rgba, coded_4x2());
}

#[test]
fn r14_frame_check_runs_on_the_upright_size_with_the_pending_text() {
    let mut app = EditorApp::new_without_demo_media(crate::build_demo_script(2));
    let tc = keyframes::Timecodes::from_cfr(24_000, 1_001).expect("tc");
    app.shell.attach_video(tc, 4, vec![0], 1920, 1080);
    app.video = Box::new(SpyVideo::new(
        1920,
        1080,
        4,
        Arc::new(Mutex::new(Vec::new())),
    ));
    app.apply_auto_display_rotation(270);
    app.shell
        .doc
        .amend_text(0, "typing", "frame check pending")
        .expect("amend");
    let (w, h, script) = crate::tools_host::frame_check_inputs(&app);
    assert_eq!((w, h), (1080, 1920));
    assert_eq!(
        script.events().next().expect("event").text(),
        "frame check pending"
    );
}
