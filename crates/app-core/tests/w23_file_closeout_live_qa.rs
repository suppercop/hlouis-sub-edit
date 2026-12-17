#![forbid(unsafe_code)]

use app_core::EditorApp;
use app_core::dialogs_extra_bridge::open_subtitle_with_charset_check;
use app_core::file_menu::{open_subtitle_any_format, save_subtitle_any_format_for};
use app_core::media::{FileDialogs, PickKind};
use ass_core::{AssEvent, AssTime, ScriptFile};
use egui::{Pos2, RawInput, Rect, Shape, Vec2};
use i18n_catalog::Locale;
use playback::Clock;
use std::collections::VecDeque;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use subtitle_formats::{encode_text_strict, is_invalid_binary_subtitle};
use tempfile::tempdir;
use ui_dialogs_extra::FontsCollectorMode;
use ui_shell::file_menu_state::NonAssSaveRequest;

struct ZeroClock;
impl Clock for ZeroClock {
    fn now_ns(&self) -> u64 {
        0
    }
}

struct MockDialogs {
    open_paths: VecDeque<PathBuf>,
    save_paths: VecDeque<PathBuf>,
}

impl MockDialogs {
    fn with_open(paths: impl IntoIterator<Item = PathBuf>) -> Self {
        Self {
            open_paths: paths.into_iter().collect(),
            save_paths: VecDeque::new(),
        }
    }
}

impl FileDialogs for MockDialogs {
    fn pick_file(&mut self, _kind: PickKind) -> Option<PathBuf> {
        self.open_paths.pop_front()
    }

    fn pick_save(&mut self, _default_name: &str) -> Option<PathBuf> {
        self.save_paths.pop_front()
    }
}

fn new_app_in(dir: &Path) -> EditorApp {
    let mut app = EditorApp::new_without_demo_media(ScriptFile::new_default());
    app.shell.headless_no_rfd = true;
    app.autosave_cfg = autosave::AutosaveConfig::from_base_dir(&dir.join("autosave"));
    app.shell.settings.general.autoload_linked_files = settings::LinkedFilesMode::Ask;
    app
}

fn collect_all_texts(clipped: &[egui::epaint::ClippedShape]) -> Vec<String> {
    fn visit(shape: &Shape, out: &mut Vec<String>) {
        match shape {
            Shape::Text(ts) => out.push(ts.galley.text().to_owned()),
            Shape::Vec(items) => {
                for s in items {
                    visit(s, out);
                }
            }
            _ => {}
        }
    }
    let mut out = Vec::new();
    for cs in clipped {
        visit(&cs.shape, &mut out);
    }
    out
}

fn pump_frame_texts(app: &mut EditorApp, ctx: &egui::Context) -> Vec<String> {
    let raw = RawInput {
        screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 800.0))),
        ..Default::default()
    };
    let mut out = ctx.run_ui(raw, |ui| {
        egui::CentralPanel::default().show(ui, |ui| {
            app.show(ui, &ZeroClock);
        });
    });
    let texts = collect_all_texts(&out.shapes);
    out.textures_delta.clear();
    app.media_post_show(ctx, &ZeroClock);
    texts
}

fn run_command_via_shell(app: &mut EditorApp, cmd: &str) {
    let ctx = egui::Context::default();
    app.shell.pending_commands.push(cmd.to_owned());
    app.media_post_show(&ctx, &ZeroClock);
}

