//! Integration tests for `app_core::file_menu` multi-format open/save, `EditorApp::open_file`
//! delegation, non-ASS Save safety, and extended Script Properties dialog apply/cancel.

#![forbid(unsafe_code)]

use app_core::EditorApp;
struct TestZeroClock;
impl playback::Clock for TestZeroClock {
    fn now_ns(&self) -> u64 {
        0
    }
}
use app_core::dialogs_extra_bridge::process_pending_extra_actions;
use app_core::file_menu::{
    apply_extended_properties, open_subtitle_any_format, save_subtitle_any_format,
};
use app_core::media::{FileDialogs, PickKind};
use ass_core::{AssEvent, AssTime, ScriptFile};
use std::path::{Path, PathBuf};
use tempfile::tempdir;
use ui_dialogs::ActiveDialog;

struct MockSaveDialog {
    save_dest: PathBuf,
}

impl FileDialogs for MockSaveDialog {
    fn pick_file(&mut self, _kind: PickKind) -> Option<PathBuf> {
        None
    }

    fn pick_save(&mut self, _default_name: &str) -> Option<PathBuf> {
        Some(self.save_dest.clone())
    }
}

struct MockOpenDialog(Option<PathBuf>);

impl FileDialogs for MockOpenDialog {
    fn pick_file(&mut self, _kind: PickKind) -> Option<PathBuf> {
        self.0.take()
    }

    fn pick_save(&mut self, _default_name: &str) -> Option<PathBuf> {
        None
    }
}

#[test]
fn open_and_save_all_seven_subtitle_formats_through_app_core() {
    let dir = tempdir().expect("tempdir");
    let mut script = ScriptFile::new_default();
    script
        .ensure_events_section_mut()
        .push_event(AssEvent::dialogue(
            AssTime::from_cs(100),
            AssTime::from_cs(350),
            "Xin chào thế giới!".to_owned(),
        ));
    let mut app = EditorApp::new_without_demo_media(script);

    for ext in ["ass", "ssa", "srt", "sub", "txt", "ttxt", "vtt"] {
        let path = dir.path().join(format!("sample.{ext}"));
        save_subtitle_any_format(&mut app, &path, "UTF-8").expect("save format");
        assert!(path.exists(), "saved {ext}");

        let mut reader_app = EditorApp::new_without_demo_media(ScriptFile::new_default());
        open_subtitle_any_format(&mut reader_app, &path, None).expect("open format");
        let events: Vec<&str> = reader_app
            .shell
            .doc
            .script()
            .events()
            .filter(|e| e.kind() == ass_core::EventKind::Dialogue)
            .map(AssEvent::text)
            .collect();
        assert!(
            events.iter().any(|t| t.contains("Xin chào thế giới!")),
            "round-trip text preserved for {ext}: {events:?}"
        );
        assert_eq!(reader_app.shell.file_menu.recent_files.first(), Some(&path));
    }

    // Explicit encoding override works on UTF-16LE.
    let v_path = dir.path().join("viet_utf16.srt");
    save_subtitle_any_format(&mut app, &v_path, "UTF-16LE").expect("save utf16le");
    let mut enc_app = EditorApp::new_without_demo_media(ScriptFile::new_default());
    open_subtitle_any_format(&mut enc_app, &v_path, Some("UTF-16LE")).expect("open utf16le");
    let texts: Vec<&str> = enc_app
        .shell
        .doc
        .script()
        .events()
        .map(AssEvent::text)
        .collect();
    assert!(texts.iter().any(|t| t.contains("Xin chào thế giới!")));
}

#[test]
fn editor_app_open_file_delegates_all_subtitle_formats_and_choose_encoding() {
    let dir = tempdir().expect("tempdir");
    let mut script = ScriptFile::new_default();
    script
        .ensure_events_section_mut()
        .push_event(AssEvent::dialogue(
            AssTime::from_cs(100),
            AssTime::from_cs(350),
            "Subtitle format corpus line".to_owned(),
        ));
    let mut writer_app = EditorApp::new_without_demo_media(script);

    for ext in ["ass", "ssa", "srt", "sub", "txt", "ttxt", "vtt"] {
        let path = dir.path().join(format!("open_via_app.{ext}"));
        save_subtitle_any_format(&mut writer_app, &path, "UTF-8").expect("save fixture");

        let mut app = EditorApp::new_without_demo_media(ScriptFile::new_default());
        app.open_file(&path).expect("EditorApp::open_file");
        let events: Vec<&str> = app
            .shell
            .doc
            .script()
            .events()
            .filter(|e| e.kind() == ass_core::EventKind::Dialogue)
            .map(AssEvent::text)
            .collect();
        assert!(
            events
                .iter()
                .any(|t| t.contains("Subtitle format corpus line")),
            "EditorApp::open_file failed for {ext}: {events:?}"
        );
        if ext == "ass" {
            assert_eq!(app.current_path.as_deref(), Some(path.as_path()));
        } else {
            assert_eq!(app.current_path, None);
            assert_eq!(app.shell.script_name, "open_via_app.ass");
        }
    }

    // ChooseEncoding confirmation on a non-ASS format (.vtt) delegates to open_subtitle_any_format.
    let vtt_path = dir.path().join("charset_test.vtt");
    save_subtitle_any_format(&mut writer_app, &vtt_path, "UTF-8").expect("save vtt");
    let mut enc_app = EditorApp::new_without_demo_media(ScriptFile::new_default());
    "UTF-8".clone_into(&mut enc_app.shell.choose_encoding.selected_encoding);
    enc_app.shell.pending_encoding_open = Some((vtt_path, String::new()));
    process_pending_extra_actions(&mut enc_app);
    assert!(
        enc_app
            .shell
            .doc
            .script()
            .events()
            .any(|e| e.text().contains("Subtitle format corpus line"))
    );
    assert_eq!(enc_app.current_path, None);
    assert_eq!(enc_app.shell.script_name, "charset_test.ass");
}

