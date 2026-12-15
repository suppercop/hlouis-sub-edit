//! Saved ASS video association must not change just because another project's video stayed open.
#![forbid(unsafe_code)]

use std::cell::RefCell;
use std::fs;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use app_core::EditorApp;
use app_core::media::{
    AudioProvider, DummyVideoProvider, MediaEvent, MediaFactory, VideoMeta, VideoProvider,
};
use ass_core::{ScriptFile, parse_ass};
use egui_kittest::{Harness, kittest::Queryable as _};
use playback::Clock;
use settings::LinkedFilesMode;

/// Simulates the native backend's `VideoReady` event after a path is accepted.
struct ReadyVideo {
    dummy: DummyVideoProvider,
    announce_ready: bool,
}

impl VideoProvider for ReadyVideo {
    fn width(&self) -> u32 {
        self.dummy.width()
    }
    fn height(&self) -> u32 {
        self.dummy.height()
    }
    fn frame_count(&self) -> u32 {
        self.dummy.frame_count()
    }
    fn timecodes(&self) -> &keyframes::Timecodes {
        self.dummy.timecodes()
    }
    fn keyframes(&self) -> &[u32] {
        self.dummy.keyframes()
    }
    fn frame_rgba(&self, frame: u32) -> Option<&[u8]> {
        self.dummy.frame_rgba(frame)
    }
    fn poll(&mut self, out: &mut Vec<MediaEvent>) {
        if std::mem::take(&mut self.announce_ready) {
            out.push(MediaEvent::VideoReady(VideoMeta {
                width: self.width(),
                height: self.height(),
                frame_count: self.frame_count(),
                timecodes: self.timecodes().clone(),
                keyframes: self.keyframes().to_vec(),
                sar: (1, 1),
            }));
        }
    }
}

struct VideoFactory;
impl MediaFactory for VideoFactory {
    fn open_video(
        &mut self,
        path: &Path,
        _ctx: &egui::Context,
        _ass: String,
    ) -> Result<Box<dyn VideoProvider>, String> {
        if !path.is_file() {
            return Err("missing test video".to_owned());
        }
        Ok(Box::new(ReadyVideo {
            dummy: DummyVideoProvider::new(320, 180, 24_000, 240),
            announce_ready: true,
        }))
    }

    fn open_audio(
        &mut self,
        _path: &Path,
        _ctx: &egui::Context,
    ) -> Result<Box<dyn AudioProvider>, String> {
        Err("audio not used by this fixture".to_owned())
    }
}

struct ClockZero;
impl Clock for ClockZero {
    fn now_ns(&self) -> u64 {
        0
    }
}

struct Fixture {
    app: Rc<RefCell<EditorApp>>,
    ass: PathBuf,
    authored: PathBuf,
    previous: PathBuf,
    replacement: PathBuf,
    dest: PathBuf,
    source: String,
}

impl Fixture {
    fn new(root: &Path, linked: bool) -> Self {
        let a = root.join("A");
        let out = root.join("B").join("nested");
        fs::create_dir_all(a.join("links")).unwrap();
        fs::create_dir_all(&out).unwrap();
        let authored = a.join("links/authored.mkv");
        let previous = root.join("previous.mkv");
        let replacement = root.join("replacement.mkv");
        for p in [&authored, &previous, &replacement] {
            fs::write(p, b"synthetic fixture for the dummy provider").unwrap();
        }
        let ass = a.join("original.ass");
        let link = if linked {
            "Video File: links/authored.mkv\nVideo Position: 17\nVideo Zoom Percent: 0.75\n"
        } else {
            ""
        };
        let source = format!(
            "[Script Info]\nScriptType: v4.00+\nPlayResX: 320\nPlayResY: 180\n\n\
             [Aegisub Project Garbage]\n{link}Unrecognized Project Field: keep me\n\n\
             [Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n\
             Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,Original"
        );
        fs::write(&ass, &source).unwrap();
        let mut app = EditorApp::new_without_demo_media(ScriptFile::new_default());
        app.autosave_cfg = autosave::AutosaveConfig::from_base_dir(root);
        app.shell.settings.general.autoload_linked_files = LinkedFilesMode::Ask;
        app.shell.settings.general.save_ui_state_in_script = true;
        app.shell.settings.video.check_script_res = 0;
        app.shell.settings.video.auto_open_audio = false;
        app.shell.settings.video.scene_detection = false;
        app.shell.settings.autosave.backup_enabled = false;
        app.shell.headless_no_rfd = true;
        app.factory = Some(Box::new(VideoFactory));
        app.open_video(&previous, &egui::Context::default())
            .unwrap();
        app.media_pre_show(&ClockZero);
        assert!(app.shell.playback.is_some(), "video provider is live");
        app.open_file(&ass).unwrap();
        assert_eq!(app.video_path.as_ref(), Some(&previous));
        Self {
            app: Rc::new(RefCell::new(app)),
            ass,
            authored,
            previous,
            replacement,
            dest: out.join("saved.ass"),
            source,
        }
    }