#[test]
fn d30_bomless_utf16_le_and_be_with_cjk_emoji_vi_open_cleanly_and_reject_mixed_binary() {
    let dir = tempdir().expect("tempdir");
    let content = concat!(
        "[Script Info]\r\n",
        "ScriptType: v4.00+\r\n\r\n",
        "[V4+ Styles]\r\n",
        "Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, ",
        "BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, ",
        "BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\r\n",
        "Style: Default,Arial,48,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,",
        "0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1\r\n\r\n",
        "[Events]\r\n",
        "Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\r\n",
        "Dialogue: 0,0:00:01.00,0:00:03.00,Default,,0,0,0,,\u{3000}\u{4E00}日本語 🙂 Tiếng Việt\r\n",
    );

    for (fname, enc_label, expected_enc) in [
        ("bomless_cjk_le.ass", "UTF-16LE", "UTF-16LE"),
        ("bomless_cjk_be.ass", "UTF-16BE", "UTF-16BE"),
    ] {
        let raw_bytes =
            encode_text_strict(content, enc_label, false).expect("encode bomless utf16");
        assert!(!raw_bytes.starts_with(&[0xFF, 0xFE]) && !raw_bytes.starts_with(&[0xFE, 0xFF]));
        assert!(
            !is_invalid_binary_subtitle(&raw_bytes),
            "{fname} must not be classified as binary"
        );
        let path = dir.path().join(fname);
        fs::write(&path, &raw_bytes).expect("write bomless utf16");

        let mut app_a = new_app_in(dir.path());
        assert!(
            open_subtitle_with_charset_check(&mut app_a, &path).expect("charset open"),
            "{fname} should open directly without charset prompt"
        );
        let line_a = app_a
            .shell
            .doc
            .script()
            .events()
            .next()
            .expect("line_a")
            .text();
        assert_eq!(line_a, "\u{3000}\u{4E00}日本語 🙂 Tiếng Việt");
        assert!(
            app_a
                .shell
                .doc
                .encoding()
                .eq_ignore_ascii_case(expected_enc)
        );
        assert!(!app_a.shell.doc.has_bom());

        let mut app_b = new_app_in(dir.path());
        app_b.open_file(&path).expect("open_file bomless utf16");
        let line_b = app_b
            .shell
            .doc
            .script()
            .events()
            .next()
            .expect("line_b")
            .text();
        assert_eq!(line_b, "\u{3000}\u{4E00}日本語 🙂 Tiếng Việt");
    }

    let sparse_ass = b"[Script Info]\nScriptType: v4.00+\n[Events]\nDialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,bad\x00binary\n";
    let sparse_srt = b"1\n00:00:01,000 --> 00:00:02,000\nbad\x00srt\n";
    let sparse_vtt = b"WEBVTT\n\n00:00:01.000 --> 00:00:02.000\nbad\x00vtt\n";
    for (fname, data) in [
        ("mixed.ass", sparse_ass.as_slice()),
        ("mixed.srt", sparse_srt.as_slice()),
        ("mixed.vtt", sparse_vtt.as_slice()),
    ] {
        let p = dir.path().join(fname);
        fs::write(&p, data).expect("write mixed");
        let mut app = new_app_in(dir.path());
        app.shell.set_locale(Locale::Vi);
        let err = app
            .open_file(&p)
            .expect_err("mixed binary must be rejected");
        assert!(
            !err.to_string().trim().is_empty(),
            "rejected {fname} error must be non-empty"
        );
    }
}

#[test]
fn d02_fonts_collector_missing_dest_never_leaks_document_error_prefix() {
    let dir = tempdir().expect("tempdir");
    let mut app_fonts = new_app_in(dir.path());
    app_fonts.shell.set_locale(Locale::Vi);
    let ass_p = dir.path().join("fonts_src.ass");
    fs::write(
        &ass_p,
        "[Script Info]\nScriptType: v4.00+\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,Hi\n",
    )
    .expect("write fonts ass");
    app_fonts.open_file(&ass_p).expect("open ass");
    app_fonts.shell.fonts_check.mode = FontsCollectorMode::CopyToFolder;
    app_fonts.shell.fonts_check.destination.clear();
    run_command_via_shell(&mut app_fonts, "file/fonts_collector/start");

    let notice = app_fonts.notice.as_deref().expect("fonts error notice");
    assert!(
        !notice.contains("document error:"),
        "fonts collector notice leaked internal prefix: {notice}"
    );
    let log_err = app_fonts
        .shell
        .fonts_check
        .log_lines
        .last()
        .map_or("", |l| l.text.as_str());
    assert!(
        !log_err.contains("document error:"),
        "fonts collector log leaked internal prefix: {log_err}"
    );
}

