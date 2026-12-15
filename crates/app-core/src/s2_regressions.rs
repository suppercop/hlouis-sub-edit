//! W19 P1 S2 regression tests (H-11, R-11, R-14). Every name and number is invented.
//!
//! This module is a child of `transport` so it can reach the private frame-sync functions.

use super::*;
use crate::media::{MediaEvent, MediaFactory, VideoMeta, VideoProvider};
use std::fmt::Write as _;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

struct ManualClock;
impl Clock for ManualClock {
    fn now_ns(&self) -> u64 {
        0
    }
}

/// Models events already queued by one particular provider instance before the UI polls.
#[derive(Clone, Default)]
struct ProviderTrace {
    queued: Arc<Mutex<Vec<MediaEvent>>>,
    requested: Arc<Mutex<Vec<u32>>>,
    presented: Arc<Mutex<Option<u32>>>,
}

impl ProviderTrace {
    fn queue(&self, event: MediaEvent) {
        self.queued.lock().expect("queue lock").push(event);
    }

    fn requested(&self) -> Vec<u32> {
        self.requested.lock().expect("requests lock").clone()
    }

    fn present(&self, frame: u32) {
        *self.presented.lock().expect("presented lock") = Some(frame);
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
    trace: Option<ProviderTrace>,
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
            trace: None,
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
    fn presented_frame(&self) -> Option<u32> {
        self.trace
            .as_ref()
            .and_then(|trace| *trace.presented.lock().expect("presented lock"))
    }
    fn request_frame(&mut self, frame: u32) {
        if let Some(trace) = self.trace.as_ref() {
            trace.requested.lock().expect("requests lock").push(frame);
        }
    }
    fn poll(&mut self, out: &mut Vec<MediaEvent>) {
        if let Some(trace) = self.trace.as_ref() {
            out.append(&mut trace.queued.lock().expect("queue lock"));
        }
    }
}

#[derive(Default)]
struct SpyFactory {
    trace: Option<ProviderTrace>,
}
impl MediaFactory for SpyFactory {
    fn open_video(
        &mut self,
        _path: &Path,
        _ctx: &egui::Context,
        _ass_text: String,
    ) -> Result<Box<dyn VideoProvider>, String> {
        let mut video = SpyVideo::new(640, 360, 1_000, Arc::new(Mutex::new(Vec::new())));
        video.trace.clone_from(&self.trace);
        Ok(Box::new(video))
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
    setup_in(tempfile::tempdir().expect("tempdir"), mode)
}

fn setup_in(dir: tempfile::TempDir, mode: settings::LinkedFilesMode) -> Setup {
    for v in ["ep01.mkv", "ep02.mkv", "ep03.mkv"] {
        std::fs::write(dir.path().join(v), b"x").expect("write video");
    }
    let mut app = EditorApp::new_without_demo_media(ass_core::ScriptFile::new_default());
    app.autosave_cfg = autosave::AutosaveConfig::from_base_dir(dir.path());
    app.factory = Some(Box::new(SpyFactory::default()));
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

    /// Like `open_and_attach` but without asserting a zero starting frame.
    fn open_and_attach_apply(&mut self, name: &str) {
        let path = self.dir.path().join(name);
        self.app.open_video(&path, &self.ctx).expect("open video");
        self.app.apply_meta(&meta(), None, false);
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

const RESTORED_FRAME: u32 = 17;

fn open_traced_video(t: &mut Setup, path: &Path) -> ProviderTrace {
    let trace = ProviderTrace::default();
    t.app.factory = Some(Box::new(SpyFactory {
        trace: Some(trace.clone()),
    }));
    t.app.open_video(path, &t.ctx).expect("open traced video");
    trace
}

/// 640x360 script, 640x360 provider, no color mismatch. Retain Ask for size checks:
/// turning off the unrelated modal must not be what makes the test work.
fn linked_playhead_trace() -> (Setup, ProviderTrace) {
    let mut t = setup(settings::LinkedFilesMode::Ask);
    t.app.shell.settings.video.check_script_res = 1;
    t.app.shell.settings.video.auto_open_audio = false;
    t.app.shell.settings.video.scene_detection = false;
    t.open_and_attach("ep01.mkv");
    let sub = write_linked_sub(
        t.dir.path(),
        "linked.ass",
        Some("ep02.mkv"),
        RESTORED_FRAME,
        0,
    );
    t.app.open_file(&sub).expect("open linked ASS");
    let accepted = t
        .app
        .pending_remembered_video
        .take()
        .expect("linked prompt");
    let trace = open_traced_video(&mut t, &accepted);
    (t, trace)
}

fn poll_without_line_autoscroll(t: &mut Setup) {
    t.app.media_pre_show(&ManualClock);
    assert!(
        t.app.shell.dialogs.open.is_none(),
        "fixture must not open a resolution or color mismatch prompt"
    );
    // attach_video constructs a fresh VideoPanelState; disable active-line
    // autoscroll after attach to isolate provider event ordering from selection.
    t.app.shell.video.auto_scroll_video = false;
    t.app.media_post_show(&t.ctx, &ManualClock);
}

fn refinement(fps: u64, frames: u32) -> VideoMeta {
    VideoMeta {
        timecodes: keyframes::Timecodes::from_cfr(fps, 1).expect("fixture fps"),
        frame_count: frames,
        keyframes: vec![0, 17, 41],
        ..meta()
    }
}

#[test]
fn w23_linked_playhead_ready_only_restores_frame_and_requests_it_without_mismatch() {
    let (mut t, trace) = linked_playhead_trace();
    trace.queue(MediaEvent::VideoReady(meta()));
    poll_without_line_autoscroll(&mut t);
    assert_eq!(t.frame(), RESTORED_FRAME);
    assert_eq!(t.zoom_tenths(), 500);
    assert_eq!(trace.requested().last(), Some(&RESTORED_FRAME));
}

#[test]
fn w23_linked_playhead_survives_stale_native_refinement_in_same_poll() {
    for include_exact_upgrade in [false, true] {
        let (mut t, trace) = linked_playhead_trace();
        trace.queue(MediaEvent::VideoReady(meta()));
        // Native PacketReady for the decoder's startup frame can already be queued,
        // before media_post_show has sent the authored frame to the provider.
        let packet = refinement(25, 900);
        let exact = refinement(30, 800);
        trace.queue(MediaEvent::VideoRefined {
            meta: packet.clone(),
            position: Some((0, 0)),
            verified: false,
        });
        if include_exact_upgrade {
            trace.queue(MediaEvent::VideoRefined {
                meta: exact.clone(),
                position: Some((0, 0)),
                verified: true,
            });
        }
        let expected = if include_exact_upgrade { exact } else { packet };

        // Both callbacks were queued before any restored seek could reach this provider.
        assert_eq!(trace.requested(), [] as [u32; 0]);
        t.app.media_pre_show(&ManualClock);
        assert!(t.app.shell.dialogs.open.is_none());
        assert_eq!(t.zoom_tenths(), 500);
        let pb = t.app.shell.playback.as_ref().expect("attached playback");
        assert_eq!(pb.frame_for_time_ms(60_000), expected.frame_count - 1);
        assert_eq!(pb.timecodes(), &expected.timecodes);
        assert_eq!(pb.keyframes(), expected.keyframes.as_slice());
        assert_eq!(
            pb.current_frame(),
            RESTORED_FRAME,
            "startup decoder position must not overwrite the restored project frame"
        );
        assert_eq!(
            pb.current_time_ms(),
            expected
                .timecodes
                .frame_to_time_ms(RESTORED_FRAME, keyframes::TimeType::Exact)
        );

        t.app.shell.video.auto_scroll_video = false;
        t.app.media_post_show(&t.ctx, &ManualClock);
        assert_eq!(trace.requested().last(), Some(&RESTORED_FRAME));
    }
}

#[test]
fn w23_linked_playhead_waits_for_presentation_and_then_accepts_fresh_refinement() {
    let (mut t, trace) = linked_playhead_trace();
    trace.queue(MediaEvent::VideoReady(meta()));
    poll_without_line_autoscroll(&mut t);
    assert_eq!(trace.requested().last(), Some(&RESTORED_FRAME));

    // Sending the seek does not mean the backend has presented it: a delayed packet
    // position must not roll it back in the next poll either.
    trace.queue(MediaEvent::VideoRefined {
        meta: refinement(25, 900),
        position: Some((0, 0)),
        verified: false,
    });
    poll_without_line_autoscroll(&mut t);
    assert_eq!(t.frame(), RESTORED_FRAME);
    assert_eq!(trace.requested().last(), Some(&RESTORED_FRAME));

    // After the provider confirms the requested image, normal mapping takes over.
    trace.present(RESTORED_FRAME);
    let pts = t
        .app
        .shell
        .playback
        .as_ref()
        .expect("playback")
        .current_time_ms();
    let exact = refinement(30, 800);
    let mapped = exact
        .timecodes
        .time_ms_to_frame(pts, keyframes::TimeType::Exact);
    assert_ne!(mapped, RESTORED_FRAME);
    trace.queue(MediaEvent::VideoRefined {
        meta: exact,
        position: Some((pts, mapped)),
        verified: true,
    });
    poll_without_line_autoscroll(&mut t);
    assert_eq!(t.frame(), mapped, "acknowledged restores must retire");
}

#[test]
fn w23_linked_playhead_later_user_seek_can_accept_its_fresh_provider_mapping() {
    let (mut t, trace) = linked_playhead_trace();
    trace.queue(MediaEvent::VideoReady(meta()));
    poll_without_line_autoscroll(&mut t);
    assert_eq!(t.frame(), RESTORED_FRAME);
    t.app
        .run_host_command("video/frame/next", &t.ctx, &ManualClock)
        .expect("explicit frame step");
    t.app.media_post_show(&t.ctx, &ManualClock);
    assert_eq!(t.frame(), RESTORED_FRAME + 1);
    assert_eq!(trace.requested().last(), Some(&(RESTORED_FRAME + 1)));

    let user_pts = t
        .app
        .shell
        .playback
        .as_ref()
        .expect("playback")
        .current_time_ms();
    let fresh = refinement(30, 900);
    let mapped = fresh
        .timecodes
        .time_ms_to_frame(user_pts, keyframes::TimeType::Exact);
    assert_ne!(mapped, RESTORED_FRAME);
    trace.queue(MediaEvent::VideoRefined {
        meta: fresh,
        position: Some((user_pts, mapped)),
        verified: true,
    });
    poll_without_line_autoscroll(&mut t);
    assert_eq!(t.frame(), mapped, "the valid new seek mapping must win");
    assert_eq!(
        t.app
            .shell
            .playback
            .as_ref()
            .expect("playback")
            .current_time_ms(),
        user_pts
    );
}

#[test]
fn w23_linked_playhead_new_source_does_not_take_old_startup_restore() {
    let (mut t, first) = linked_playhead_trace();
    first.queue(MediaEvent::VideoReady(meta()));
    t.app.media_pre_show(&ManualClock);
    assert_eq!(t.frame(), RESTORED_FRAME);
    let old_requests = first.requested();

    // Switch before the old source has acknowledged its project seek. Replacing
    // its video provider must also retire any startup-restore guard it owns.
    let replacement = t.dir.path().join("ep03.mkv");
    let second = open_traced_video(&mut t, &replacement);
    first.queue(MediaEvent::VideoRefined {
        meta: refinement(25, 900),
        position: Some((0, 0)),
        verified: false,
    });
    second.queue(MediaEvent::VideoReady(meta()));
    poll_without_line_autoscroll(&mut t);
    assert_eq!(t.app.video_path.as_deref(), Some(replacement.as_path()));
    assert_eq!(t.frame(), 0);
    assert_eq!(second.requested().last(), Some(&0));
    assert_eq!(
        first.requested(),
        old_requests,
        "retired provider must not receive seeks"
    );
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
fn h11_new_script_drops_the_previous_documents_pending_video_view() {
    let mut t = setup(settings::LinkedFilesMode::Never);
    let sub = write_linked_sub(t.dir.path(), "old.ass", None, 1709, 0);
    t.app.open_file(&sub).expect("open sub");
    assert_eq!(t.app.transport.pending_project_video_zoom, Some(0.5));
    let initial_zoom = t.app.shell.video.zoom_mode;
    t.app.execute_command("subtitle/new").expect("new script");
    t.open_and_attach_apply("ep01.mkv");
    assert_eq!(t.zoom_tenths(), 1000);
    assert_eq!(t.app.shell.video.zoom_mode, initial_zoom);
    assert_eq!(t.frame(), 0);
}

#[test]
fn h11_replacing_main_not_second_clears_the_old_linked_prompt_and_view() {
    let mut t = setup(settings::LinkedFilesMode::Ask);
    let sub = write_linked_sub(t.dir.path(), "old.ass", Some("ep02.mkv"), 7, 0);
    t.app.open_file(&sub).expect("open sub");
    let recovered = t.dir.path().join("recovered.ass");
    t.app
        .recover_from_path_bytes(&recovered, HEADER.as_bytes(), true);
    assert!(t.app.pending_remembered_video.is_some());
    assert_eq!(t.app.transport.pending_project_video_pos, Some(7));
    t.app.force_close_second_subtitle();
    t.app
        .recover_from_path_bytes(&recovered, HEADER.as_bytes(), false);
    assert!(t.app.pending_remembered_video.is_none());
    assert!(t.app.transport.pending_project_video_target.is_none());
    t.open_and_attach("ep02.mkv");
    assert_eq!(t.zoom_tenths(), 1000);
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
// H-11 round trip: the save writes the video link together with the view.
// ---------------------------------------------------------------------------------------------

impl Setup {
    /// Seeks the open video to `frame` and fixes the zoom at 50 %.
    fn set_view(&mut self, frame: u32) {
        self.app
            .shell
            .playback
            .as_mut()
            .expect("playback")
            .seek_frame(frame);
        self.app.shell.video.zoom_mode = ui_video::ZoomMode::Fixed;
        self.app.shell.video.zoom_tenths = 500;
    }
}

fn read(p: &Path) -> String {
    std::fs::read_to_string(p)
        .expect("read")
        .replace("\r\n", "\n")
}

#[test]
fn h11_new_script_save_as_reopen_restores_the_view_on_its_video() {
    let mut t = setup(settings::LinkedFilesMode::Ask);
    t.open_and_attach("ep01.mkv");
    t.set_view(9);
    let dest = t.dir.path().join("typed.ass");
    t.app.save_as(&dest).expect("save");
    assert!(
        read(&dest).contains("Video File: ep01.mkv"),
        "{}",
        read(&dest)
    );
    let mut again = setup_in(
        tempfile::tempdir_in(t.dir.path()).expect("sub"),
        settings::LinkedFilesMode::Ask,
    );
    again.app.open_file(&dest).expect("reopen");
    let vid = again.app.pending_remembered_video.take().expect("prompt");
    assert_eq!(vid, t.dir.path().join("ep01.mkv"));
    again.app.open_video(&vid, &again.ctx).expect("open");
    again.app.apply_meta(&meta(), None, false);
    assert_eq!(again.frame(), 9);
    assert_eq!(again.zoom_tenths(), 500);
}

#[test]
fn h11_save_as_new_name_and_sibling_folder_keep_a_resolving_link() {
    let mut t = setup(settings::LinkedFilesMode::Always);
    t.open_and_attach("ep01.mkv");
    t.set_view(4);
    let first = t.dir.path().join("a.ass");
    t.app.save_as(&first).expect("save a");
    t.app.current_path = Some(first.clone());
    std::fs::create_dir(t.dir.path().join("sibling")).expect("mkdir");
    let moved = t.dir.path().join("sibling").join("b.ass");
    t.app.save_as(&moved).expect("save b");
    assert!(
        read(&moved).contains("Video File: ../ep01.mkv"),
        "{}",
        read(&moved)
    );
    // Reopen from the sibling folder with a fresh app (no remembered video).
    let mut fresh = setup_in(
        tempfile::tempdir().expect("tempdir"),
        settings::LinkedFilesMode::Always,
    );
    fresh.app.open_file(&moved).expect("reopen");
    assert_eq!(
        fresh
            .app
            .video_path
            .as_deref()
            .map(|p| p.file_name().map(std::ffi::OsStr::to_owned)),
        Some(Some("ep01.mkv".into()))
    );
    fresh.app.apply_meta(&meta(), None, false);
    assert_eq!(fresh.frame(), 4);
}

#[test]
fn h11_stale_link_is_replaced_together_with_the_position() {
    let mut t = setup(settings::LinkedFilesMode::Never);
    let sub = write_linked_sub(t.dir.path(), "x.ass", Some("ep02.mkv"), 3, 0);
    t.app.open_file(&sub).expect("open");
    t.open_and_attach("ep01.mkv");
    t.set_view(9);
    t.app.save_as(&sub).expect("save");
    let text = read(&sub);
    assert!(text.contains("Video File: ep01.mkv"), "{text}");
    assert!(!text.contains("ep02.mkv"), "{text}");
    assert!(text.contains("Video Position: 9"), "{text}");
}

#[test]
fn h11_save_without_video_keeps_link_position_and_zoom() {
    let mut t = setup(settings::LinkedFilesMode::Never);
    let sub = write_linked_sub(t.dir.path(), "x.ass", Some("ep02.mkv"), 3, 0);
    t.app.open_file(&sub).expect("open");
    let dest = t.dir.path().join("y.ass");
    t.app.save_as(&dest).expect("save");
    let text = read(&dest);
    assert!(text.contains("Video File: ep02.mkv"), "{text}");
    assert!(text.contains("Video Position: 3"), "{text}");
    assert!(text.contains("Video Zoom Percent: 0.5"), "{text}");
}

#[test]
fn h11_save_is_byte_stable_and_never_writes_a_temporary_or_marker_path() {
    let mut t = setup(settings::LinkedFilesMode::Never);
    t.open_and_attach("ep01.mkv");
    t.set_view(5);
    let dest = t.dir.path().join("s.ass");
    t.app.save_as(&dest).expect("save 1");
    let one = std::fs::read(&dest).expect("read");
    t.app.save_as(&dest).expect("save 2");
    assert_eq!(one, std::fs::read(&dest).expect("read"));
    assert!(!t.app.shell.doc.is_dirty());
    // Dummy / non-absolute video paths are never written as a link.
    let mut d = setup(settings::LinkedFilesMode::Never);
    d.open_and_attach("ep01.mkv");
    d.app.video_path = Some(PathBuf::from("?dummy:24:100:640:360"));
    let out = d.dir.path().join("d.ass");
    d.app.save_as(&out).expect("save dummy");
    assert!(!read(&out).contains("Video File"), "{}", read(&out));
}

#[test]
fn h11_other_drive_video_is_stored_absolute_and_resolves_back() {
    let mut t = setup(settings::LinkedFilesMode::Never);
    t.open_and_attach("ep01.mkv");
    let other = PathBuf::from(r"Z:\invented\ep01.mkv");
    t.app.video_path = Some(other.clone());
    let dest = t.dir.path().join("o.ass");
    t.app.save_as(&dest).expect("save");
    let links = project::read_project_links(&ass_core::parse_ass(&read(&dest)).value);
    let stored = links.video_file.expect("link");
    let dir = t.dir.path().to_string_lossy().into_owned();
    assert_eq!(
        PathBuf::from(project::resolve_project_path(&dir, &stored)),
        other
    );
}

#[test]
fn h11_file_without_declared_video_keeps_view_for_the_first_video_only() {
    // No video open: the first attached video gets the view.
    let mut t = setup(settings::LinkedFilesMode::Never);
    let sub = write_linked_sub(t.dir.path(), "old.ass", None, 6, 0);
    t.app.open_file(&sub).expect("open");
    t.open_and_attach_apply("ep01.mkv");
    assert_eq!(t.frame(), 6);
    // A video already open: not applied to it.
    let mut t = setup(settings::LinkedFilesMode::Never);
    t.open_and_attach("ep01.mkv");
    let sub = write_linked_sub(t.dir.path(), "old.ass", None, 6, 0);
    t.app.open_file(&sub).expect("open");
    assert_eq!(t.frame(), 0);
}

#[test]
fn h11_missing_declared_video_only_matches_the_same_file_name() {
    let mut t = setup(settings::LinkedFilesMode::Never);
    let sub = write_linked_sub(t.dir.path(), "m.ass", Some("gone.mkv"), 6, 0);
    t.app.open_file(&sub).expect("open");
    t.open_and_attach_apply("ep01.mkv");
    assert_eq!(
        t.frame(),
        0,
        "another video must not take a missing video's view"
    );
    let mut t = setup(settings::LinkedFilesMode::Never);
    std::fs::create_dir(t.dir.path().join("moved")).expect("mkdir");
    std::fs::write(t.dir.path().join("moved").join("gone.mkv"), b"x").expect("write");
    let sub = write_linked_sub(t.dir.path(), "m.ass", Some("gone.mkv"), 6, 0);
    t.app.open_file(&sub).expect("open");
    t.open_and_attach_apply("moved/gone.mkv");
    assert_eq!(
        t.frame(),
        6,
        "the same file name in another folder is the same video"
    );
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
fn w19_snapshot_pushes_pending_second_edit_before_end_of_frame_sync() {
    let (mut app, pushed, _dir) = second_sub_app();
    let ctx = egui::Context::default();
    app.sync_script_outputs(&ctx, &ManualClock);
    let before = pushed.lock().expect("lock").len();
    app.second_sub
        .as_mut()
        .expect("second")
        .doc
        .amend_text(0, "typing", "fresh snapshot text")
        .expect("edit");
    // No decoder: only observe the pushes made before the capture fallback.
    assert!(crate::tools_host::capture_video_frame_rgba(&mut app, true).is_err());
    assert_eq!(pushed.lock().expect("lock").len(), before);
    assert!(crate::tools_host::capture_video_frame_rgba(&mut app, false).is_err());
    assert!(last_push(&pushed).contains("fresh snapshot text"));
    app.sync_script_outputs(&ctx, &ManualClock);
    assert_eq!(pushed.lock().expect("lock").len(), before + 1);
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

#[test]
fn newer_ass_overrides_win_before_initial_and_refined_video_metadata() {
    let mut t = setup(settings::LinkedFilesMode::Always);
    let root = t.dir.path();
    for (name, delta, frame) in [("a", 40, 1), ("b", 50, 2)] {
        let sub = write_linked_sub(root, &format!("{name}.ass"), Some("ep01.mkv"), 0, 0);
        let script = std::fs::read_to_string(&sub).unwrap();
        std::fs::write(
            &sub,
            format!("{script}Timecodes File: {name}.tc\nKeyframes File: {name}.kf\n"),
        )
        .unwrap();
        std::fs::write(
            root.join(format!("{name}.tc")),
            format!(
                "# timestamp format v2\n0\n{delta}\n{}\n{}\n",
                delta * 2,
                delta * 3
            ),
        )
        .unwrap();
        std::fs::write(
            root.join(format!("{name}.kf")),
            format!("# keyframe format v1\nfps 25\n0\n{frame}\n"),
        )
        .unwrap();
        t.app.open_file(&sub).unwrap();
    }
    for refined in [false, true] {
        t.app.apply_meta(&meta(), None, refined);
        assert_eq!(t.app.shell.loaded_keyframes, [0, 2]);
        assert_eq!(
            t.app
                .active_video_timecodes()
                .frame_to_time_ms(2, TimeType::Exact),
            100
        );
        assert_eq!(t.app.shell.audio_markers.keyframes_ms, [0, 75]);
    }
}