#[test]
fn ctrl_s_on_opened_srt_does_not_overwrite_original_srt() {
    let dir = tempdir().expect("tempdir");
    let srt_path = dir.path().join("episode01.srt");
    let srt_bytes = b"1\n00:00:01,000 --> 00:00:03,000\nOriginal SRT line\n";
    std::fs::write(&srt_path, srt_bytes).expect("write srt");

    let mut app = EditorApp::new_without_demo_media(ScriptFile::new_default());
    app.open_file(&srt_path).expect("open srt");
    assert_eq!(app.current_path, None);
    assert_eq!(app.shell.script_name, "episode01.ass");

    // Ctrl+S without a save dialog must fail instead of overwriting the .srt.
    assert!(app.execute_command("subtitle/save").is_err());
    assert_eq!(std::fs::read(&srt_path).expect("read srt"), srt_bytes);

    // Ctrl+S with Save As dialog writes .ass to the chosen path, leaving .srt untouched.
    let ass_out = dir.path().join("episode01.ass");
    app.file_dialogs = Some(Box::new(MockSaveDialog {
        save_dest: ass_out.clone(),
    }));
    assert!(app.save_or_save_as().expect("save_or_save_as"));
    assert!(ass_out.exists());
    assert_eq!(
        std::fs::read(&srt_path).expect("read srt after save"),
        srt_bytes
    );
    assert_eq!(app.current_path.as_deref(), Some(Path::new(&ass_out)));
}

#[test]
fn apply_extended_properties_writes_all_eight_script_fields_and_layout_res() {
    let mut app = EditorApp::new_without_demo_media(ScriptFile::new_default());
    app.shell.execute_command("subtitle/properties");
    app.shell.dialogs.models.properties.title = "Episode 01".to_owned();
    app.shell.dialogs.properties_extra.original_script = "HLouis".to_owned();
    app.shell.dialogs.properties_extra.translation = "Team VI".to_owned();
    app.shell.dialogs.properties_extra.editing = "Editor A".to_owned();
    app.shell.dialogs.properties_extra.timing = "Timer B".to_owned();
    app.shell.dialogs.properties_extra.synch_point = "0:00:00".to_owned();
    app.shell.dialogs.properties_extra.updated_by = "Updater C".to_owned();
    app.shell.dialogs.properties_extra.update_details = "v2".to_owned();
    app.shell.dialogs.properties_extra.layout_res_x = 1920;
    app.shell.dialogs.properties_extra.layout_res_y = 1080;

    apply_extended_properties(&mut app).expect("apply extended props");
    let parsed = script_props::ScriptProperties::from_script(app.shell.doc.script());
    assert_eq!(parsed.title.as_deref(), Some("Episode 01"));
    assert_eq!(parsed.original_script, "HLouis");
    assert_eq!(parsed.original_translation, "Team VI");
    assert_eq!(parsed.original_editing, "Editor A");
    assert_eq!(parsed.original_timing, "Timer B");
    assert_eq!(parsed.synch_point, "0:00:00");
    assert_eq!(parsed.updated_by, "Updater C");
    assert_eq!(parsed.update_details, "v2");
    assert_eq!(parsed.layout_res_x, Some(1920));
    assert_eq!(parsed.layout_res_y, Some(1080));
}

#[test]
fn properties_ok_is_one_undo_step_and_cancel_changes_nothing() {
    let mut app = EditorApp::new_without_demo_media(ScriptFile::new_default());
    let initial_props = script_props::ScriptProperties::from_script(app.shell.doc.script());
    let undo_initial = app.shell.doc.undo_len();

    // Open Properties, edit fields, then Cancel (close without apply) -> nothing changes.
    app.shell.execute_command("subtitle/properties");
    assert_eq!(app.shell.dialogs.open, Some(ActiveDialog::Properties));
    app.shell.dialogs.models.properties.title = "Cancelled Title".to_owned();
    app.shell.dialogs.properties_extra.original_script = "Cancelled".to_owned();
    app.shell.dialogs.open = None;
    assert_eq!(app.shell.doc.undo_len(), undo_initial);
    assert_eq!(
        script_props::ScriptProperties::from_script(app.shell.doc.script()),
        initial_props
    );

    // Re-open Properties, edit every field, then OK ("dialog/properties/apply") -> 1 undo step.
    app.shell.execute_command("subtitle/properties");
    app.shell.dialogs.models.properties.title = "Applied Title".to_owned();
    app.shell.dialogs.models.properties.play_res_x = 1920;
    app.shell.dialogs.models.properties.play_res_y = 1080;
    app.shell.dialogs.models.properties.ycbcr_matrix = "TV.709".to_owned();
    app.shell.dialogs.models.properties.wrap_style = 2;
    app.shell.dialogs.models.properties.scaled_border_and_shadow = false;
    app.shell.dialogs.properties_extra.original_script = "HLouis".to_owned();
    app.shell.dialogs.properties_extra.translation = "Team VI".to_owned();
    app.shell.dialogs.properties_extra.editing = "Editor A".to_owned();
    app.shell.dialogs.properties_extra.timing = "Timer B".to_owned();
    app.shell.dialogs.properties_extra.synch_point = "0:00:05".to_owned();
    app.shell.dialogs.properties_extra.updated_by = "Updater C".to_owned();
    app.shell.dialogs.properties_extra.update_details = "v3".to_owned();
    app.shell.dialogs.properties_extra.layout_res_x = 1280;
    app.shell.dialogs.properties_extra.layout_res_y = 720;

    app.execute_command("dialog/properties/apply")
        .expect("apply properties");
    assert_eq!(app.shell.doc.undo_len(), undo_initial + 1);
    let after = script_props::ScriptProperties::from_script(app.shell.doc.script());
    assert_eq!(after.title.as_deref(), Some("Applied Title"));
    assert_eq!(after.play_res_x, 1920);
    assert_eq!(after.play_res_y, 1080);
    assert_eq!(after.layout_res_x, Some(1280));
    assert_eq!(after.layout_res_y, Some(720));
    assert_eq!(after.ycbcr_matrix, Some(script_props::YCbCrMatrix::Tv709));
    assert_eq!(after.wrap_style, Some(script_props::WrapStyle::NoWrap));
    assert_eq!(after.scaled_border_and_shadow, Some(false));
    assert_eq!(after.original_script, "HLouis");
    assert_eq!(after.original_translation, "Team VI");
    assert_eq!(after.original_editing, "Editor A");
    assert_eq!(after.original_timing, "Timer B");
    assert_eq!(after.synch_point, "0:00:05");
    assert_eq!(after.updated_by, "Updater C");
    assert_eq!(after.update_details, "v3");

    // Single undo restores everything.
    app.execute_command("edit/undo").expect("undo properties");
    assert_eq!(
        script_props::ScriptProperties::from_script(app.shell.doc.script()),
        initial_props
    );
}