#[test]
fn d03_non_ass_save_stl_limit_exceeded_localizes_in_vi_without_command_prefix() {
    let dir = tempdir().expect("tempdir");
    let mut huge_script = ScriptFile::new_default();
    {
        let events = huge_script.ensure_events_section_mut();
        for i in 0..65_536_u32 {
            let start = AssTime::from_cs(i * 10);
            let end = AssTime::from_cs(i * 10 + 5);
            events.push_event(AssEvent::dialogue(start, end, "Cue"));
        }
    }
    let mut app_stl = EditorApp::new_without_demo_media(huge_script);
    app_stl.shell.headless_no_rfd = true;
    app_stl.autosave_cfg =
        autosave::AutosaveConfig::from_base_dir(&dir.path().join("autosave_stl"));
    app_stl.shell.set_locale(Locale::Vi);
    let stl_dest = dir.path().join("overflow.stl");
    app_stl.shell.file_menu.confirmed_non_ass_save = Some(NonAssSaveRequest::new(
        stl_dest,
        "UTF-8".to_owned(),
        false,
        None,
    ));
    run_command_via_shell(&mut app_stl, "file/non_ass_save_confirmed");
    let stl_notice = app_stl.notice.as_deref().expect("stl limit error notice");
    for forbidden in [
        "file/non_ass_save_confirmed:",
        "document error:",
        "subtitle format limit exceeded:",
        "supports at most",
    ] {
        assert!(
            !stl_notice.contains(forbidden),
            "STL limit notice leaked `{forbidden}`: {stl_notice}"
        );
    }
    assert!(
        stl_notice.contains("65535") || stl_notice.contains("65.535"),
        "STL limit notice must cite limit: {stl_notice}"
    );
}

#[test]
fn d29_second_sub_open_command_never_leaks_internal_prefixes() {
    let dir = tempdir().expect("tempdir");
    let bad_vtt = dir.path().join("bad_second.vtt");
    fs::write(
        &bad_vtt,
        b"WEBVTT\n\n00:00:01.000 --> 00:00:02.000\n\x00\x01\x02bad\n",
    )
    .expect("write bad vtt");
    let mut app_sec = new_app_in(dir.path());
    app_sec.shell.set_locale(Locale::Vi);
    app_sec.file_dialogs = Some(Box::new(MockDialogs::with_open([bad_vtt])));
    run_command_via_shell(&mut app_sec, "subtitle/second/open");
    let sec_notice = app_sec.notice.as_deref().expect("second sub error notice");
    for forbidden in [
        "subtitle/second/open:",
        "document error:",
        "second-subtitle error:",
        "subtitle parse error:",
    ] {
        assert!(
            !sec_notice.contains(forbidden),
            "second sub open notice leaked `{forbidden}`: {sec_notice}"
        );
    }
}

