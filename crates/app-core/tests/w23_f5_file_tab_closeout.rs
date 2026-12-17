//! RED/GREEN regression suite for W23 Subagent F5 File-tab host closeout items:
//! `FILE-NEW-02`, `ASS-10`, `FILE-NEW-03`, `FILE-NEW-04`, `FILE-NEW-06`, `edit/revert`,
//! `CORE-04` (all 3 variants), `CORE-08`, `CORE-16`, `CORE-09`, `Item D`,
//! `ERROR_SHARING_VIOLATION`, and localized recovery error reporting.

use app_core::EditorApp;
use app_core::file_menu::{
    open_subtitle_any_format, open_subtitle_interactive, save_as_interactive,
    save_subtitle_any_format_for,
};
use app_core::media::{DummyVideoProvider, FileDialogs, PickKind};
use ass_core::{AssEvent, AssTime, ScriptFile};
use i18n_catalog::Locale;
use playback::Clock;
use second_sub::{EditTarget, SecondSubMode, VideoSubTarget};
use settings::AppSettings;
use std::collections::VecDeque;
use std::fs;
use std::path::{Path, PathBuf};
use tempfile::tempdir;
use ui_dialogs::ActiveDialog;
use ui_shell::file_menu_state::FileModal;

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
    fn with_saves(paths: impl IntoIterator<Item = PathBuf>) -> Self {
        Self {
            open_paths: VecDeque::new(),
            save_paths: paths.into_iter().collect(),
        }
    }
}

impl FileDialogs for MockDialogs {
    fn pick_file(&mut self, _kind: PickKind) -> Option<PathBuf> {
        self.open_paths.pop_front()
    }

    fn pick_save(&mut self, _suggested_name: &str) -> Option<PathBuf> {
        self.save_paths.pop_front()
    }
}

fn pump_frame(app: &mut EditorApp) {
    let ctx = egui::Context::default();
    let mut out = ctx.run_ui(
        egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::Vec2::new(1280.0, 800.0),
            )),
            ..Default::default()
        },
        |ui| app.show(ui, &ZeroClock),
    );
    out.textures_delta.clear();
}

const SIMPLE_ASS: &str = concat!(
    "[Script Info]\n",
    "ScriptType: v4.00+\n\n",
    "[V4+ Styles]\n",
    "Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, ",
    "BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, ",
    "BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\n",
    "Style: Default,Arial,48,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,",
    "0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1\n\n",
    "[Events]\n",
    "Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n",
    "Dialogue: 0,0:00:01.00,0:00:03.00,Default,,0,0,0,,LineBefore\n",
);