#[test]
fn w7_unsaved_prompt_guards_all_replacing_paths_and_second_sub_dirty() {
    let mut s = ScriptFile::new_default();
    s.ensure_events_section_mut().push_event(AssEvent::dialogue(
        AssTime::ZERO,
        AssTime::from_cs(100),
        "Init".to_owned(),
    ));
    let mut app = EditorApp::new_without_demo_media(s);
    app.shell
        .doc
        .amend_text(0, "edit", "Unsaved line")
        .expect("amend");
    assert!(app.shell.doc.is_dirty());

    for cmd in [
        "subtitle/new",
        "subtitle/open",
        "subtitle/open/charset",
        "subtitle/open/autosave",
        "subtitle/open/recent",
    ] {
        app.shell.dialogs.open = None;
        app.shell.pending_commands.clear();
        app.shell.execute_command(cmd);
        assert_eq!(
            app.shell.dialogs.open,
            Some(ActiveDialog::UnsavedChangesPrompt),
            "command `{cmd}` must open UnsavedChangesPrompt when dirty"
        );
    }

    // `subtitle/open/video` defers prompting until scan/track choice reveals an actual replacement.
    app.shell.dialogs.open = None;
    app.shell.pending_commands.clear();
    app.shell.execute_command("subtitle/open/video");
    assert_eq!(app.shell.dialogs.open, None);
    assert_eq!(
        app.shell.pending_commands,
        vec!["subtitle/open/video".to_owned()]
    );

    let dir = tempdir().expect("tempdir");
    let mkv_path = dir.path().join("single_replace.mkv");
    std::fs::write(&mkv_path, synthetic_single_sub_mka()).expect("write mkv");
    app.file_dialogs = Some(Box::new(MockOpenDialog(Some(mkv_path))));
    let ctx = egui::Context::default();
    let raw = egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::Vec2::new(1280.0, 800.0),
        )),
        ..Default::default()
    };
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let mut out = ctx.run_ui(raw.clone(), |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                app.show(ui, &TestZeroClock);
            });
        });
        out.textures_delta.clear();
        if !app.shell.mkv_dialog.in_progress {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "MKV scan did not finish"
        );
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    assert_eq!(
        app.shell.dialogs.open,
        Some(ActiveDialog::UnsavedChangesPrompt),
        "MKV Main replacement onto dirty document must open UnsavedChangesPrompt"
    );
    assert!(app.shell.doc.is_dirty());
    assert_eq!(app.shell.doc.effective_event_text(0), Some("Unsaved line"));
    assert_eq!(app.shell.doc.amended_text_line(), Some((0, "Unsaved line")));

    // Clean main doc, dirty second sub -> title shows `*` and guard triggers.
    let mut app2 = EditorApp::new_without_demo_media(ScriptFile::new_default());
    app2.shell.file_menu.second_sub_dirty = true;
    assert!(app2.shell.window_title().starts_with('*'));
    assert!(app2.shell.can_save_subtitles());
    app2.shell.execute_command("subtitle/open");
    assert_eq!(
        app2.shell.dialogs.open,
        Some(ActiveDialog::UnsavedChangesPrompt)
    );
}

#[test]
fn w7_bad_ass_and_text_srt_open_error_modal_and_empty_srt_opens_blank() {
    let dir = tempdir().expect("tempdir");
    let bad_ass = dir.path().join("F-bad.ass");
    let text_srt = dir.path().join("F-text.srt");
    let empty_srt = dir.path().join("empty.srt");
    std::fs::write(&bad_ass, b"this is not an ass file at all\n").expect("write bad ass");
    std::fs::write(&text_srt, b"just plain text without timestamps\n").expect("write text srt");
    std::fs::write(&empty_srt, b"").expect("write empty srt");

    let mut script = ScriptFile::new_default();
    script
        .ensure_events_section_mut()
        .push_event(AssEvent::dialogue(
            AssTime::ZERO,
            AssTime::from_cs(100),
            "Keep me intact".to_owned(),
        ));
    let mut app = EditorApp::new_without_demo_media(script);

    // Opening F-bad.ass via pending command -> modal Error loading file, old doc untouched.
    app.shell.file_menu.pending_recent_open = Some(bad_ass);
    app.shell
        .pending_commands
        .push("subtitle/open/recent".to_owned());
    let mut out = egui::Context::default().run_ui(egui::RawInput::default(), |ui| {
        app.show(ui, &TestZeroClock);
    });
    out.textures_delta.clear();
    assert!(matches!(
        app.shell.file_menu.modal,
        Some(ui_shell::file_menu_state::FileModal::ErrorLoading { .. })
    ));
    assert_eq!(
        app.shell.doc.script().events().next().expect("ev").text(),
        "Keep me intact"
    );

    // Opening F-text.srt -> modal Error loading file, old doc untouched.
    app.shell.file_menu.modal = None;
    app.shell.file_menu.pending_recent_open = Some(text_srt);
    app.shell
        .pending_commands
        .push("subtitle/open/recent".to_owned());
    let mut out = egui::Context::default().run_ui(egui::RawInput::default(), |ui| {
        app.show(ui, &TestZeroClock);
    });
    out.textures_delta.clear();
    assert!(matches!(
        app.shell.file_menu.modal,
        Some(ui_shell::file_menu_state::FileModal::ErrorLoading { .. })
    ));
    assert_eq!(
        app.shell.doc.script().events().next().expect("ev").text(),
        "Keep me intact"
    );

    // Opening empty.srt -> blank editable doc.
    app.shell.file_menu.modal = None;
    open_subtitle_any_format(&mut app, &empty_srt, None).expect("open empty srt");
    assert_eq!(app.current_path, None);
    assert_eq!(app.shell.script_name, "empty.ass");
}

