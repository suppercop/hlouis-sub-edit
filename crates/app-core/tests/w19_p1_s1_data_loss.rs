//! W19 P1 S1: regression tests for four data-loss bugs (H-07, H-09). All data is invented.

use std::fs;
use std::path::Path;

use app_core::EditorApp;
use ass_core::ScriptFile;
use second_sub::SecondSubMode;

const SEC_ASS: &str = "[Script Info]\nScriptType: v4.00+\nPlayResX: 1280\nPlayResY: 720\n\n\
[V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\n\
Style: Default,Arial,48,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1\n\n\
[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n\
Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,Caf\u{e9} one\n\
Dialogue: 0,0:00:03.00,0:00:04.00,Default,,0,0,0,,Second line\n";

fn app_in(dir: &Path) -> EditorApp {
    let mut app = EditorApp::new_without_demo_media(ScriptFile::new_default());
    app.autosave_cfg = autosave::AutosaveConfig::from_base_dir(dir);
    app
}

/// Opens an invented Windows-1252 second subtitle in Mode B and returns its path.
fn open_latin1_second(app: &mut EditorApp, dir: &Path) -> std::path::PathBuf {
    let sec_path = dir.join("sec.ass");
    // 0xE9 alone is not valid UTF-8, so the file is detected as a single-byte code page.
    let bytes: Vec<u8> = SEC_ASS
        .chars()
        .map(|c| u8::try_from(u32::from(c)).expect("latin1"))
        .collect();
    fs::write(&sec_path, &bytes).expect("write second");
    app.set_second_subtitle_mode(SecondSubMode::Editable);
    app.open_second_subtitle(&sec_path).expect("open second");
    assert_eq!(
        app.second_sub.as_ref().expect("second").mode,
        SecondSubMode::Editable
    );
    sec_path
}

#[test]
fn h07a_second_subtitle_save_as_utf8_writes_utf8_not_the_old_code_page() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut app = app_in(dir.path());
    open_latin1_second(&mut app, dir.path());
    assert!(
        !app.second_sub
            .as_ref()
            .expect("second")
            .doc
            .encoding()
            .eq_ignore_ascii_case("UTF-8"),
        "the fixture must open as a legacy code page"
    );
    let dest = dir.path().join("out_utf8.ass");
    app_core::file_menu::save_subtitle_any_format_for(&mut app, &dest, "UTF-8", true, None)
        .expect("save as UTF-8");
    let bytes = fs::read(&dest).expect("read");
    let text = std::str::from_utf8(&bytes).expect("the file must be valid UTF-8");
    assert!(text.contains("Caf\u{e9} one"), "{text}");
    assert!(
        app.second_sub
            .as_ref()
            .expect("second")
            .doc
            .encoding()
            .eq_ignore_ascii_case("UTF-8"),
        "the document now records UTF-8"
    );
}

#[test]
fn h07b_second_subtitle_non_ass_and_other_encoding_saves_run_all_after_save_steps() {
    let dir = tempfile::tempdir().expect("tempdir");
    let main_path = dir.path().join("main.ass");
    fs::write(&main_path, SEC_ASS).expect("write main");
    let mut app = app_in(dir.path());
    app.open_file(&main_path).expect("open main");
    let sec_path = open_latin1_second(&mut app, dir.path());
    let lock_exists = |app: &EditorApp, p: &Path| {
        let stem = autosave::namespaced_second_sub_stem(Some(p), "second_sub");
        app.autosave_cfg
            .autosave_dir
            .join(format!("{stem}.session.lock"))
            .exists()
    };
    assert!(lock_exists(&app, &sec_path), "lock for the opened file");

    for (name, enc) in [
        ("b.srt", "UTF-8"),
        ("c.ass", "Windows-1252"),
        ("d.vtt", "UTF-8"),
    ] {
        let dest = dir.path().join(name);
        {
            let sec = app.second_sub.as_mut().expect("second");
            sec.autosave_enqueued_commit = Some(42);
        }
        app_core::file_menu::save_subtitle_any_format_for(&mut app, &dest, enc, true, None)
            .unwrap_or_else(|e| panic!("save {name}: {e}"));
        let sec = app.second_sub.as_ref().expect("second");
        assert_eq!(sec.path.as_deref(), Some(dest.as_path()), "{name}");
        assert_eq!(
            sec.autosave_enqueued_commit, None,
            "{name}: the autosave marker must be reset"
        );
        assert!(
            lock_exists(&app, &dest),
            "{name}: the lock must follow the new path"
        );
        let prefs = app
            .shell
            .settings
            .ui_state
            .second_sub_per_file
            .values()
            .any(|p| p.path.as_deref() == Some(dest.to_string_lossy().as_ref()));
        assert!(prefs, "{name}: per-file prefs must point at the new file");
    }
}