fn encode_utf32(text: &str, little_endian: bool) -> Vec<u8> {
    let mut out = Vec::with_capacity(text.len() * 4);
    for ch in text.chars() {
        let cp = ch as u32;
        if little_endian {
            out.extend_from_slice(&cp.to_le_bytes());
        } else {
            out.extend_from_slice(&cp.to_be_bytes());
        }
    }
    out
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

fn new_app_with_isolated_autosave(root: &Path) -> EditorApp {
    let mut app = EditorApp::new_without_demo_media(EditorApp::default_untitled_script());
    app.autosave_cfg.autosave_dir = root.join("autosave");
    app.autosave_cfg.backup_dir = root.join("backup");
    app
}

#[test]
fn file_new_02_rejects_directories_and_binary_txt_before_unsaved_prompt() {
    let dir = tempdir().expect("tempdir");
    let sub_dir = dir.path().join("dropped_folder");
    fs::create_dir(&sub_dir).expect("mkdir");
    let evil_txt = dir.path().join("renamed_png.txt");
    let png_payload = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR\x00\x00\x00\x01binary\x00data";
    fs::write(&evil_txt, png_payload).expect("write binary txt");

    let mut app = new_app_with_isolated_autosave(dir.path());
    app.shell
        .doc
        .amend_text(0, "edit", "Unsaved User Work")
        .expect("amend");
    app.shell.doc.flush_amend().expect("flush");

    // 1. Direct directory open returns localized directory error, never raw OS error 5.
    let dir_err = app
        .open_file(&sub_dir)
        .expect_err("directory open must return Err");
    let localized_dir = app
        .shell
        .catalog
        .get("err-open-directory-as-subtitle")
        .expect("catalog key");
    assert!(
        dir_err.to_string().contains(localized_dir),
        "expected localized directory error `{localized_dir}`, got `{dir_err}`"
    );
    assert!(
        !dir_err.to_string().contains("os error 5"),
        "must not leak raw OS error 5: {dir_err}"
    );

    // 2. Binary file renamed to `.txt` is rejected in both interactive and non-interactive paths.
    assert!(open_subtitle_any_format(&mut app, &evil_txt, None).is_err());
    assert_eq!(
        app.shell.doc.effective_event_text(0),
        Some("Unsaved User Work")
    );
    assert!(open_subtitle_interactive(&mut app, &evil_txt, None).is_err());
    assert!(
        !matches!(
            app.shell.file_menu.modal,
            Some(FileModal::TxtImportOptions { .. })
        ),
        "binary .txt must fail before opening TxtImportOptions"
    );

    // 3. Drag-drop of directory or binary-only subtitle onto dirty doc rejects BEFORE prompt.
    for invalid_drop in [sub_dir, evil_txt] {
        app.notice = None;
        app.shell.dialogs.open = None;
        app.shell.file_menu.pending_unsaved_action = None;
        app.shell.dropped_files = vec![invalid_drop.clone()];
        pump_frame(&mut app);
        assert_ne!(
            app.shell.dialogs.open,
            Some(ActiveDialog::UnsavedChangesPrompt),
            "invalid drop `{}` must not open UnsavedChangesPrompt",
            invalid_drop.display()
        );
        assert!(
            app.shell.file_menu.pending_unsaved_action.is_none(),
            "invalid drop `{}` must not queue pending_unsaved_action",
            invalid_drop.display()
        );
        assert!(
            app.notice.is_some(),
            "invalid drop `{}` must report an error notice",
            invalid_drop.display()
        );
    }
}

#[test]
fn ass_10_accepts_zero_event_bomless_utf32_ass_and_ssa() {
    let dir = tempdir().expect("tempdir");
    let ass_zero = concat!(
        "[Script Info]\nScriptType: v4.00+\nTitle: Utf32AssZero\n\n[Events]\n",
        "Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n",
    );
    let ssa_zero = concat!(
        "[Script Info]\nScriptType: v4.00\nTitle: Utf32SsaZero\n\n[Events]\n",
        "Format: Marked, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n",
    );

    let le_ass = dir.path().join("zero_le.ass");
    let be_ssa = dir.path().join("zero_be.ssa");
    fs::write(&le_ass, encode_utf32(ass_zero, true)).expect("write utf32le ass");
    fs::write(&be_ssa, encode_utf32(ssa_zero, false)).expect("write utf32be ssa");

    let mut little_app = new_app_with_isolated_autosave(dir.path());
    open_subtitle_any_format(&mut little_app, &le_ass, None)
        .expect("open zero-event BOM-less UTF-32LE ASS");
    assert_eq!(little_app.current_path.as_deref(), Some(le_ass.as_path()));
    assert_eq!(
        little_app
            .shell
            .doc
            .script()
            .script_info()
            .and_then(|s| s.get("Title")),
        Some("Utf32AssZero")
    );

    let mut big_app = new_app_with_isolated_autosave(dir.path());
    open_subtitle_any_format(&mut big_app, &be_ssa, None)
        .expect("open zero-event BOM-less UTF-32BE SSA");
    assert_eq!(
        big_app
            .shell
            .doc
            .script()
            .script_info()
            .and_then(|s| s.get("Title")),
        Some("Utf32SsaZero")
    );
}

#[test]
fn file_new_03_save_command_saves_dirty_peer_when_active_target_is_clean() {
    let dir = tempdir().expect("tempdir");
    let main_path = dir.path().join("main.ass");
    let sec_path = dir.path().join("sec.ass");
    fs::write(&main_path, SIMPLE_ASS).expect("write main");
    fs::write(&sec_path, SIMPLE_ASS).expect("write second");

    // Case 1: Target = Main (clean), Second = dirty -> Ctrl+S / subtitle/save saves Second.
    let mut app = new_app_with_isolated_autosave(dir.path());
    app.open_file(&main_path).expect("open main");
    app.open_second_subtitle(&sec_path).expect("open second");
    app.set_second_subtitle_mode(SecondSubMode::Editable);
    app.set_second_subtitle_edit_target(EditTarget::Main);
    app.second_sub
        .as_mut()
        .expect("sec")
        .doc
        .amend_text(0, "edit", "DirtySecondSavedByCtrlS")
        .expect("amend second");
    pump_frame(&mut app);
    assert!(app.shell.can_save_subtitles());

    app.execute_command("subtitle/save").expect("save");
    assert!(
        !app.second_sub.as_ref().expect("sec").doc.is_dirty(),
        "dirty Second must be saved when active Main is clean"
    );
    assert!(
        fs::read_to_string(&sec_path)
            .expect("read sec")
            .contains("DirtySecondSavedByCtrlS")
    );

    // Case 2: Target = Second (clean), Main = dirty -> Ctrl+S / subtitle/save saves Main.
    app.set_second_subtitle_edit_target(EditTarget::Second);
    app.shell
        .doc
        .amend_text(0, "edit", "DirtyMainSavedByCtrlS")
        .expect("amend main");
    pump_frame(&mut app);
    assert!(app.shell.can_save_subtitles());

    app.execute_command("subtitle/save").expect("save");
    assert!(
        !app.shell.doc.is_dirty(),
        "dirty Main must be saved when active Second is clean"
    );
    assert!(
        fs::read_to_string(&main_path)
            .expect("read main")
            .contains("DirtyMainSavedByCtrlS")
    );
}

#[test]
fn file_new_04_drag_drop_defers_aux_keyframes_and_timecodes_until_unsaved_confirmed() {
    let dir = tempdir().expect("tempdir");
    let current_ass = dir.path().join("current.ass");
    let next_ass = dir.path().join("next.ass");
    let kf_path = dir.path().join("clip.keyframes.txt");
    let tc_path = dir.path().join("clip.timecodes.txt");
    fs::write(&current_ass, SIMPLE_ASS).expect("write current");
    fs::write(&next_ass, SIMPLE_ASS).expect("write next");
    fs::write(&kf_path, "# keyframe format v1\nfps 25\n0\n48\n96\n").expect("write kf");
    fs::write(&tc_path, "# timestamp format v2\n0\n40\n80\n").expect("write tc");

    let mut app = new_app_with_isolated_autosave(dir.path());
    app.open_file(&current_ass).expect("open current");
    app.shell
        .doc
        .amend_text(0, "edit", "UnsavedLine")
        .expect("amend");
    app.shell.doc.flush_amend().expect("flush");

    app.shell.dropped_files = vec![next_ass.clone(), kf_path.clone(), tc_path.clone()];
    pump_frame(&mut app);

    assert_eq!(
        app.shell.dialogs.open,
        Some(ActiveDialog::UnsavedChangesPrompt)
    );
    assert!(
        app.shell.loaded_keyframes.is_empty(),
        "dropped keyframes must NOT mutate dirty document before UnsavedChangesPrompt confirmation"
    );
    assert!(
        app.shell.loaded_timecodes.is_none(),
        "dropped timecodes must NOT mutate dirty document before UnsavedChangesPrompt confirmation"
    );
    assert!(app.shell.keyframes_path.is_none());
    assert!(app.shell.timecodes_path.is_none());
}

#[test]
fn file_new_06_second_and_non_ass_save_as_never_pollute_main_recent_files() {
    let dir = tempdir().expect("tempdir");
    let mut app = new_app_with_isolated_autosave(dir.path());
    app.shell
        .doc
        .amend_text(0, "edit", "MainLine")
        .expect("amend");
    app.shell.doc.flush_amend().expect("flush");

    let main_stl = dir.path().join("exported.stl");
    save_subtitle_any_format_for(&mut app, &main_stl, "UTF-8", false, None).expect("save stl");
    let main_srt = dir.path().join("exported.srt");
    save_subtitle_any_format_for(&mut app, &main_srt, "UTF-8", false, None).expect("save srt");

    let mut sec_script = ScriptFile::new_default();
    sec_script
        .ensure_events_section_mut()
        .push_event(AssEvent::dialogue(
            AssTime::ZERO,
            AssTime::from_cs(200),
            "SecondLine",
        ));
    app.open_second_subtitle_script(sec_script, None, second_sub::SecondSubFormat::Ass);
    app.set_second_subtitle_mode(SecondSubMode::Editable);

    let sec_ass_1 = dir.path().join("second_one.ass");
    let sec_ass_2 = dir.path().join("second_two.ass");
    let sec_ass_3 = dir.path().join("second_three.ass");
    let sec_srt = dir.path().join("second_export.srt");

    save_subtitle_any_format_for(&mut app, &sec_ass_1, "UTF-8", true, None).expect("sec utf8 ass");
    save_subtitle_any_format_for(&mut app, &sec_ass_2, "Shift_JIS", true, None)
        .expect("sec sjis ass");
    save_subtitle_any_format_for(&mut app, &sec_srt, "UTF-8", true, None).expect("sec srt");
    app.file_dialogs = Some(Box::new(MockDialogs::with_saves([sec_ass_3])));
    assert!(save_as_interactive(&mut app, true).expect("sec interactive ass"));

    assert!(
        app.shell.file_menu.recent_files.is_empty(),
        "Second subtitle and non-ASS saves must never pollute Main recent_files: {:?}",
        app.shell.file_menu.recent_files
    );
}

#[test]
fn edit_revert_reloads_only_main_preserving_dirty_second_and_targets() {
    let dir = tempdir().expect("tempdir");
    let main_path = dir.path().join("main.ass");
    let sec_path = dir.path().join("second.ass");
    fs::write(&main_path, SIMPLE_ASS).expect("write main");
    fs::write(&sec_path, SIMPLE_ASS).expect("write sec");

    let mut app = new_app_with_isolated_autosave(dir.path());
    app.open_file(&main_path).expect("open main");
    app.shell
        .doc
        .amend_text(0, "edit", "MainDirtyBeforeRevert")
        .expect("amend main");
    app.shell.doc.flush_amend().expect("flush main");

    app.open_second_subtitle(&sec_path).expect("open sec");
    app.set_second_subtitle_mode(SecondSubMode::Editable);
    app.set_second_subtitle_edit_target(EditTarget::Second);
    app.set_second_subtitle_video_target(VideoSubTarget::Second);
    app.second_sub
        .as_mut()
        .expect("sec")
        .doc
        .amend_text(0, "edit", "SecondDirtyPreserved")
        .expect("amend sec");

    app.execute_command("edit/revert").expect("revert main");

    assert!(!app.shell.doc.is_dirty(), "Main must be clean after revert");
    assert_eq!(app.shell.doc.effective_event_text(0), Some("LineBefore"));

    let sec = app
        .second_sub
        .as_ref()
        .expect("edit/revert must keep open Second subtitle");
    assert!(sec.doc.is_dirty(), "dirty Second must remain dirty");
    assert_eq!(
        sec.doc.effective_event_text(0),
        Some("SecondDirtyPreserved")
    );
    assert_eq!(sec.edit_target, EditTarget::Second);
    assert_eq!(sec.video_target, VideoSubTarget::Second);
    assert_eq!(app.shell.editbox.target_doc_slot, 1);
}

#[test]
fn core_04_all_three_save_as_variants_rebase_relative_sidecar_links() {
    let dir = tempdir().expect("tempdir");
    let dir_a = dir.path().join("ep_a");
    let media_a = dir_a.join("media");
    let dir_b_nested = dir.path().join("ep_b").join("nested");
    fs::create_dir_all(&media_a).expect("mkdir a");
    fs::create_dir_all(&dir_b_nested).expect("mkdir b");
    fs::write(media_a.join("ep01.mkv"), b"vid").expect("vid");
    fs::write(media_a.join("ep01.wav"), b"aud").expect("aud");
    fs::write(media_a.join("kf.txt"), "# keyframe format v1\nfps 25\n0\n").expect("kf");

    let ass_with_links = "\
[Script Info]\n\
ScriptType: v4.00+\n\
\n\
[Aegisub Project Garbage]\n\
Video File: media/ep01.mkv\n\
Audio File: media/ep01.wav\n\
Keyframes File: media/kf.txt\n\
Custom-Key: keep-me\n\
\n\
[Events]\n\
Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n\
Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,Line\n";

    // Variant (a): Save As to another folder with `!save_ui_state_in_script`.
    let src_a = dir_a.join("orig.ass");
    fs::write(&src_a, ass_with_links).expect("write src_a");
    let mut app_a = new_app_with_isolated_autosave(dir.path());
    app_a.shell.settings.general.save_ui_state_in_script = false;
    app_a.open_file(&src_a).expect("open a");
    let dest_a = dir_b_nested.join("no_ui_state.ass");
    app_a.save_as(&dest_a).expect("save_as a");
    let out_a = fs::read_to_string(&dest_a)
        .expect("read out_a")
        .replace('\\', "/");
    assert!(
        out_a.contains("../../ep_a/media/ep01.mkv")
            && out_a.contains("../../ep_a/media/ep01.wav")
            && out_a.contains("../../ep_a/media/kf.txt"),
        "Variant (a) must rebase sidecar links even when !save_ui_state_in_script:\n{out_a}"
    );
    assert!(out_a.contains("Custom-Key: keep-me"), "{out_a}");

    // Variant (b): Second subtitle ASS Save As into another folder.
    let sec_src = dir_a.join("second.ass");
    fs::write(&sec_src, ass_with_links).expect("write sec_src");
    let mut app_b = new_app_with_isolated_autosave(dir.path());
    app_b.open_second_subtitle(&sec_src).expect("open sec");
    app_b.set_second_subtitle_mode(SecondSubMode::Editable);
    let dest_b = dir_b_nested.join("second_moved.ass");
    app_b.save_second_subtitle_as(&dest_b).expect("save_as sec");
    let out_b = fs::read_to_string(&dest_b)
        .expect("read out_b")
        .replace('\\', "/");
    assert!(
        out_b.contains("../../ep_a/media/ep01.mkv") && out_b.contains("../../ep_a/media/kf.txt"),
        "Variant (b) Second ASS Save As must rebase sidecar links:\n{out_b}"
    );

    // Variant (c): Recovered.ass (`current_path == None`) Save As using origin directory.
    let mut app_c = new_app_with_isolated_autosave(dir.path());
    fs::create_dir_all(&app_c.autosave_cfg.autosave_dir).expect("mkdir autosave");
    let stem = autosave::namespaced_doc_stem(Some(&src_a), "orig");
    let snap = app_c
        .autosave_cfg
        .autosave_dir
        .join(format!("{stem}.AUTOSAVE.1700000000000-0001.ass"));
    fs::write(&snap, ass_with_links).expect("write snap");
    app_c.shell.record_recent_file(src_a);
    fs::write(
        app_c.autosave_cfg.autosave_dir.join(".hlouis_session.lock"),
        "pid=99999999\nts=0000000000001\n",
    )
    .expect("write stale sentinel");
    assert!(app_c.begin_session_sentinel());
    assert_eq!(app_c.check_crash_recovery(), 1);
    app_c.recover_candidate(0).expect("recover");
    assert!(app_c.current_path.is_none());

    let dest_c = dir_b_nested.join("recovered_saved.ass");
    app_c.save_as(&dest_c).expect("save_as recovered");
    let out_c = fs::read_to_string(&dest_c)
        .expect("read out_c")
        .replace('\\', "/");
    assert!(
        out_c.contains("../../ep_a/media/ep01.mkv") && out_c.contains("../../ep_a/media/kf.txt"),
        "Variant (c) Recovered.ass Save As must rebase sidecar links from origin dir:\n{out_c}"
    );
}

#[test]
fn core_08_second_sub_from_video_prefers_active_video_and_prompts_picker_on_multitrack() {
    let dir = tempdir().expect("tempdir");
    let stale_mkv = dir.path().join("stale_single.mkv");
    let active_mkv = dir.path().join("active_multi.mkv");
    fs::write(&stale_mkv, build_multi_track_mkv(1, 1)).expect("write stale");
    fs::write(&active_mkv, build_multi_track_mkv(2, 1)).expect("write multi");

    let mut app = new_app_with_isolated_autosave(dir.path());
    app.mkv_source_path = Some(stale_mkv);
    app.attach_video_provider(
        Box::new(DummyVideoProvider::new(640, 360, 24, 1)),
        Some(active_mkv),
    );

    app.execute_command("subtitle/second/open_video")
        .expect("open_video");

    assert!(
        app.second_sub.is_none(),
        "multi-track MKV must open track picker instead of silently picking track #1"
    );
    assert_eq!(app.shell.dialogs.open, Some(ActiveDialog::MkvImport));
    assert_eq!(app.shell.mkv_dialog.picker.rows().len(), 2);

    for row in app.shell.mkv_dialog.picker.rows_mut() {
        row.selected = row.track_number == 2;
    }
    app.shell.mkv_dialog.focused_track = Some(2);
    app.execute_command("mkv/import").expect("import track 2");

    let sec = app.second_sub.as_ref().expect("second sub loaded");
    let lines: Vec<&str> = sec.doc.script().events().map(AssEvent::text).collect();
    assert_eq!(lines, vec!["Track2 Line1"]);
    assert_eq!(app.shell.dialogs.open, None);
}

#[test]
fn core_16_second_non_ass_srt_and_ssa_close_shows_non_ass_warning_like_vtt() {
    let dir = tempdir().expect("tempdir");
    let srt_path = dir.path().join("second.srt");
    let ssa_path = dir.path().join("second.ssa");
    let srt_src = "1\n00:00:01,000 --> 00:00:02,500\nBefore\n\n";
    let ssa_src = concat!(
        "[Script Info]\n",
        "ScriptType: v4.00\n\n",
        "[V4 Styles]\n",
        "Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, TertiaryColour, ",
        "BackColour, Bold, Italic, BorderStyle, Outline, Shadow, Alignment, ",
        "MarginL, MarginR, MarginV, AlphaLevel, Encoding\n",
        "Style: Default,Arial,48,16777215,255,0,0,0,0,1,2,2,2,10,10,10,0,1\n\n",
        "[Events]\n",
        "Format: Marked, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n",
        "Dialogue: Marked=0,0:00:01.00,0:00:02.50,Default,NTP,0,0,0,!Effect,Before\n",
    );
    fs::write(&srt_path, srt_src).expect("write srt");
    fs::write(&ssa_path, ssa_src).expect("write ssa");

    for (path, orig) in [(&srt_path, srt_src), (&ssa_path, ssa_src)] {
        let mut app = new_app_with_isolated_autosave(dir.path());
        app.open_second_subtitle(path).expect("open second");
        app.set_second_subtitle_mode(SecondSubMode::Editable);
        app.second_sub
            .as_mut()
            .expect("sec")
            .doc
            .amend_text(0, "edit", "After")
            .expect("amend");
        app.shell.file_menu.suppress_non_ass_save_notice = false;
        app.shell.settings.general.save_on_close = true;

        assert!(
            !app.request_close(),
            "save_on_close for {} must pause for non-ASS confirmation",
            path.display()
        );
        assert!(
            matches!(
                app.shell.file_menu.modal,
                Some(FileModal::NonAssSaveNotice(_))
            ),
            "expected NonAssSaveNotice for {}",
            path.display()
        );
        assert_eq!(fs::read_to_string(path).expect("disk unchanged"), orig);
    }
}

#[test]
fn core_09_failed_new_window_settings_write_still_retries_on_exit() {
    let dir = tempdir().expect("tempdir");
    let settings_path = dir.path().join("settings.json");
    let initial = AppSettings::default();
    fs::write(
        &settings_path,
        serde_json::to_string(&initial).expect("serialize initial"),
    )
    .expect("seed settings");

    let mut app = new_app_with_isolated_autosave(dir.path());
    app.apply_preloaded_settings(&settings_path, initial);
    app.shell.set_locale(Locale::Vi);

    // Simulate New Window snapshot capture where background `merge_settings_file` fails
    // (we do NOT call `merge_settings_file` after preparing the snapshot).
    let (_p, _base, _live) = app.prepare_new_window_settings_snapshot();

    // Exit flush MUST still detect pending settings changes and persist `vi_VN`.
    app.flush_ui_state_save();

    let raw = fs::read_to_string(&settings_path).expect("read settings after exit");
    let reloaded = AppSettings::load_json(&raw).expect("parse settings");
    assert_eq!(
        reloaded.general.language, "vi_VN",
        "Exit flush must still write Vi settings after failed New Window settings write"
    );
}

#[test]
fn item_d_startup_cleanup_removes_dead_pid_temps_and_preserves_live_pid_temps() {
    let dir = tempdir().expect("tempdir");
    let mut app = new_app_with_isolated_autosave(dir.path());
    let autosaves = app.autosave_cfg.autosave_dir.clone();
    fs::create_dir_all(&autosaves).expect("mkdir");

    let dead_tmp = autosaves.join(".doc.AUTOSAVE.1700000000000-0001.ass.tmp-999999999-1");
    let dead_zip_tmp = autosaves.join(".fonts_zip.999999999.1.tmp");
    let live_tmp = autosaves.join(format!(
        ".live.AUTOSAVE.1700000000000-0001.ass.tmp-{}-1",
        std::process::id()
    ));
    fs::write(&dead_tmp, b"orphan").expect("write dead tmp");
    fs::write(&dead_zip_tmp, b"zip").expect("write dead zip");
    fs::write(&live_tmp, b"live").expect("write live tmp");

    let _ = app.begin_session_sentinel();

    assert!(
        !dead_tmp.exists(),
        "dead-PID .tmp-* must be removed on startup"
    );
    assert!(
        !dead_zip_tmp.exists(),
        "dead-PID .fonts_zip.*.tmp must be removed on startup"
    );
    assert!(live_tmp.exists(), "live-PID .tmp-* must stay protected");
}

#[cfg(windows)]
#[test]
fn error_sharing_violation_reports_dedicated_localized_in_use_message() {
    use std::os::windows::fs::OpenOptionsExt as _;

    let dir = tempdir().expect("tempdir");
    let locked_path = dir.path().join("locked_by_other.ass");
    let _holder = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .share_mode(0)
        .open(&locked_path)
        .expect("hold exclusive share_mode(0)");

    let mut app = new_app_with_isolated_autosave(dir.path());
    app.shell.set_locale(Locale::Vi);
    app.shell
        .doc
        .amend_text(0, "edit", "LockedEdit")
        .expect("amend");
    app.shell.doc.flush_amend().expect("flush");

    let err = app
        .save_as(&locked_path)
        .expect_err("exclusive lock must fail Save As");
    let msg = err.to_string();
    let in_use_vi = app
        .shell
        .catalog
        .get("err-save-file-in-use")
        .expect("err-save-file-in-use key in vi.ftl");
    let prefix = in_use_vi.split('{').next().unwrap_or(in_use_vi).trim();
    assert!(
        msg.contains(prefix),
        "sharing violation must use `err-save-file-in-use` (`{prefix}`), got `{msg}`"
    );
    assert!(
        !msg.contains("chỉ đọc"),
        "sharing violation must NOT be misreported as read-only: `{msg}`"
    );
}

#[test]
fn recovery_scan_errors_use_localized_vi_catalog() {
    let dir = tempdir().expect("tempdir");
    let blocked_dir = dir.path().join("blocked_autosave_dir");
    fs::write(&blocked_dir, b"file blocker").expect("write file blocker");

    let mut app = new_app_with_isolated_autosave(dir.path());
    app.autosave_cfg.autosave_dir = blocked_dir;
    app.shell.set_locale(Locale::Vi);

    assert_eq!(app.check_crash_recovery(), 0);
    let notice = app.notice.as_deref().expect("expected error notice");
    let expected_prefix = app
        .shell
        .catalog
        .get("err-recovery-scan-failed")
        .expect("err-recovery-scan-failed in vi.ftl")
        .split('{')
        .next()
        .unwrap_or("")
        .trim();
    assert!(
        !expected_prefix.is_empty() && notice.contains(expected_prefix),
        "expected localized VI recovery error `{expected_prefix}`, got `{notice}`"
    );
}