    fn choose(&self, label: &str) {
        let app = Rc::clone(&self.app);
        let mut harness = Harness::builder()
            .with_size(egui::vec2(1280.0, 800.0))
            .with_accessibility_check(false)
            .build_ui(move |ui| app.borrow_mut().show(ui, &ClockZero));
        harness.run();
        assert!(
            harness
                .query_all_by_label_contains("Open linked files?")
                .next()
                .is_some()
        );
        harness.get_by_label(label).click();
        harness.run();
        self.app.borrow_mut().media_pre_show(&ClockZero);
        assert!(
            harness
                .query_all_by_label_contains("Open linked files?")
                .next()
                .is_none()
        );
    }

    fn assert_source_untouched(&self) {
        assert_eq!(fs::read_to_string(&self.ass).unwrap(), self.source);
    }
}

fn saved_at(path: &Path) -> project::ProjectLinks {
    let sap = parse_ass(&fs::read_to_string(path).unwrap()).value;
    assert_eq!(
        sap.aegisub_garbage()
            .and_then(|s| s.get("Unrecognized Project Field")),
        Some("keep me"),
    );
    project::read_project_links(&sap)
}

fn assert_saved_video(path: &Path, expected: &Path) -> project::ProjectLinks {
    let links = saved_at(path);
    let link = links.video_file.as_deref().expect("saved path");
    let base = path.parent().unwrap().to_str().unwrap();
    assert_eq!(
        fs::canonicalize(project::resolve_project_path(base, link)).unwrap(),
        fs::canonicalize(expected).unwrap(),
        "video from {}",
        path.display(),
    );
    links
}

#[test]
fn w23_decline_keeps_authored_video_link_and_view_on_save_as_save_and_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let f = Fixture::new(dir.path(), true);
    f.choose("No");
    {
        let mut app = f.app.borrow_mut();
        assert_eq!(app.video_path.as_ref(), Some(&f.previous));
        app.shell.video.zoom_mode = ui_video::ZoomMode::Fixed;
        app.shell.video.zoom_tenths = 2300;
        app.save_as(&f.dest).unwrap();
        let links = assert_saved_video(&f.dest, &f.authored);
        assert_eq!(links.video_position, Some(17));
        assert_eq!(links.video_zoom_percent, Some(0.75));

        app.shell.doc.amend_text(0, "test edit", "Edited").unwrap();
        assert_eq!(app.save().unwrap(), f.dest);
        let saved = assert_saved_video(&f.dest, &f.authored);
        assert_eq!(saved.video_position, Some(17));
        assert_eq!(saved.video_zoom_percent, Some(0.75));

        app.open_file(&f.dest).unwrap();
        assert_eq!(app.video_path.as_ref(), Some(&f.previous));
        assert_eq!(
            app.shell.doc.script().events().next().unwrap().text(),
            "Edited"
        );
    }
    f.choose("No");
    f.app.borrow_mut().save().unwrap();
    assert_saved_video(&f.dest, &f.authored);
    f.assert_source_untouched();
}

#[test]
fn w23_deliberately_opened_video_replaces_link_even_if_it_was_already_inherited() {
    for reopen_same in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let f = Fixture::new(dir.path(), true);
        f.choose("No");
        let mut app = f.app.borrow_mut();
        let chosen = if reopen_same {
            &f.previous
        } else {
            &f.replacement
        };
        app.open_video(chosen, &egui::Context::default()).unwrap();
        app.media_pre_show(&ClockZero);
        assert!(app.shell.playback.is_some());
        app.shell.video.zoom_mode = ui_video::ZoomMode::Fixed;
        app.shell.video.zoom_tenths = 1500;
        app.save_as(&f.dest).unwrap();
        assert_eq!(
            assert_saved_video(&f.dest, chosen).video_zoom_percent,
            Some(1.5)
        );
        assert_eq!(app.save().unwrap(), f.dest);
        assert_saved_video(&f.dest, chosen);
        f.assert_source_untouched();
    }
}

#[test]
fn w23_accept_link_opens_authored_video_and_keeps_it_with_updated_view() {
    let dir = tempfile::tempdir().unwrap();
    let f = Fixture::new(dir.path(), true);
    f.choose("Yes");
    let mut app = f.app.borrow_mut();
    assert_eq!(app.video_path.as_ref(), Some(&f.authored));
    assert!(app.shell.playback.is_some());
    app.shell.video.zoom_mode = ui_video::ZoomMode::Fixed;
    app.shell.video.zoom_tenths = 1750;
    app.save_as(&f.dest).unwrap();
    assert_eq!(
        assert_saved_video(&f.dest, &f.authored).video_zoom_percent,
        Some(1.75)
    );
    f.assert_source_untouched();
}

#[test]
fn w23_unlinked_ass_can_still_remember_the_open_video() {
    let dir = tempfile::tempdir().unwrap();
    let f = Fixture::new(dir.path(), false);
    f.app.borrow_mut().save_as(&f.dest).unwrap();
    assert_saved_video(&f.dest, &f.previous);
    f.assert_source_untouched();
}