#[test]
fn w7_autosave_keep_count_seed_12_prunes_to_10_and_discard_deletes_stale_files() {
    let dir = tempdir().expect("tempdir");
    let mut app = EditorApp::new_without_demo_media(ScriptFile::new_default());
    app.autosave_cfg = autosave::AutosaveConfig::from_base_dir(dir.path());
    app.shell.settings.paths.autosave_dir =
        app.autosave_cfg.autosave_dir.to_string_lossy().into_owned();
    app.shell.settings.autosave.keep_count = 10;
    app.apply_settings_to_shell();
    assert_eq!(app.autosave_cfg.max_keep, 10);

    for i in 0..12u32 {
        let payload = format!("[Script Info]\n; v{i}\n");
        let _ = autosave::write_autosave_now(
            &app.autosave_cfg.autosave_dir,
            "seed12",
            payload.as_bytes(),
            app.autosave_cfg.max_keep,
            None,
        )
        .expect("write autosave");
    }
    let groups = autosave::list_autosave_groups(&app.autosave_cfg.autosave_dir).expect("list");
    assert_eq!(groups.len(), 1);
    assert_eq!(groups[0].versions.len(), 10);

    // Simulate crash recovery candidates and Discard -> files deleted from disk.
    let stale_path = groups[0].versions[0].path.clone();
    assert!(stale_path.exists());
    app.recovery_candidates = vec![autosave::RecoveryCandidate {
        path: stale_path.clone(),
        modified: std::time::SystemTime::now(),
    }];
    app.execute_command("dialog/recovery/discard")
        .expect("discard");
    assert!(!stale_path.exists());
    assert_eq!(app.recovery_candidates.len(), 0);
}

#[test]
fn w7_ycbcr_auto_applies_on_video_load_and_save_as_non_ass_keeps_ass_dirty() {
    let dir = tempdir().expect("tempdir");
    let mut script = ScriptFile::new_default();
    script
        .ensure_events_section_mut()
        .push_event(AssEvent::dialogue(
            AssTime::from_cs(100),
            AssTime::from_cs(300),
            "{\\i1}Styled{\\i0} line".to_owned(),
        ));
    let mut app = EditorApp::new_without_demo_media(script);
    let dummy_vid = dir.path().join("video.mkv");
    std::fs::write(&dummy_vid, b"not-mkv").expect("write dummy");
    app.attach_video_provider(
        Box::new(app_core::media::DummyVideoProvider::new(1920, 1080, 24, 1)),
        Some(dummy_vid),
    );
    let props = script_props::ScriptProperties::from_script(app.shell.doc.script());
    assert_eq!(props.ycbcr_matrix, Some(script_props::YCbCrMatrix::Tv709));

    // Save As .srt via shared writer -> keeps ASS in memory, stays dirty, does not pollute Recent, matches Export.
    let ass_path = dir.path().join("orig.ass");
    app.save_as(&ass_path).expect("save ass");
    app.shell
        .doc
        .amend_text(0, "edit", "{\\i1}Edited{\\i0} line")
        .expect("amend");
    assert!(app.shell.doc.is_dirty());

    let srt_dest = dir.path().join("exported_copy.srt");
    save_subtitle_any_format(&mut app, &srt_dest, "UTF-8").expect("save srt");
    assert_eq!(app.current_path.as_deref(), Some(ass_path.as_path()));
    assert!(app.shell.doc.is_dirty(), "doc must stay dirty against .ass");
    assert_eq!(app.shell.file_menu.recent_files.first(), Some(&ass_path));
    assert!(!app.shell.file_menu.recent_files.contains(&srt_dest));
    let written_srt = std::fs::read(&srt_dest).expect("read srt");
    let direct_export = subtitle_formats::write_subtitle_bytes_with_bom(
        app.shell.doc.script(),
        subtitle_formats::SubtitleFormat::Srt,
        &subtitle_formats::WriteOptions::default(),
        app.shell.doc.has_bom(),
    )
    .expect("export srt");
    assert_eq!(written_srt, direct_export);
}

#[test]
fn w7_ctrl_s_saves_second_sub_when_edit_target_and_single_track_mka_auto_imports() {
    let dir = tempdir().expect("tempdir");
    let mut sec_script = ScriptFile::new_default();
    sec_script
        .ensure_events_section_mut()
        .push_event(AssEvent::dialogue(
            AssTime::ZERO,
            AssTime::from_cs(200),
            "Second sub line".to_owned(),
        ));
    let sec_path = dir.path().join("second.ass");
    std::fs::write(&sec_path, ass_core::serialize_ass(&sec_script)).expect("write sec");

    let mut app = EditorApp::new_without_demo_media(ScriptFile::new_default());
    app.open_second_subtitle(&sec_path).expect("open sec");
    app.set_second_subtitle_mode(second_sub::SecondSubMode::Editable);
    app.set_second_subtitle_edit_target(second_sub::EditTarget::Second);
    {
        let sec = app.second_sub.as_mut().expect("sec");
        let cmd = ass_core::EditCommand::ModifyEventText {
            index: 0,
            before: "Second sub line".to_owned(),
            after: "Updated second sub".to_owned(),
        };
        sec.commit_edit(cmd, document::CommitType::TEXT, "edit 2nd")
            .expect("commit 2nd");
    }
    app.shell.execute_command("subtitle/save");
    let mut out = egui::Context::default().run_ui(egui::RawInput::default(), |ui| {
        app.show(ui, &TestZeroClock);
    });
    out.textures_delta.clear();
    let saved_sec = std::fs::read_to_string(&sec_path).expect("read saved sec");
    assert!(saved_sec.contains("Updated second sub"));
}