#[cfg(windows)]
#[test]
fn d05_ctrl_s_existing_locked_file_uses_localized_in_use_without_prefixes() {
    use std::os::windows::fs::OpenOptionsExt as _;

    let dir = tempdir().expect("tempdir");
    let locked_ass = dir.path().join("ctrl_s_locked.ass");
    fs::write(
        &locked_ass,
        "[Script Info]\nScriptType: v4.00+\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,Initial\n",
    )
    .expect("write locked ass");

    let mut app_lock = new_app_in(dir.path());
    app_lock.shell.set_locale(Locale::Vi);
    app_lock.open_file(&locked_ass).expect("open existing ass");
    app_lock
        .shell
        .doc
        .amend_text(0, "edit", "DirtyWhileOpen")
        .expect("amend");
    app_lock.shell.doc.flush_amend().expect("flush");

    let _holder = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .share_mode(0)
        .open(&locked_ass)
        .expect("acquire exclusive share_mode(0)");

    run_command_via_shell(&mut app_lock, "subtitle/save");
    let lock_notice = app_lock
        .notice
        .as_deref()
        .expect("sharing violation notice");
    for forbidden in ["subtitle/save:", "document error:", "I/O error:"] {
        assert!(
            !lock_notice.contains(forbidden),
            "Ctrl+S sharing violation notice leaked `{forbidden}`: {lock_notice}"
        );
    }
    let in_use_vi = app_lock
        .shell
        .catalog
        .get("err-save-file-in-use")
        .expect("err-save-file-in-use");
    let prefix = in_use_vi.split('{').next().unwrap_or(in_use_vi).trim();
    assert!(
        lock_notice.contains(prefix),
        "Ctrl+S os error 32 must surface localized `err-save-file-in-use` (`{prefix}`), got `{lock_notice}`"
    );
}

#[test]
fn d05_startup_sentinel_blocked_dir_uses_clean_localized_vi_notice() {
    let dir = tempdir().expect("tempdir");
    let blocked_dir = dir.path().join("blocked_as_file");
    fs::write(&blocked_dir, b"not-a-directory").expect("write blocker file");

    let mut app_sentinel = new_app_in(dir.path());
    app_sentinel.autosave_cfg.autosave_dir = blocked_dir;
    app_sentinel.shell.set_locale(Locale::Vi);
    let _ = app_sentinel.begin_session_sentinel();
    let sentinel_notice = app_sentinel
        .notice
        .as_deref()
        .expect("sentinel error notice");
    assert!(
        !sentinel_notice.contains("I/O error:"),
        "sentinel notice leaked raw I/O error prefix: {sentinel_notice}"
    );
    assert!(
        !sentinel_notice.contains("Session sentinel startup failed:"),
        "sentinel notice fell back to English: {sentinel_notice}"
    );
}