#[test]
fn h07b_second_subtitle_format_without_path_change_is_not_treated_as_saved() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut app = app_in(dir.path());
    let sec_path = open_latin1_second(&mut app, dir.path());
    {
        let sec = app.second_sub.as_mut().expect("second");
        sec.autosave_enqueued_commit = Some(7);
    }
    let dest = dir.path().join("out.sub");
    app_core::file_menu::save_subtitle_any_format_for(&mut app, &dest, "UTF-8", true, Some(25.0))
        .expect("export MicroDVD");
    let sec = app.second_sub.as_ref().expect("second");
    assert_eq!(sec.path.as_deref(), Some(sec_path.as_path()));
    assert_eq!(
        sec.autosave_enqueued_commit,
        Some(7),
        "an export that keeps the path must not reset the autosave marker"
    );
}

fn utf16le_no_bom(text: &str) -> Vec<u8> {
    text.encode_utf16().flat_map(u16::to_le_bytes).collect()
}

const ZERO_EVENT_SSA: &str = "[Script Info]\nScriptType: v4.00\nTitle: Invented\n\n\
[V4 Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, TertiaryColour, BackColour, Bold, Italic, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, AlphaLevel, Encoding\n\
Style: Default,Arial,20,16777215,255,0,0,0,0,1,2,2,2,10,10,10,0,1\n\n\
[Events]\nFormat: Marked, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n";

#[test]
fn h09a_zero_event_bomless_utf16_ssa_does_not_adopt_the_ssa_path() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("empty.ssa");
    let original = utf16le_no_bom(ZERO_EVENT_SSA);
    fs::write(&path, &original).expect("write");
    let mut app = app_in(dir.path());
    app_core::file_menu::open_subtitle_any_format(&mut app, &path, None).expect("open");
    assert!(
        app.current_path.is_none(),
        "an .ssa import is untitled, so Ctrl+S cannot overwrite it: {:?}",
        app.current_path
    );
    assert_eq!(app.shell.script_name, "empty.ass");
    assert_eq!(fs::read(&path).expect("read"), original, "file untouched");
}

#[test]
fn h09a_zero_event_bomless_utf16_ass_still_opens_as_ass() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("empty.ass");
    let text = "[Script Info]\nScriptType: v4.00+\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n";
    fs::write(&path, utf16le_no_bom(text)).expect("write");
    let mut app = app_in(dir.path());
    app_core::file_menu::open_subtitle_any_format(&mut app, &path, None).expect("open");
    assert_eq!(app.current_path.as_deref(), Some(path.as_path()));
}

const WARN_SRT: &str =
    "1\n00:00:05,000 --> 00:00:02,000\nHello\n\n2\n00:00:06,000 --> 00:00:07,000\nWorld\n";