#[test]
fn save_filters_have_encore_transtation_no_backticks_and_vi_modals_work() {
    use app_core::file_menu::{
        SUBTITLE_SAVE_FILTERS, open_mkv_subtitles_or_auto_import, open_subtitle_interactive,
        show_error_loading_modal, subtitle_save_filters_localized,
    };

    // 1. All 10 formats present without backticks in UI labels.
    assert!(SUBTITLE_SAVE_FILTERS.len() >= 10);
    assert!(
        SUBTITLE_SAVE_FILTERS
            .iter()
            .any(|(_, exts)| exts.contains(&"encore.txt"))
    );
    assert!(
        SUBTITLE_SAVE_FILTERS
            .iter()
            .any(|(_, exts)| exts.contains(&"transtation.txt"))
    );
    for (lbl, _) in SUBTITLE_SAVE_FILTERS {
        assert!(!lbl.contains('`'), "stray backtick in save filter: {lbl}");
    }

    // 2. Encore / TranStation round-trip writing via SubtitleFormat::from_path.
    let dir = tempdir().expect("tempdir");
    let mut script = ScriptFile::new_default();
    script
        .ensure_events_section_mut()
        .push_event(AssEvent::dialogue(
            AssTime::from_cs(100),
            AssTime::from_cs(300),
            "Xin chào".to_owned(),
        ));
    let mut app = EditorApp::new_without_demo_media(script);
    let encore_path = dir.path().join("movie.encore.txt");
    let ts_path = dir.path().join("movie.transtation.txt");
    save_subtitle_any_format(&mut app, &encore_path, "UTF-8").expect("save encore");
    save_subtitle_any_format(&mut app, &ts_path, "UTF-8").expect("save transtation");
    assert!(
        std::fs::read_to_string(&encore_path)
            .expect("read encore")
            .contains("00:00:01:00")
    );
    assert!(
        std::fs::read_to_string(&ts_path)
            .expect("read ts")
            .contains("SUB[0 N 00:00:01:00>00:00:03:00]")
    );

    // 3. Vietnamese locale: localized filters, localized error modal, and MicroDVD missing-FPS modal.
    app.shell.set_locale(i18n_catalog::Locale::Vi);
    let vi_filters = subtitle_save_filters_localized(&app.shell.catalog);
    assert!(vi_filters.iter().any(|(l, _)| l.contains("Văn bản thuần")));

    show_error_loading_modal(&mut app, "");
    match &app.shell.file_menu.modal {
        Some(ui_shell::file_menu_state::FileModal::ErrorLoading { title, message }) => {
            assert_eq!(title, "Lỗi mở tệp");
            assert_eq!(message, "Không thể tải tệp phụ đề.");
        }
        other => panic!("expected localized ErrorLoading modal, got {other:?}"),
    }

    let sub_path = dir.path().join("no_fps_header.sub");
    std::fs::write(&sub_path, b"{10}{50}Hello\n").expect("write sub");
    open_subtitle_interactive(&mut app, &sub_path, None).expect("prompt microdvd fps");
    assert!(matches!(
        app.shell.file_menu.modal,
        Some(ui_shell::file_menu_state::FileModal::MicroDvdFps { .. })
    ));

    // 4. Invalid MKV returns error cleanly from single-open helper.
    let bad_mkv = dir.path().join("broken.mkv");
    std::fs::write(&bad_mkv, b"not-an-mkv").expect("write bad mkv");
    assert!(open_mkv_subtitles_or_auto_import(&mut app, &bad_mkv).is_err());
}

fn ebml_elem_test(id: &[u8], payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(id.len() + 4 + payload.len());
    out.extend_from_slice(id);
    let len = payload.len();
    assert!(len < (1 << 14), "test element payload fits in 2-byte VINT");
    let bytes = u16::try_from(len).expect("len < 16384").to_be_bytes();
    out.push(0x40 | bytes[0]);
    out.push(bytes[1]);
    out.extend_from_slice(payload);
    out
}