#[test]
fn d05_blocked_autosave_error_uses_clean_localized_vi_without_double_wrap() {
    let dir = tempdir().expect("tempdir");
    let blocked_dir = dir.path().join("blocked_as_file");
    fs::write(&blocked_dir, b"not-a-directory").expect("write blocker file");

    let mut blocked_script = ScriptFile::new_default();
    blocked_script
        .ensure_events_section_mut()
        .push_event(AssEvent::dialogue(
            AssTime::ZERO,
            AssTime::from_cs(100),
            "Dirty",
        ));
    let mut app_auto = EditorApp::new_without_demo_media(blocked_script);
    app_auto.shell.headless_no_rfd = true;
    app_auto.autosave_cfg = autosave::AutosaveConfig::from_base_dir(&blocked_dir);
    app_auto.shell.settings.autosave.enabled = true;
    app_auto.shell.settings.autosave.on_every_change = false;
    app_auto.shell.settings.autosave.interval_seconds = 5;
    app_auto.shell.sync_autosave_interval_from_settings();
    app_auto.shell.set_locale(Locale::Vi);
    app_auto
        .shell
        .doc
        .amend_text(0, "edit", "DirtyEdit")
        .expect("amend");
    app_auto.shell.doc.flush_amend().expect("flush");

    let deadline = Instant::now() + Duration::from_secs(3);
    let mut got_err = None;
    while Instant::now() < deadline {
        match app_auto.poll_autosave(5_000_000_000) {
            Ok(_) => {
                if let Err(e) = app_auto.flush_autosave() {
                    got_err = Some(e);
                    break;
                }
            }
            Err(e) => {
                got_err = Some(e);
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    let err = got_err.expect("blocked autosave must return error");
    let err_s = err.to_string();
    for forbidden in [
        "autosave error:",
        "target path is read-only or permission denied:",
        "I/O error on ",
    ] {
        assert!(
            !err_s.contains(forbidden),
            "autosave error leaked raw English/prefix `{forbidden}`: {err_s}"
        );
    }
    assert!(
        err_s.matches("Tự động lưu thất bại").count() <= 1,
        "autosave error must not repeat wrapper: {err_s}"
    );
}

#[test]
fn d06_ctrl_s_success_updates_status_message_and_clears_stale_save_error() {
    let dir = tempdir().expect("tempdir");
    let ass_path = dir.path().join("f2_locked.ass");
    fs::write(
        &ass_path,
        "[Script Info]\nScriptType: v4.00+\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,Line\n",
    )
    .expect("write ass");

    let mut app = new_app_in(dir.path());
    app.shell.set_locale(Locale::Vi);
    app.open_file(&ass_path).expect("open ass");
    app.shell
        .doc
        .amend_text(0, "edit", "Updated")
        .expect("amend");
    app.shell.doc.flush_amend().expect("flush");
    app.notify_error("Không thể lưu f2_locked.ass: tệp đang bị khóa");
    assert!(app.shell.pending_error.is_some());

    app.save().expect("save succeeds after unlock");
    assert!(
        app.shell.status_message.contains("Đã lưu")
            && app.shell.status_message.contains("f2_locked.ass"),
        "VI Ctrl+S success must update status bar to clear stale error, got {:?}",
        app.shell.status_message
    );
    assert!(
        app.shell.pending_error.is_none(),
        "successful Ctrl+S must clear pending_error"
    );

    let srt_path = dir.path().join("saved_ok.srt");
    app.shell.set_locale(Locale::En);
    app.notify_error("Previous save failure");
    save_subtitle_any_format_for(&mut app, &srt_path, "UTF-8", false, None)
        .expect("save srt succeeds");
    assert!(
        app.shell.status_message.contains("Saved")
            && app.shell.status_message.contains("saved_ok.srt"),
        "EN non-ASS save success must update status bar, got {:?}",
        app.shell.status_message
    );
    assert!(app.shell.pending_error.is_none());
}

#[test]
fn d29_ass_parse_warnings_log_individual_details() {
    let dir = tempdir().expect("tempdir");
    let malformed_ass = dir.path().join("malformed_lines.ass");
    fs::write(
        &malformed_ass,
        concat!(
            "[Script Info]\n",
            "ScriptType: v4.00+\n\n",
            "[Events]\n",
            "Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n",
            "Dialogue: 0,INVALID_START,0:00:02.00,Default,,0,0,0,,LineBadStart\n",
            "Dialogue: 0,0:00:01.00,INVALID_END,Default,,0,0,0,,LineBadEnd\n",
        ),
    )
    .expect("write malformed ass");
    let mut app_ass = new_app_in(dir.path());
    app_ass.shell.set_locale(Locale::Vi);
    app_ass
        .open_file(&malformed_ass)
        .expect("open malformed ass");
    let logs = app_ass.shell.dialogs.log_lines.join("\n");
    assert!(
        logs.contains("INVALID_START") || logs.contains("line ") || logs.contains("dòng "),
        "ASS parse warning logs must preserve individual warning details, got:\n{logs}"
    );
    assert!(
        logs.lines().filter(|l| l.contains("WARN")).count() >= 2,
        "expected individual WARN detail entries in log_lines, got:\n{logs}"
    );
}

#[test]
fn d29_vtt_open_warnings_localize_in_vi() {
    let dir = tempdir().expect("tempdir");
    let empty_vtt = dir.path().join("empty_cues.vtt");
    fs::write(&empty_vtt, b"WEBVTT\n\n").expect("write 0-cue vtt");
    let mut app_vtt = new_app_in(dir.path());
    app_vtt.shell.set_locale(Locale::Vi);
    open_subtitle_any_format(&mut app_vtt, &empty_vtt, None).expect("open 0-cue vtt");
    let notice = app_vtt.notice.as_deref().expect("vtt warning notice");
    assert!(
        !notice.contains("Subtitle open warnings ("),
        "VTT open notice used hardcoded English wrapper: {notice}"
    );
    assert!(
        !notice.contains("WebVTT file contains 0 subtitle cues"),
        "VTT open notice leaked raw English warning: {notice}"
    );
    let vtt_logs = app_vtt.shell.dialogs.log_lines.join("\n");
    assert!(
        !vtt_logs.contains("WebVTT file contains 0 subtitle cues"),
        "VTT Event Log leaked raw English warning: {vtt_logs}"
    );
}

#[test]
fn d07_open_linked_files_prompt_and_errors_localize_sidecar_labels_in_vi() {
    let dir = tempdir().expect("tempdir");
    let video_p = dir.path().join("clip.mkv");
    fs::write(&video_p, b"stub mkv").expect("write stub mkv");
    let ass_p = dir.path().join("linked.ass");
    fs::write(
        &ass_p,
        concat!(
            "[Script Info]\n",
            "ScriptType: v4.00+\n\n",
            "[Aegisub Project Garbage]\n",
            "Video File: clip.mkv\n",
            "Audio File: missing_audio.wav\n\n",
            "[Events]\n",
            "Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n",
            "Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,Line\n",
        ),
    )
    .expect("write linked ass");

    let mut app = new_app_in(dir.path());
    app.shell.set_locale(Locale::Vi);
    app.open_file(&ass_p).expect("open linked ass");

    let notice = app.notice.as_deref().expect("missing audio notice");
    assert!(
        !notice.contains("Audio File:"),
        "missing sidecar notice leaked raw 'Audio File:': {notice}"
    );
    assert!(
        notice.contains("Tệp âm thanh:"),
        "expected localized 'Tệp âm thanh:' in notice: {notice}"
    );
    app.notice = None;

    let ctx = egui::Context::default();
    let mut texts_vec = Vec::new();
    for _ in 0..3 {
        texts_vec = pump_frame_texts(&mut app, &ctx);
    }
    let texts = texts_vec.join("\n");
    assert!(
        !texts.contains("Video File:"),
        "Open Linked Files dialog leaked raw 'Video File:':\n{texts}"
    );
    assert!(
        texts.contains("Tệp video:"),
        "Open Linked Files dialog must show localized 'Tệp video:':\n{texts}"
    );
}

#[test]
fn dirty_drop_binary_subtitle_uses_clean_user_message_without_document_prefix() {
    let dir = tempdir().expect("tempdir");
    let bad_ass = dir.path().join("binary_drop.ass");
    fs::write(&bad_ass, b"\x00\x01\x02not-valid-ass-payload").expect("write bad ass");

    for locale in [Locale::En, Locale::Vi] {
        let mut app = EditorApp::new_without_demo_media(EditorApp::default_untitled_script());
        app.shell.headless_no_rfd = true;
        app.autosave_cfg = autosave::AutosaveConfig::from_base_dir(&dir.path().join("autosave"));
        app.shell.settings.general.autoload_linked_files = settings::LinkedFilesMode::Ask;
        app.shell.set_locale(locale);
        app.shell
            .doc
            .amend_text(0, "edit", "UnsavedBeforeDrop")
            .expect("amend");
        app.shell.doc.flush_amend().expect("flush");
        assert!(app.has_unsaved_changes());

        app.shell.dropped_files.push(bad_ass.clone());
        let _ = pump_frame_texts(&mut app, &egui::Context::default());

        assert_eq!(
            app.shell.dialogs.open, None,
            "invalid binary drop must be rejected before UnsavedChangesPrompt"
        );
        let notice = app.notice.as_deref().expect("error notice on invalid drop");
        for forbidden in ["document error:", "autosave error:", "I/O error:"] {
            assert!(
                !notice.contains(forbidden),
                "{locale:?}: dirty drop error leaked `{forbidden}`: {notice}"
            );
        }
    }
}
