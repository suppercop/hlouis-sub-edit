#![forbid(unsafe_code)]

use app_core::EditorApp;
use app_core::dialogs_extra_bridge::{
    open_subtitle_with_charset_check, process_pending_extra_actions,
};
use app_core::media::{FileDialogs, PickKind};
use app_core::mkv_host::{
    cancel_mkv_jobs, poll_mkv_jobs, start_mkv_import_job, start_mkv_scan_job,
};
use ass_core::{AssEvent, AssTime, ScriptFile};
use autosave::{RecoveryCandidate, write_autosave_now};
use i18n_catalog::Locale;
use mkv_import::ImportError;
use mkv_subs::ebml::id;
use playback::Clock;
use recovery::fallback_recovery_dir;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};
use subtitle_formats::encode_text_strict;
use tempfile::tempdir;
use ui_dialogs::ActiveDialog;
use ui_dialogs_extra::ChooseEncodingAction;
use ui_shell::file_menu_state::FileModal;

struct TestZeroClock;
impl Clock for TestZeroClock {
    fn now_ns(&self) -> u64 {
        0
    }
}

struct MockPickFile(Option<PathBuf>);
impl FileDialogs for MockPickFile {
    fn pick_file(&mut self, _kind: PickKind) -> Option<PathBuf> {
        self.0.take()
    }

    fn pick_save(&mut self, _default_name: &str) -> Option<PathBuf> {
        None
    }
}

struct CleanupFile(PathBuf);
impl Drop for CleanupFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

fn new_app_in(dir: &Path) -> EditorApp {
    let mut app = EditorApp::new_without_demo_media(ScriptFile::new_default());
    app.shell.headless_no_rfd = true;
    app.autosave_cfg.autosave_dir = dir.join("autosave");
    app.autosave_cfg.backup_dir = dir.join("backup");
    app
}

fn pump_frame(app: &mut EditorApp, ctx: &egui::Context) {
    let mut out = ctx.run_ui(egui::RawInput::default(), |ui| {
        egui::CentralPanel::default().show(ui, |ui| {
            app.show(ui, &TestZeroClock);
        });
    });
    out.textures_delta.clear();
    app.media_post_show(ctx, &TestZeroClock);
}

fn trigger_choose_encoding(app: &mut EditorApp, ctx: &egui::Context, path: &Path) {
    app.file_dialogs = Some(Box::new(MockPickFile(Some(path.to_path_buf()))));
    app.shell
        .pending_commands
        .push("subtitle/open/charset".to_owned());
    app.media_post_show(ctx, &TestZeroClock);
}

fn wait_mkv_scan_done(app: &mut EditorApp) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline && app.shell.mkv_dialog.in_progress {
        poll_mkv_jobs(app);
        std::thread::sleep(Duration::from_millis(5));
    }
    poll_mkv_jobs(app);
    assert!(
        !app.shell.mkv_dialog.in_progress,
        "MKV scan worker did not finish within 5s"
    );
}

fn ebml_id(element_id: u32, out: &mut Vec<u8>) {
    if element_id <= 0xFF {
        out.push(u8::try_from(element_id).expect("<= 0xFF"));
    } else if element_id <= 0xFFFF {
        out.extend_from_slice(&u16::try_from(element_id).expect("<= 0xFFFF").to_be_bytes());
    } else if element_id <= 0x00FF_FFFF {
        out.extend_from_slice(&element_id.to_be_bytes()[1..]);
    } else {
        out.extend_from_slice(&element_id.to_be_bytes());
    }
}

fn ebml_vint(val: u64, out: &mut Vec<u8>) {
    if val < 0x7F {
        out.push(u8::try_from(val).expect("< 0x7F") | 0x80);
    } else if val < 0x3FFF {
        out.extend_from_slice(&(u16::try_from(val).expect("< 0x3FFF") | 0x4000).to_be_bytes());
    } else {
        let v = u32::try_from(val).expect("fits 4-byte") | 0x1000_0000;
        out.extend_from_slice(&v.to_be_bytes());
    }
}

fn ebml_elem(element_id: u32, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(8 + payload.len());
    ebml_id(element_id, &mut out);
    ebml_vint(payload.len() as u64, &mut out);
    out.extend_from_slice(payload);
    out
}