#[test]
fn w7_binary_garbage_ass_shows_error_modal_directly_without_choose_encoding() {
    use app_core::file_menu::open_subtitle_interactive;

    let dir = tempdir().expect("tempdir");
    let bad_bin = dir.path().join("F-bad-bin.ass");
    // Contains NUL and non-UTF-8 bytes with no ASS section headers or dialogue lines.
    std::fs::write(&bad_bin, [0x00u8, 0xFF, 0xFE, 0x01, 0x82, 0xA0, 0x00, b'x']).expect("write");

    let mut script = ScriptFile::new_default();
    script
        .ensure_events_section_mut()
        .push_event(AssEvent::dialogue(
            AssTime::ZERO,
            AssTime::from_cs(150),
            "Preserve me".to_owned(),
        ));
    let mut app = EditorApp::new_without_demo_media(script);

    let err = open_subtitle_interactive(&mut app, &bad_bin, None).unwrap_err();
    assert!(
        !err.to_string().contains("ChooseEncoding"),
        "expected invalid ASS error, got {err}"
    );
    assert_eq!(app.shell.dialogs.open, None, "must NOT open ChooseEncoding");

    // Through host command dispatch ("subtitle/open/recent"), opens localized ErrorLoading modal directly.
    app.shell.file_menu.pending_recent_open = Some(bad_bin);
    app.execute_command("subtitle/open/recent")
        .expect("queue recent open command");
    let ctx = egui::Context::default();
    let raw = egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::Vec2::new(1280.0, 800.0),
        )),
        ..Default::default()
    };
    let mut out = ctx.run_ui(raw, |ui| {
        egui::CentralPanel::default().show(ui, |ui| {
            app.show(ui, &TestZeroClock);
        });
    });
    out.textures_delta.clear();
    assert_eq!(app.shell.dialogs.open, None, "must NOT open ChooseEncoding");
    match &app.shell.file_menu.modal {
        Some(ui_shell::file_menu_state::FileModal::ErrorLoading { title, message }) => {
            assert_eq!(title, "Error loading file");
            assert!(
                !message.contains("subtitle/open") && !message.contains("document error:"),
                "internal error prefix leaked into modal: {message}"
            );
        }
        other => panic!("expected ErrorLoading modal directly, got {other:?}"),
    }
    assert_eq!(
        app.shell.doc.script().events().next().expect("ev").text(),
        "Preserve me"
    );

    // Valid legacy Shift-JIS ASS still triggers ChooseEncoding instead of ErrorLoading.
    app.shell.file_menu.modal = None;
    let sjis_ass = dir.path().join("shift_jis_valid.ass");
    let mut sjis_bytes = b"[Script Info]\nScriptType: v4.00+\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:01.00,0:00:03.00,Default,,0,0,0,,".to_vec();
    sjis_bytes.extend_from_slice(b"\x82\xb1\x82\xf1\x82\xc9\x82\xbf\x82\xcd\x90\xa2\x8a\x45\n");
    std::fs::write(&sjis_ass, &sjis_bytes).expect("write sjis ass");
    open_subtitle_interactive(&mut app, &sjis_ass, None).expect("sjis prompts or opens");
    assert!(
        app.shell.dialogs.open == Some(ActiveDialog::ChooseEncoding)
            || app.current_path.as_deref() == Some(sjis_ass.as_path()),
        "valid Shift-JIS ASS must prompt ChooseEncoding or open cleanly, modal={:?}",
        app.shell.file_menu.modal
    );
}

fn synthetic_single_sub_mka() -> Vec<u8> {
    let mut tracks_payload = Vec::new();
    // Track 1: Audio (TrackType = 2)
    let mut audio_te = Vec::new();
    audio_te.extend_from_slice(&ebml_elem_test(&[0xD7], &[1]));
    audio_te.extend_from_slice(&ebml_elem_test(&[0x83], &[0x02]));
    audio_te.extend_from_slice(&ebml_elem_test(&[0x86], b"A_AAC"));
    tracks_payload.extend_from_slice(&ebml_elem_test(&[0xAE], &audio_te));

    // Track 2: Subtitle (TrackType = 17, UTF-8)
    let mut sub_te = Vec::new();
    sub_te.extend_from_slice(&ebml_elem_test(&[0xD7], &[2]));
    sub_te.extend_from_slice(&ebml_elem_test(&[0x83], &[0x11]));
    sub_te.extend_from_slice(&ebml_elem_test(&[0x86], b"S_TEXT/UTF8"));
    sub_te.extend_from_slice(&ebml_elem_test(&[0x53, 0x6E], b"English"));
    tracks_payload.extend_from_slice(&ebml_elem_test(&[0xAE], &sub_te));

    let tracks_elem = ebml_elem_test(&[0x16, 0x54, 0xAE, 0x6B], &tracks_payload);
    let mut simple_block = vec![0x82, 0x00, 0x00, 0x00]; // track 2, tc 0, flags 0
    simple_block.extend_from_slice(b"MKA auto imported line");
    let mut cluster_payload = Vec::new();
    cluster_payload.extend_from_slice(&ebml_elem_test(&[0xE7], &[0x00]));
    cluster_payload.extend_from_slice(&ebml_elem_test(&[0xA3], &simple_block));
    let cluster_elem = ebml_elem_test(&[0x1F, 0x43, 0xB6, 0x75], &cluster_payload);

    let mut seg_payload = Vec::new();
    seg_payload.extend_from_slice(&tracks_elem);
    seg_payload.extend_from_slice(&cluster_elem);
    let ebml_hdr = ebml_elem_test(
        &[0x1A, 0x45, 0xDF, 0xA3],
        &ebml_elem_test(&[0x42, 0x86], &[1]),
    );
    let seg = ebml_elem_test(&[0x18, 0x53, 0x80, 0x67], &seg_payload);
    let mut mka = Vec::new();
    mka.extend_from_slice(&ebml_hdr);
    mka.extend_from_slice(&seg);
    mka
}

#[test]
fn w7_single_sub_track_mka_with_audio_track_auto_imports_without_picker() {
    use app_core::file_menu::open_mkv_subtitles_or_auto_import;

    let mka = synthetic_single_sub_mka();

    let dir = tempdir().expect("tempdir");
    let mka_path = dir.path().join("audio_plus_1_sub.mka");
    std::fs::write(&mka_path, &mka).expect("write mka");

    let mut app = EditorApp::new_without_demo_media(ScriptFile::new_default());
    open_mkv_subtitles_or_auto_import(&mut app, &mka_path).expect("auto-import 1-sub mka");
    assert_eq!(app.shell.dialogs.open, None, "must not open MKV picker");
    assert!(
        app.shell
            .doc
            .script()
            .events()
            .any(|e| e.text().contains("MKA auto imported line")),
        "expected MKA subtitle line to be imported"
    );
}