#[test]
fn h09b_open_with_charset_srt_keeps_warnings_and_runs_open_hooks() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("cues.srt");
    fs::write(&path, WARN_SRT).expect("write");
    let mut app = app_in(dir.path());
    app_core::dialogs_extra_bridge::load_decoded_subtitle(&mut app, &path, WARN_SRT)
        .expect("load srt");
    let notice = app.notice.clone().unwrap_or_default();
    assert!(
        notice.contains("earlier than start"),
        "SRT parse warnings must reach the user: {notice:?}"
    );
    assert!(app.shell.file_menu.recent_files.contains(&path));
    assert!(app.shell.file_menu.autosave_dir.is_some());
    assert!(app.current_path.is_none());
    assert_eq!(app.shell.script_name, "cues.ass");
    assert_eq!(app.shell.doc.script().events().count(), 2);
}

#[test]
fn h09b_open_with_charset_ssa_runs_open_hooks_and_keeps_encoding_metadata() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("styled.ssa");
    fs::write(&path, ZERO_EVENT_SSA).expect("write");
    let mut app = app_in(dir.path());
    app_core::dialogs_extra_bridge::load_decoded_subtitle(&mut app, &path, ZERO_EVENT_SSA)
        .expect("load ssa");
    assert!(app.shell.file_menu.recent_files.contains(&path));
    assert!(app.shell.file_menu.autosave_dir.is_some());
    assert!(app.current_path.is_none());
    assert_eq!(app.shell.script_name, "styled.ass");
    assert_eq!(app.shell.doc.encoding(), "UTF-8");
}

fn style_editor_setup(app: &mut EditorApp) {
    app.shell.style_editor.target = ui_style_manager::StyleEditTarget::Script {
        original_name: "Default".to_owned(),
    };
    "Default".clone_into(&mut app.shell.dialogs.style_editor.name);
    "Invented Sans".clone_into(&mut app.shell.dialogs.style_editor.font_name);
    app.shell.dialogs.style_editor.font_size = 61.0;
    app.shell.second_sub_ui.style_editor_targets_second = true;
}

#[test]
fn h10_style_editor_apply_command_edits_the_second_subtitle_never_main() {
    let dir = tempfile::tempdir().expect("tempdir");
    let sec_path = dir.path().join("sec.ass");
    fs::write(&sec_path, SEC_ASS).expect("write");
    let mut app = app_in(dir.path());
    app.set_second_subtitle_mode(SecondSubMode::Editable);
    app.open_second_subtitle(&sec_path).expect("open second");
    let main_font = app
        .shell
        .doc
        .script()
        .styles()
        .next()
        .map(|s| s.fontname().to_owned());
    style_editor_setup(&mut app);
    app.execute_command("dialog/style_editor/apply")
        .expect("apply");
    let sec = app.second_sub.as_ref().expect("second");
    let st = sec.doc.script().styles().next().expect("style");
    assert_eq!(st.fontname(), "Invented Sans");
    assert!(sec.has_unsaved_changes());
    assert_eq!(
        app.shell
            .doc
            .script()
            .styles()
            .next()
            .map(|s| s.fontname().to_owned()),
        main_font,
        "Main must not change"
    );
    assert!(!app.shell.doc.is_dirty());
}

#[test]
fn h10_style_editor_apply_command_refuses_when_second_is_not_editable_or_absent() {
    let dir = tempfile::tempdir().expect("tempdir");
    let sec_path = dir.path().join("sec.ass");
    fs::write(&sec_path, SEC_ASS).expect("write");
    let mut app = app_in(dir.path());
    style_editor_setup(&mut app);
    assert!(app.execute_command("dialog/style_editor/apply").is_err());
    app.open_second_subtitle(&sec_path).expect("open second");
    assert_eq!(
        app.second_sub.as_ref().expect("second").mode,
        SecondSubMode::ReferenceOnly
    );
    assert!(app.execute_command("dialog/style_editor/apply").is_err());
    assert!(!app.shell.doc.is_dirty(), "Main must not change");
    assert!(
        !app.second_sub
            .as_ref()
            .expect("second")
            .has_unsaved_changes()
    );
}