fn ebml_uint(element_id: u32, val: u64) -> Vec<u8> {
    let bytes = val.to_be_bytes();
    let first_nz = bytes.iter().position(|&b| b != 0).unwrap_or(7);
    ebml_elem(element_id, &bytes[first_nz..])
}

fn ebml_str(element_id: u32, s: &str) -> Vec<u8> {
    ebml_elem(element_id, s.as_bytes())
}

fn block_payload(track_num: u64, rel_ts: i16, data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(8 + data.len());
    ebml_vint(track_num, &mut out);
    out.extend_from_slice(&rel_ts.to_be_bytes());
    out.push(0);
    out.extend_from_slice(data);
    out
}

fn build_mixed_playres_mkv() -> Vec<u8> {
    let ass1 = b"[Script Info]\nScriptType: v4.00+\nPlayResX: 1920\nPlayResY: 1080\n\n\
                 [V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, \
                 OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, \
                 Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, \
                 MarginV, Encoding\nStyle: Default,Arial,48,&H00FFFFFF,&H000000FF,&H00000000,\
                 &H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1\n";
    let ass2 = b"[Script Info]\nScriptType: v4.00+\nPlayResX: 1280\nPlayResY: 720\n\n\
                 [V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, \
                 OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, \
                 Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, \
                 MarginV, Encoding\nStyle: Default,Arial,32,&H00FFFFFF,&H000000FF,&H00000000,\
                 &H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1\n";

    let mut tracks_body = Vec::new();
    let mut te1 = ebml_uint(id::TRACK_NUMBER, 1);
    te1.extend(ebml_uint(id::TRACK_TYPE, 17));
    te1.extend(ebml_uint(id::FLAG_DEFAULT, 1));
    te1.extend(ebml_str(id::CODEC_ID, "S_TEXT/ASS"));
    te1.extend(ebml_elem(id::CODEC_PRIVATE, ass1));
    tracks_body.extend(ebml_elem(id::TRACK_ENTRY, &te1));

    let mut te2 = ebml_uint(id::TRACK_NUMBER, 2);
    te2.extend(ebml_uint(id::TRACK_TYPE, 17));
    te2.extend(ebml_uint(id::FLAG_DEFAULT, 0));
    te2.extend(ebml_str(id::CODEC_ID, "S_TEXT/ASS"));
    te2.extend(ebml_elem(id::CODEC_PRIVATE, ass2));
    tracks_body.extend(ebml_elem(id::TRACK_ENTRY, &te2));

    let mut c_body = ebml_uint(id::CLUSTER_TIMESTAMP, 0);
    c_body.extend(ebml_elem(
        id::SIMPLE_BLOCK,
        &block_payload(1, 0, b"0,0,Default,,0,0,0,,Line 1080p"),
    ));
    c_body.extend(ebml_elem(
        id::SIMPLE_BLOCK,
        &block_payload(2, 0, b"0,0,Default,,0,0,0,,Line 720p"),
    ));

    let mut seg = ebml_elem(id::INFO, &ebml_uint(id::TIMESTAMP_SCALE, 1_000_000));
    seg.extend(ebml_elem(id::TRACKS, &tracks_body));
    seg.extend(ebml_elem(id::CLUSTER, &c_body));
    let mut mkv = ebml_elem(id::EBML, &ebml_str(0x4282, "matroska"));
    mkv.extend(ebml_elem(id::SEGMENT, &seg));
    mkv
}

fn build_video_only_mkv() -> Vec<u8> {
    let mut te = ebml_uint(id::TRACK_NUMBER, 1);
    te.extend(ebml_uint(id::TRACK_TYPE, 1));
    te.extend(ebml_str(id::CODEC_ID, "V_MPEG4/ISO/AVC"));
    let tracks_body = ebml_elem(id::TRACK_ENTRY, &te);

    let mut seg = ebml_elem(id::INFO, &ebml_uint(id::TIMESTAMP_SCALE, 1_000_000));
    seg.extend(ebml_elem(id::TRACKS, &tracks_body));
    let mut mkv = ebml_elem(id::EBML, &ebml_str(0x4282, "matroska"));
    mkv.extend(ebml_elem(id::SEGMENT, &seg));
    mkv
}