#[test]
fn w7_open_with_charset_default_local_loads_windows1258_srt_and_utf8_bom_without_error() {
    use app_core::dialogs_extra_bridge::process_pending_extra_actions;
    use app_core::file_menu::open_subtitle_interactive;
    use ui_dialogs_extra::{ChooseEncodingAction, ChooseEncodingState};

    let dir = tempdir().expect("tempdir");
    let srt_path = dir.path().join("windows-1258.srt");
    // Raw Windows-1258 bytes for "Xin chào Việt Nam" (0xE0 = à, 0xEA = ê, 0xF2 = combining dot below).
    let cp1258_bytes =
        b"1\r\n00:00:01,000 --> 00:00:03,000\r\nXin ch\xE0o Vi\xEA\xF2t Nam\r\n".to_vec();
    std::fs::write(&srt_path, &cp1258_bytes).expect("write win1258 srt");

    let mut app = EditorApp::new_without_demo_media(ScriptFile::new_default());
    app.shell.choose_encoding =
        ChooseEncodingState::from_bytes(srt_path.clone(), cp1258_bytes, "windows-1258");
    assert_eq!(app.shell.choose_encoding.selected_encoding, "Local");

    // Simulate clicking OK / pressing Enter with default "Local" still selected.
    let ChooseEncodingAction::Confirm {
        path, decoded_text, ..
    } = app.shell.choose_encoding.confirm()
    else {
        panic!("expected ChooseEncodingAction::Confirm");
    };
    app.shell.pending_encoding_open = Some((path, decoded_text));
    process_pending_extra_actions(&mut app);

    assert!(
        app.shell.file_menu.modal.is_none(),
        "default Local encoding must not open ErrorLoading modal: {:?}",
        app.shell.file_menu.modal
    );
    assert_eq!(app.shell.doc.script().events().count(), 1);

    // Also verify open_subtitle_interactive(..., Some("Local")) on UTF-8 BOM SRT.
    let bom_srt = dir.path().join("utf8_bom.srt");
    let mut bom_bytes = vec![0xEF, 0xBB, 0xBF];
    bom_bytes.extend_from_slice("1\n00:00:02,000 --> 00:00:04,000\nXin chào!\n".as_bytes());
    std::fs::write(&bom_srt, &bom_bytes).expect("write bom srt");
    open_subtitle_interactive(&mut app, &bom_srt, Some("Local")).expect("open Local UTF-8 BOM");
    assert_eq!(
        app.shell.doc.script().events().next().expect("ev").text(),
        "Xin chào!"
    );
}

struct VideoFirstProvider {
    inner: app_core::media::DummyVideoProvider,
    pending_ready: bool,
}

impl VideoFirstProvider {
    fn new() -> Self {
        Self {
            inner: app_core::media::DummyVideoProvider::new(1920, 1080, 24_000, 120),
            pending_ready: true,
        }
    }
}

impl app_core::media::VideoProvider for VideoFirstProvider {
    fn width(&self) -> u32 {
        self.inner.width()
    }
    fn height(&self) -> u32 {
        self.inner.height()
    }
    fn frame_count(&self) -> u32 {
        self.inner.frame_count()
    }
    fn timecodes(&self) -> &keyframes::Timecodes {
        self.inner.timecodes()
    }
    fn keyframes(&self) -> &[u32] {
        self.inner.keyframes()
    }
    fn frame_rgba(&self, frame: u32) -> Option<&[u8]> {
        self.inner.frame_rgba(frame)
    }
    fn poll(&mut self, out: &mut Vec<app_core::media::MediaEvent>) {
        if self.pending_ready {
            self.pending_ready = false;
            out.push(app_core::media::MediaEvent::VideoReady(
                app_core::media::VideoMeta {
                    width: self.inner.width(),
                    height: self.inner.height(),
                    frame_count: self.inner.frame_count(),
                    timecodes: self.inner.timecodes().clone(),
                    keyframes: self.inner.keyframes().to_vec(),
                    sar: (1, 1),
                },
            ));
        }
    }
}

struct VideoFirstFactory;
impl app_core::media::MediaFactory for VideoFirstFactory {
    fn open_video(
        &mut self,
        _path: &Path,
        _ctx: &egui::Context,
        _ass_text: String,
    ) -> Result<Box<dyn app_core::media::VideoProvider>, String> {
        Ok(Box::new(VideoFirstProvider::new()))
    }

    fn open_audio(
        &mut self,
        _path: &Path,
        _ctx: &egui::Context,
    ) -> Result<Box<dyn app_core::media::AudioProvider>, String> {
        Ok(Box::new(app_core::media::WavAudioProvider::synthetic(
            1_000, 16_000,
        )))
    }
}

#[test]
fn w7_opening_video_before_subtitle_shows_one_line_clean_untitled_ass() {
    let dir = tempdir().expect("tempdir");
    let video_path = dir.path().join("video_first.mp4");
    std::fs::write(&video_path, b"dummy").expect("write dummy video");

    // 1. Fresh app created with `ScriptFile::new_default()` (0 rows), then opening a video first.
    let mut app = EditorApp::new_without_demo_media(ScriptFile::new_default());
    app.factory = Some(Box::new(VideoFirstFactory));
    let ctx = egui::Context::default();
    app.open_video(&video_path, &ctx).expect("open video first");

    // Immediately after open_video, Untitled.ass has 1 clean default row and active_row == Some(0).
    assert_eq!(app.shell.script_name, "Untitled.ass");
    assert!(app.current_path.is_none());
    assert_eq!(app.shell.doc.script().events().count(), 1);
    let ev = app.shell.doc.script().events().next().expect("row 1");
    assert_eq!(ev.start(), AssTime::ZERO);
    assert_eq!(ev.end(), AssTime::from_cs(500));
    assert_eq!(ev.style(), "Default");
    assert_eq!(ev.text(), "");
    assert_eq!(app.shell.doc.active_line(), Some(0));
    assert_eq!(app.shell.grid.model.active_row(), Some(0));
    assert!(!app.shell.doc.is_dirty());
    assert_eq!(app.shell.doc.undo_len(), 0);
    assert!(!app.shell.can_save_subtitles());

    // Driving frames through VideoReady -> on_video_attached (including YCbCr auto-apply) keeps it clean.
    let raw = egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::Vec2::new(1280.0, 800.0),
        )),
        ..Default::default()
    };
    let mut out = ctx.run_ui(raw, |ui| {
        egui::CentralPanel::default().show(ui, |ui| {
            app.show(ui, &TestZeroClock);
        });
    });
    out.textures_delta.clear();

    assert_eq!(app.shell.script_name, "Untitled.ass");
    assert_eq!(app.shell.doc.script().events().count(), 1);
    assert_eq!(app.shell.grid.model.active_row(), Some(0));
    assert_eq!(app.shell.editbox.active_line, Some(0));
    assert!(!app.shell.doc.is_dirty());
    assert_eq!(app.shell.doc.undo_len(), 0);
    assert!(!app.shell.can_save_subtitles());
    assert!(app.request_close());
    assert!(!app.close_prompt_open);

    // 2. EditorApp::default_untitled_script() matches new_script() directly at startup / New Window.
    let startup_app = EditorApp::new_without_demo_media(EditorApp::default_untitled_script());
    assert_eq!(startup_app.shell.script_name, "Untitled.ass");
    assert_eq!(startup_app.shell.doc.script().events().count(), 1);
    assert_eq!(startup_app.shell.grid.model.active_row(), Some(0));
    assert!(!startup_app.shell.doc.is_dirty());
    assert_eq!(startup_app.shell.doc.undo_len(), 0);
    assert!(!startup_app.shell.can_save_subtitles());
}

#[test]
fn w11_save_unmappable_encoding_returns_utf8_advice_in_en_and_vi() {
    let dir = tempdir().expect("tempdir");
    let mut script = ScriptFile::new_default();
    script
        .ensure_events_section_mut()
        .push_event(AssEvent::dialogue(
            AssTime::ZERO,
            AssTime::from_cs(200),
            "Tiếng Việt có dấu".to_owned(),
        ));
    let mut app = EditorApp::new_without_demo_media(script);
    let dest = dir.path().join("out_cp1252.ass");

    let err_en = save_subtitle_any_format(&mut app, &dest, "Windows-1252")
        .expect_err("Vietnamese text cannot encode cleanly in Windows-1252");
    let en_msg = err_en.to_string();
    assert!(
        en_msg.to_ascii_lowercase().contains("windows-1252") && en_msg.contains("UTF-8"),
        "expected EN unmappable encoding message advising UTF-8, got: {en_msg}"
    );
    assert!(!dest.exists(), "failed encode must not write partial file");

    app.shell.set_locale(i18n_catalog::Locale::Vi);
    let err_vi = save_subtitle_any_format(&mut app, &dest, "Windows-1252")
        .expect_err("Vietnamese text cannot encode cleanly in Windows-1252 in VI locale");
    let vi_msg = err_vi.to_string();
    assert!(
        vi_msg.to_ascii_lowercase().contains("windows-1252") && vi_msg.contains("UTF-8"),
        "expected VI unmappable encoding message advising UTF-8, got: {vi_msg}"
    );
}

#[test]
fn w11_fonts_collector_symlink_mode_uses_core_collector_and_surfaces_unused_styles() {
    use app_core::media::FontProvider;
    use std::path::PathBuf;
    use ui_dialogs_extra::FontsCollectorMode;

    struct DummyFontFileProvider(PathBuf);
    impl FontProvider for DummyFontFileProvider {
        fn has_font(&self, family: &str) -> bool {
            family.eq_ignore_ascii_case("UsedFont")
        }
        fn available_fonts(&self) -> Vec<String> {
            vec!["UsedFont".to_owned()]
        }
        fn font_file(&self, family: &str, _weight: u16, _italic: bool) -> Option<PathBuf> {
            if family.eq_ignore_ascii_case("UsedFont") {
                Some(self.0.clone())
            } else {
                None
            }
        }
    }

    let dir = tempdir().expect("tempdir");
    let src_font = dir.path().join("UsedFont-Regular.ttf");
    std::fs::write(&src_font, b"FAKE-TTF-DATA").expect("write dummy font");
    let out_dir = dir.path().join("linked_fonts");

    let script = ass_core::parse_ass(
        "[Script Info]\nScriptType: v4.00+\n\n[V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\nStyle: Default,UsedFont,20,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1\nStyle: OrphanStyle,UnusedFont,20,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:00.00,0:00:02.00,Default,,0,0,0,,Hello\n",
    )
    .value;
    let mut app = EditorApp::new_without_demo_media(script);
    app.fonts = Box::new(DummyFontFileProvider(src_font));
    app.shell.fonts_check.mode = FontsCollectorMode::SymlinkToFolder;
    app.shell.fonts_check.destination = out_dir.to_string_lossy().into_owned();
    app.shell.execute_command("tool/fonts_collector");

    let ctx = egui::Context::default();
    let raw = egui::RawInput::default();
    app.shell
        .pending_commands
        .push("file/fonts_collector/start".to_owned());
    let start = std::time::Instant::now();
    loop {
        let mut out = ctx.run_ui(raw.clone(), |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                app.show(ui, &TestZeroClock);
            });
        });
        out.textures_delta.clear();
        if !app.shell.fonts_check.running {
            break;
        }
        assert!(
            start.elapsed() < std::time::Duration::from_secs(5),
            "fonts collector timed out"
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
    }

    assert!(
        out_dir.join("UsedFont-Regular.ttf").exists(),
        "SymlinkToFolder via fonts::CollectorAction must materialize font file in destination"
    );
    assert!(
        app.shell
            .fonts_check
            .log_lines
            .iter()
            .any(|l| l.text.contains("OrphanStyle")),
        "unused style OrphanStyle should be surfaced in Fonts Collector log: {:?}",
        app.shell.fonts_check.log_lines
    );
}