#[test]
fn core07_choose_encoding_rejects_directory_container_and_binary_without_modal() {
    let dir = tempdir().expect("tempdir");
    let ctx = egui::Context::default();

    // 1. Directory path rejected cleanly.
    let mut app_dir = new_app_in(dir.path());
    trigger_choose_encoding(&mut app_dir, &ctx, dir.path());
    assert_ne!(
        app_dir.shell.dialogs.open,
        Some(ActiveDialog::ChooseEncoding)
    );
    assert!(app_dir.shell.choose_encoding.raw_bytes.is_empty());

    // 2. MKV container rejected via bounded check without loading into ChooseEncoding.
    let mkv_path = dir.path().join("container.mkv");
    let mut big_mkv = build_video_only_mkv();
    big_mkv.resize(256 * 1024, 0xAA);
    fs::write(&mkv_path, big_mkv).expect("write mkv");
    let mut app_mkv = new_app_in(dir.path());
    trigger_choose_encoding(&mut app_mkv, &ctx, &mkv_path);
    assert_ne!(
        app_mkv.shell.dialogs.open,
        Some(ActiveDialog::ChooseEncoding),
        "Choose Encoding must reject .mkv container without popping modal"
    );
    assert!(app_mkv.shell.choose_encoding.raw_bytes.is_empty());

    // 3. Binary payload disguised with `.srt` extension or `.bin` rejected before modal.
    let bin_path = dir.path().join("blob.bin");
    fs::write(&bin_path, b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR\x00\x01").expect("write png bin");
    let mut app_bin = new_app_in(dir.path());
    trigger_choose_encoding(&mut app_bin, &ctx, &bin_path);
    assert_ne!(
        app_bin.shell.dialogs.open,
        Some(ActiveDialog::ChooseEncoding),
        "Choose Encoding must reject binary files before opening modal"
    );
    assert!(app_bin.shell.choose_encoding.raw_bytes.is_empty());
}

#[test]
fn core07_pending_encoding_open_rejects_stale_non_ass_file_change() {
    let dir = tempdir().expect("tempdir");
    let ctx = egui::Context::default();

    for (ext, original, modified) in [
        (
            "srt",
            "1\n00:00:01,000 --> 00:00:02,000\nORIGINAL PREVIEW\n",
            "1\n00:00:01,000 --> 00:00:02,000\nMODIFIED BEHIND DIALOG\n",
        ),
        (
            "vtt",
            "WEBVTT\n\n00:00:01.000 --> 00:00:02.000\nORIGINAL VTT\n",
            "WEBVTT\n\n00:00:01.000 --> 00:00:02.000\nMODIFIED VTT\n",
        ),
    ] {
        let path = dir.path().join(format!("preview.{ext}"));
        fs::write(&path, original).expect("write original");

        let mut app = new_app_in(dir.path());
        trigger_choose_encoding(&mut app, &ctx, &path);
        assert_eq!(app.shell.dialogs.open, Some(ActiveDialog::ChooseEncoding));

        // Mutate file on disk behind the Choose Encoding dialog.
        autosave::write_atomic(&path, modified.as_bytes()).expect("replace on disk");

        "UTF-8".clone_into(&mut app.shell.choose_encoding.selected_encoding);
        let ChooseEncodingAction::Confirm {
            path: confirmed_path,
            decoded_text,
            ..
        } = app.shell.choose_encoding.confirm()
        else {
            panic!("expected Confirm action for {ext}");
        };
        app.shell.pending_encoding_open = Some((confirmed_path, decoded_text));
        app.shell.dialogs.open = None;
        process_pending_extra_actions(&mut app);

        assert!(
            app.shell
                .doc
                .script()
                .events()
                .all(|ev| !ev.text().contains("MODIFIED")),
            "{ext}: stale modified disk contents must not load after preview changed"
        );
        assert!(
            matches!(
                app.shell.file_menu.modal,
                Some(FileModal::ErrorLoading { .. })
            ),
            "{ext}: must show ErrorLoading modal on stale preview stamp"
        );
    }
}

#[test]
fn g1_open_subtitle_with_charset_check_rejects_binary_without_choose_encoding() {
    let dir = tempdir().expect("tempdir");
    let payloads: &[(&str, &[u8])] = &[
        ("image.png", b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR\x00\x01"),
        ("archive.zip", b"PK\x03\x04\x14\x00\x00\x00\x08\x00binary"),
        ("prog.exe", b"MZ\x90\x00\x03\x00\x00\x00\x04\x00\xff\xff"),
        ("raw.bin", b"\x00\x01\x02\x03\xfe\xff\x99\xaa\xbb"),
        (
            "disguised.srt",
            b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR\x00\x00\x02\x00",
        ),
        ("disguised.vtt", b"\x00\x01\x02\x03WEBVTT\x00\x04\x05\x06"),
    ];
    for &(name, bytes) in payloads {
        let path = dir.path().join(name);
        fs::write(&path, bytes).expect("write binary payload");
        let mut app = new_app_in(dir.path());
        let res = open_subtitle_with_charset_check(&mut app, &path);
        assert!(res.is_err(), "{name}: binary file must return Err");
        assert_ne!(
            app.shell.dialogs.open,
            Some(ActiveDialog::ChooseEncoding),
            "{name}: binary file must never pop Choose Encoding"
        );
    }
}

#[test]
fn ass10_wide_utf16_and_utf32_work_across_all_seven_text_formats() {
    let dir = tempdir().expect("tempdir");
    let formats: &[(&str, &str, &str)] = &[
        (
            "ass",
            "[Script Info]\nScriptType: v4.00+\n[Events]\n\
             Dialogue: 0,0:00:01.00,0:00:03.00,Default,,0,0,0,,WideASS\n",
            "WideASS",
        ),
        (
            "ssa",
            "[Script Info]\nScriptType: v4.00\n[Events]\n\
             Format: Marked, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n\
             Dialogue: Marked=0,0:00:01.00,0:00:03.00,Default,,0000,0000,0000,,WideSSA\n",
            "WideSSA",
        ),
        (
            "srt",
            "1\n00:00:01,000 --> 00:00:03,000\nWideSRT\n",
            "WideSRT",
        ),
        ("sub", "{1}{1}25.000\n{25}{75}WideSUB\n", "WideSUB"),
        ("txt", "WideTXT\n", "WideTXT"),
        (
            "ttxt",
            "<TextStream version=\"1.1\">\n\
             <TextSample sampleTime=\"00:00:01.000\">WideTTXT</TextSample>\n\
             <TextSample sampleTime=\"00:00:03.000\"></TextSample>\n\
             </TextStream>\n",
            "WideTTXT",
        ),
        (
            "vtt",
            "WEBVTT\n\n00:00:01.000 --> 00:00:03.000\nWideVTT\n",
            "WideVTT",
        ),
    ];

    for &(ext, source, expected_text) in formats {
        for label in ["UTF-16LE", "UTF-16BE", "UTF-32LE", "UTF-32BE"] {
            for bom in [false, true] {
                let path = dir.path().join(format!("wide_{label}_{bom}.{ext}"));
                let bytes = encode_text_strict(source, label, bom).expect("encode wide");
                fs::write(&path, bytes).expect("write wide");
                let mut app = new_app_in(dir.path());
                let opened = open_subtitle_with_charset_check(&mut app, &path);
                assert!(
                    matches!(opened, Ok(true)),
                    "{ext} ({label}, bom={bom}) must open directly: {opened:?}"
                );
                assert_ne!(app.shell.dialogs.open, Some(ActiveDialog::ChooseEncoding));
                assert!(
                    app.shell
                        .doc
                        .script()
                        .events()
                        .any(|ev| ev.text().contains(expected_text)),
                    "{ext} ({label}, bom={bom}) missing expected dialogue {expected_text}"
                );
            }
        }
    }

    // Zero-event ASS and SSA in BOM-less UTF-32LE/BE and UTF-16LE/BE must also open directly.
    for (ext, zero_src, title) in [
        (
            "ass",
            "[Script Info]\nScriptType: v4.00+\nTitle: ZeroAss\n",
            "ZeroAss",
        ),
        (
            "ssa",
            "[Script Info]\nScriptType: v4.00\nTitle: ZeroSsa\n",
            "ZeroSsa",
        ),
    ] {
        for label in ["UTF-16LE", "UTF-16BE", "UTF-32LE", "UTF-32BE"] {
            let path = dir.path().join(format!("zero_{label}.{ext}"));
            let bytes = encode_text_strict(zero_src, label, false).expect("encode zero");
            fs::write(&path, bytes).expect("write zero");
            let mut app = new_app_in(dir.path());
            let opened = open_subtitle_with_charset_check(&mut app, &path);
            assert!(
                matches!(opened, Ok(true)),
                "zero-event {ext} ({label}) must open cleanly: {opened:?}"
            );
            assert_eq!(
                app.shell
                    .doc
                    .script()
                    .script_info()
                    .and_then(|info| info.get("Title")),
                Some(title)
            );
        }
    }
}

#[test]
fn file_new05_mkv_scan_failure_and_cancel_preserve_previous_source_and_zero_sub_errors() {
    let dir = tempdir().expect("tempdir");
    let prev_mkv = dir.path().join("previous.mkv");
    fs::write(&prev_mkv, build_mixed_playres_mkv()).expect("write prev mkv");

    // 1. Scan failure must preserve previous mkv_source_path immediately and after worker settles.
    let mut app = new_app_in(dir.path());
    app.mkv_source_path = Some(prev_mkv.clone());
    let bad_mkv = dir.path().join("broken.mkv");
    fs::write(&bad_mkv, b"not an mkv container").expect("write broken mkv");
    start_mkv_scan_job(&mut app, &bad_mkv);
    assert_eq!(
        app.mkv_source_path.as_deref(),
        Some(prev_mkv.as_path()),
        "start_mkv_scan_job must not clobber previous mkv_source_path before scan succeeds"
    );
    wait_mkv_scan_done(&mut app);
    assert_eq!(app.mkv_source_path.as_deref(), Some(prev_mkv.as_path()));
    assert!(matches!(
        app.shell.file_menu.modal,
        Some(FileModal::ErrorLoading { .. })
    ));

    // 2. Cancelled scan must also preserve previous mkv_source_path.
    let mut app_cancel = new_app_in(dir.path());
    app_cancel.mkv_source_path = Some(prev_mkv.clone());
    start_mkv_scan_job(&mut app_cancel, &prev_mkv);
    cancel_mkv_jobs(&mut app_cancel);
    poll_mkv_jobs(&mut app_cancel);
    assert_eq!(
        app_cancel.mkv_source_path.as_deref(),
        Some(prev_mkv.as_path())
    );

    // 3. Video-only MKV (0 subtitle tracks) closes picker and shows localized error.
    let video_only = dir.path().join("video_only.mkv");
    fs::write(&video_only, build_video_only_mkv()).expect("write video-only mkv");
    let mut app_empty = new_app_in(dir.path());
    app_empty.mkv_source_path = Some(prev_mkv.clone());
    start_mkv_scan_job(&mut app_empty, &video_only);
    wait_mkv_scan_done(&mut app_empty);
    assert_ne!(app_empty.shell.dialogs.open, Some(ActiveDialog::MkvImport));
    assert_eq!(
        app_empty.mkv_source_path.as_deref(),
        Some(prev_mkv.as_path())
    );
    assert!(matches!(
        app_empty.shell.file_menu.modal,
        Some(FileModal::ErrorLoading { .. })
    ));
}

#[test]
fn mkv_host_wires_mixed_playres_grids_and_localized_errors() {
    let dir = tempdir().expect("tempdir");
    let mixed_mkv = dir.path().join("mixed_playres.mkv");
    fs::write(&mixed_mkv, build_mixed_playres_mkv()).expect("write mixed mkv");

    let mut app = new_app_in(dir.path());
    start_mkv_scan_job(&mut app, &mixed_mkv);
    wait_mkv_scan_done(&mut app);
    assert_eq!(app.shell.dialogs.open, Some(ActiveDialog::MkvImport));

    // Select the second ASS track (`PlayRes 1280x720` vs track 1 `1920x1080`) without clicking OK.
    app.shell.mkv_dialog.picker.toggle_select(2);
    let conflict = app.shell.mkv_dialog.live_grid_conflict();
    assert!(
        matches!(conflict, Some(ImportError::IncompatibleAssGrid { .. })),
        "MkvImport dialog must detect mixed PlayRes via set_grids_from_tracks, got {conflict:?}"
    );

    // Localized empty-selection error (`err-mkv-no-tracks` exists in en.ftl and vi.ftl).
    app.shell.set_locale(Locale::Vi);
    app.shell.pending_mkv_import =
        Some((Vec::new(), mkv_import::MultiTrackMode::MergeSeparateStyles));
    let err = start_mkv_import_job(&mut app).expect_err("empty selection must fail");
    let expected_vi = app
        .shell
        .catalog
        .get("err-mkv-no-tracks")
        .expect("vi err-mkv-no-tracks");
    assert_eq!(err.to_string(), format!("MKV error: {expected_vi}"));
}

#[test]
fn rel01b_discard_allows_fallback_dir_protects_bare_temp_and_open_autosave_wires_fallback() {
    let dir = tempdir().expect("tempdir");
    let ctx = egui::Context::default();
    let pid = std::process::id();

    let fallback_dir = fallback_recovery_dir();
    fs::create_dir_all(&fallback_dir).expect("create fallback dir");
    let fb_written = write_autosave_now(
        &fallback_dir,
        &format!("w23_f4_fb_{pid}"),
        b"[Script Info]\nScriptType: v4.00+\n",
        5,
        None,
    )
    .expect("write fallback snapshot");
    let _fb_guard = CleanupFile(fb_written.clone());

    // Build a validly named snapshot in bare `%TEMP%` (outside primary and fallback subdirs).
    let staging = dir.path().join("staging");
    let staged = write_autosave_now(
        &staging,
        &format!("w23_f4_bare_temp_{pid}"),
        b"[Script Info]\nScriptType: v4.00+\n",
        5,
        None,
    )
    .expect("write staging snapshot");
    let bare_temp_name = staged.file_name().expect("file name").to_owned();
    let bare_temp_path = std::env::temp_dir().join(bare_temp_name);
    fs::copy(&staged, &bare_temp_path).expect("copy to bare temp");
    let _temp_guard = CleanupFile(bare_temp_path.clone());

    let mut app = new_app_in(dir.path());
    app.recovery_candidates = vec![
        RecoveryCandidate {
            path: fb_written.clone(),
            modified: SystemTime::now(),
        },
        RecoveryCandidate {
            path: bare_temp_path.clone(),
            modified: SystemTime::now(),
        },
    ];
    app.execute_command("dialog/recovery/discard")
        .expect("run discard command");

    assert!(
        !fb_written.exists(),
        "fallback recovery snapshot in hlouis-sub-edit-recovery must be discardable"
    );
    assert!(
        bare_temp_path.exists(),
        "file in bare %TEMP% outside allowed recovery dirs must never be deleted"
    );

    // ActiveDialog::OpenAutosave must wire `fallback_recovery_dir()` via `open_for_dirs`.
    app.shell
        .file_menu
        .open_autosave
        .open_for_dir(app.autosave_cfg.autosave_dir.clone());
    app.shell.dialogs.open = Some(ActiveDialog::OpenAutosave);
    pump_frame(&mut app, &ctx);
    assert_eq!(
        app.shell.file_menu.open_autosave.fallback_dir.as_deref(),
        Some(fallback_dir.as_path()),
        "OpenAutosave dialog must wire fallback_recovery_dir()"
    );
}

#[test]
fn file_new01_fonts_check_flushes_pending_editbox_text_and_time_before_scan() {
    let dir = tempdir().expect("tempdir");
    let ctx = egui::Context::default();

    let mut script = ScriptFile::new_default();
    script
        .ensure_events_section_mut()
        .push_event(AssEvent::dialogue(
            AssTime::from_cs(100),
            AssTime::from_cs(300),
            "Original line".to_owned(),
        ));
    let mut app = EditorApp::new_without_demo_media(script);
    app.shell.headless_no_rfd = true;
    app.autosave_cfg.autosave_dir = dir.path().join("autosave");
    app.autosave_cfg.backup_dir = dir.path().join("backup");

    app.shell
        .doc
        .amend_text(0, "typing", r"{\fnUncommittedF4Font}Updated")
        .expect("amend text");
    assert_eq!(
        app.shell.doc.amended_text_line(),
        Some((0, r"{\fnUncommittedF4Font}Updated"))
    );

    // Simulate opening Fonts Collector directly via shell menu/toolbar command.
    app.shell.execute_command("tool/fonts_collector");
    assert_eq!(app.shell.dialogs.open, Some(ActiveDialog::FontsCheck));
    pump_frame(&mut app, &ctx);

    assert_eq!(
        app.shell.doc.amended_text_line(),
        None,
        "opening FontsCheck must flush pending EditBox text amendment"
    );
    assert_eq!(
        app.shell
            .doc
            .script()
            .events()
            .next()
            .expect("line 0")
            .text(),
        r"{\fnUncommittedF4Font}Updated"
    );
}
