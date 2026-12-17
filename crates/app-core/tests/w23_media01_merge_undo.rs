//! MEDIA-01: an explicit track merge is one reversible document edit.

#![forbid(unsafe_code)]

use app_core::EditorApp;
use ass_core::{EditCommand, ScriptFile, serialize_ass};
use document::CommitType;
use mkv_import::MultiTrackMode;
use std::{fs, path::Path};
use tempfile::tempdir;

const HEADER: &str = concat!(
    "[Script Info]\nScriptType: v4.00+\nTitle: Original test script\n",
    "PlayResX: 1920\nPlayResY: 1080\n",
    "[V4+ Styles]\n",
    "Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\n",
    "Style: G5Style,Arial,48,&H00FFFFFF,&H0000FFFF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,0,2,10,10,10,1\n",
    "[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n",
);

fn elem(id: &[u8], payload: &[u8]) -> Vec<u8> {
    assert!(payload.len() < 0x3fff);
    let len = u16::try_from(payload.len()).expect("two-byte VINT") | 0x4000;
    [id, &len.to_be_bytes(), payload].concat()
}

fn track(number: u8, codec: &[u8], codec_private: &[u8]) -> Vec<u8> {
    let mut body = [
        elem(&[0xD7], &[number]),
        elem(&[0x83], &[0x11]),
        elem(&[0x86], codec),
    ]
    .concat();
    if !codec_private.is_empty() {
        body.extend(elem(&[0x63, 0xA2], codec_private));
    }
    elem(&[0xAE], &body)
}

fn block(number: u8, offset_ms: u16, duration_ms: u16, text: &[u8]) -> Vec<u8> {
    let data = [&[0x80 | number][..], &offset_ms.to_be_bytes(), &[0], text].concat();
    let group = [
        elem(&[0xA1], &data),
        elem(&[0x9B], &duration_ms.to_be_bytes()),
    ]
    .concat();
    elem(&[0xA0], &group)
}

fn synthetic_mkv(track_two: Option<(&[u8], &[u8], &[u8])>) -> Vec<u8> {
    let ebml = elem(&[0x1A, 0x45, 0xDF, 0xA3], &elem(&[0x42, 0x82], b"matroska"));
    let info = elem(
        &[0x15, 0x49, 0xA9, 0x66],
        &elem(&[0x2A, 0xD7, 0xB1], &[0x0F, 0x42, 0x40]),
    );
    let mut tracks = track(1, b"S_TEXT/UTF8", b"");
    let mut cluster = [
        elem(&[0xE7], &1000u16.to_be_bytes()),
        block(1, 250, 2250, "Tiếng Việt SRT".as_bytes()),
    ]
    .concat();
    if let Some((codec, codec_private, payload)) = track_two {
        tracks.extend(track(2, codec, codec_private));
        cluster.extend(block(2, 3150, 2050, payload));
    }
    let segment = [
        info,
        elem(&[0x16, 0x54, 0xAE, 0x6B], &tracks),
        elem(&[0x1F, 0x43, 0xB6, 0x75], &cluster),
    ]
    .concat();
    [ebml, elem(&[0x18, 0x53, 0x80, 0x67], &segment)].concat()
}

fn mixed_ass_srt() -> Vec<u8> {
    synthetic_mkv(Some((
        b"S_TEXT/ASS",
        HEADER.as_bytes(),
        "0,0,G5Style,,0,0,0,,{\\pos(540,340)}Tiếng Việt ASS".as_bytes(),
    )))
}

fn source_script() -> Vec<u8> {
    [
        HEADER,
        "Dialogue: 0,0:00:00.00,0:00:01.00,G5Style,,0,0,0,,Before merge\n",
        "[Fonts]\nfontname: synthetic.ttf\n!!!!\n",
        "[Graphics]\nfilename: synthetic.png\n####\n",
    ]
    .concat()
    .into_bytes()
}

fn isolated_app(dir: &Path) -> EditorApp {
    let mut app = EditorApp::new_without_demo_media(ScriptFile::new_default());
    app.autosave_cfg.autosave_dir = dir.join("autosave");
    app
}

fn select_both(app: &mut EditorApp) {
    app.shell.mkv_dialog.multi_mode = MultiTrackMode::MergeSeparateStyles;
    let picker = &mut app.shell.mkv_dialog.picker;
    for track in [1, 2] {
        if !picker.is_selected(track) {
            assert!(picker.toggle_select(track), "track {track} is selectable");
        }
    }
}

#[test]
fn media01_mixed_merge_round_trips_the_dirty_document_and_previous_undo() {
    let tmp = tempdir().expect("isolated tempdir");
    let source = tmp.path().join("prior.ass");
    let mkv = tmp.path().join("mixed.mkv");
    let original_disk = source_script();
    fs::write(&source, &original_disk).expect("fake source");
    fs::write(&mkv, mixed_ass_srt()).expect("fake MKV");

    let mut app = isolated_app(tmp.path());
    app.open_file(&source).expect("open clean prior ASS");
    let clean = serialize_ass(app.shell.doc.script());
    app.shell
        .doc
        .commit(
            "prior edit",
            EditCommand::ModifyEventText {
                index: 0,
                before: "Before merge".to_owned(),
                after: "Edited before merge".to_owned(),
            },
            CommitType::TEXT,
        )
        .expect("preexisting edit");
    let before = serialize_ass(app.shell.doc.script());
    let before_title = app.shell.window_title();
    assert!(app.shell.doc.is_dirty());
    assert_eq!(
        app.open_mkv_subtitles(&mkv).expect("scan selected video"),
        2
    );
    select_both(&mut app);
    assert_eq!(app.import_selected_mkv_tracks().expect("merge tracks"), 2);
    let merged = serialize_ass(app.shell.doc.script());
    for required in [
        "PlayResX: 1920",
        "Track2_G5Style",
        "\\pos(540,340)",
        "Tiếng Việt SRT",
        "Tiếng Việt ASS",
    ] {
        assert!(merged.contains(required), "missing {required}");
    }
    assert!(
        app.shell.doc.can_undo(),
        "explicit MKV merge must create an undo step"
    );
    assert_eq!(
        app.shell.doc.undo_len(),
        2,
        "the earlier edit remains behind the merge"
    );
    assert!(
        app.shell.doc.is_dirty(),
        "the merged result has not been saved"
    );
    assert_eq!(
        app.current_path, None,
        "Save must ask for a new destination"
    );
    let merged_title = app.shell.window_title();

    app.execute_command("edit/undo").expect("undo merge");
    assert_eq!(serialize_ass(app.shell.doc.script()), before);
    assert_eq!(app.current_path.as_deref(), Some(source.as_path()));
    assert_eq!(app.shell.doc.path(), Some(source.as_path()));
    assert!(app.shell.doc.is_dirty(), "the older unsaved edit is back");
    assert_eq!(app.shell.window_title(), before_title);
    assert!(app.shell.doc.can_redo());

    app.execute_command("edit/undo").expect("undo older edit");
    assert_eq!(serialize_ass(app.shell.doc.script()), clean);
    assert!(!app.shell.doc.is_dirty());
    app.execute_command("edit/redo").expect("redo older edit");
    assert_eq!(serialize_ass(app.shell.doc.script()), before);
    app.execute_command("edit/redo").expect("redo merge");
    assert_eq!(serialize_ass(app.shell.doc.script()), merged);
    assert_eq!(app.current_path, None);
    assert!(app.shell.doc.is_dirty());
    assert_eq!(app.shell.window_title(), merged_title);
    assert_eq!(fs::read(&source).expect("previous file"), original_disk);
}

#[test]
fn media01_file_open_single_track_still_starts_a_clean_document_without_undo() {
    let tmp = tempdir().expect("isolated tempdir");
    let source = tmp.path().join("prior.ass");
    let mkv = tmp.path().join("single.mkv");
    fs::write(&source, source_script()).expect("fake source");
    fs::write(&mkv, synthetic_mkv(None)).expect("fake single track MKV");

    let mut app = isolated_app(tmp.path());
    app.open_file(&source).expect("open prior ASS");
    assert!(!app.shell.doc.is_dirty());
    app.open_file(&mkv)
        .expect("ordinary single-track File Open");
    assert_eq!(app.shell.doc.script().events().count(), 1);
    assert!(!app.shell.doc.can_undo());
    assert!(!app.shell.doc.is_dirty());
    assert_eq!(app.current_path, None);
    assert_eq!(app.shell.script_name, "single.ass");
}

#[test]
fn media01_async_file_picker_merge_restores_the_clean_ttxt_destination() {
    let tmp = tempdir().expect("isolated tempdir");
    let source = tmp.path().join("original.ttxt");
    let mkv = tmp.path().join("webvtt-and-srt.mkv");
    fs::write(
        &source,
        concat!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?><TextStream version=\"1.1\">",
            "<TextSample sampleTime=\"00:00:01.000\" text=\"Original timed text\"/>",
            "<TextSample sampleTime=\"00:00:02.000\" text=\"\"/></TextStream>"
        ),
    )
    .expect("fake TTXT");
    fs::write(
        &mkv,
        synthetic_mkv(Some((b"S_TEXT/WEBVTT", b"", b"<i>VTT imported</i>"))),
    )
    .expect("fake MKV");
    let mut app = isolated_app(tmp.path());
    app.open_file(&source).expect("open clean TTXT");
    let original = serialize_ass(app.shell.doc.script());
    assert!(original.contains("Original timed text"));
    assert!(!app.shell.doc.is_dirty());
    let original_path = app.current_path.clone();
    let original_backing = app.shell.doc.path().map(Path::to_path_buf);
    let original_encoding = app.shell.doc.encoding().to_owned();
    let original_bom = app.shell.doc.has_bom();
    let original_undo_steps = app.shell.doc.undo_len();
    let title = app.shell.window_title();

    app.open_file(&mkv)
        .expect("ordinary File Open displays the multi-track picker");
    select_both(&mut app);
    app_core::mkv_host::start_mkv_import_job(&mut app).expect("start import worker");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while app.shell.mkv_dialog.in_progress {
        app_core::mkv_host::poll_mkv_jobs(&mut app);
        assert!(
            std::time::Instant::now() < deadline,
            "import worker did not finish"
        );
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    let merged = serialize_ass(app.shell.doc.script());
    assert!(merged.contains("Tiếng Việt SRT"));
    assert!(merged.contains("VTT imported"));
    assert!(app.shell.doc.can_undo(), "async merge must be undoable");
    assert_eq!(app.shell.doc.undo_len(), 1);
    assert!(app.shell.doc.is_dirty());
    assert_eq!(
        app.current_path, None,
        "the merged result needs an explicit Save As"
    );
    let merged_title = app.shell.window_title();

    app.execute_command("edit/undo").expect("undo async merge");
    assert_eq!(serialize_ass(app.shell.doc.script()), original);
    assert_eq!(app.current_path, original_path);
    assert_eq!(app.shell.doc.path(), original_backing.as_deref());
    assert_eq!(app.shell.doc.encoding(), original_encoding);
    assert_eq!(app.shell.doc.has_bom(), original_bom);
    assert_eq!(app.shell.doc.undo_len(), original_undo_steps);
    assert!(!app.shell.doc.is_dirty());
    assert_eq!(app.shell.window_title(), title);

    app.execute_command("edit/redo").expect("redo async merge");
    assert_eq!(serialize_ass(app.shell.doc.script()), merged);
    assert_eq!(app.current_path, None);
    assert_eq!(app.shell.window_title(), merged_title);
    assert_eq!(app.shell.doc.undo_len(), 1);
    assert!(app.shell.doc.is_dirty());
}

#[test]
fn media01_merge_into_an_empty_untitled_document_restores_the_empty_baseline() {
    let tmp = tempdir().expect("isolated tempdir");
    let mkv = tmp.path().join("mixed.mkv");
    fs::write(&mkv, mixed_ass_srt()).expect("fake MKV");
    let mut app = isolated_app(tmp.path());
    let old_title = app.shell.window_title();
    let empty = serialize_ass(app.shell.doc.script());
    assert_eq!(app.shell.doc.script().events().count(), 0);

    app.open_mkv_subtitles(&mkv).expect("open track picker");
    select_both(&mut app);
    app.import_selected_mkv_tracks().expect("merge into empty");
    assert!(
        app.shell.doc.can_undo(),
        "a merge into an empty document still gets one edit"
    );
    assert_eq!(app.shell.doc.undo_len(), 1);
    app.execute_command("edit/undo").expect("undo");
    assert_eq!(serialize_ass(app.shell.doc.script()), empty);
    assert_eq!(app.shell.window_title(), old_title);
    assert_eq!(app.current_path, None);
    assert!(!app.shell.doc.is_dirty());
}

#[test]
fn media01_saved_import_and_dirty_second_keep_independent_backings_and_history() {
    let tmp = tempdir().expect("isolated tempdir");
    let main_path = tmp.path().join("prior.ass");
    let second_path = tmp.path().join("second.ass");
    let save_path = tmp.path().join("new-crash-safe-destination.ass");
    let mkv = tmp.path().join("mixed.mkv");
    let source_bytes = source_script();
    fs::write(&main_path, &source_bytes).expect("fake Main");
    fs::write(&second_path, &source_bytes).expect("fake Second");
    fs::write(&mkv, mixed_ass_srt()).expect("fake MKV");
    let mut app = isolated_app(tmp.path());
    app.open_file(&main_path).expect("open Main");
    app.open_second_subtitle(&second_path).expect("open Second");
    app.set_second_subtitle_mode(second_sub::SecondSubMode::Editable);
    let sec = app.second_sub.as_mut().expect("editable Second");
    sec.doc
        .commit(
            "Second edit",
            EditCommand::ModifyEventText {
                index: 0,
                before: "Before merge".to_owned(),
                after: "Independent Second edit".to_owned(),
            },
            CommitType::TEXT,
        )
        .expect("commit Second edit");
    let second_before = serialize_ass(sec.doc.script());
    let second_doc_id = sec.doc.instance_id();
    let old_main = serialize_ass(app.shell.doc.script());

    app.open_mkv_subtitles(&mkv).expect("open picker");
    select_both(&mut app);
    app.import_selected_mkv_tracks().expect("merge only Main");
    assert_eq!(
        app.current_path, None,
        "merge may never write over the old Main"
    );
    assert!(app.shell.doc.is_dirty());
    app.save_as(&save_path).expect("explicit destination");
    let saved_title = app.shell.window_title();
    let saved_script = serialize_ass(app.shell.doc.script());
    assert!(!app.shell.doc.is_dirty());

    for (command, expected_path, expected_contents) in [
        ("edit/undo", &main_path, &old_main),
        ("edit/redo", &save_path, &saved_script),
    ] {
        app.execute_command(command).expect("step Main history");
        assert_eq!(app.current_path.as_deref(), Some(expected_path.as_path()));
        assert_eq!(app.shell.doc.path(), Some(expected_path.as_path()));
        assert_eq!(&serialize_ass(app.shell.doc.script()), expected_contents);
        assert!(!app.shell.doc.is_dirty());
        let sec = app.second_sub.as_ref().expect("Second is still installed");
        assert_eq!(sec.doc.instance_id(), second_doc_id);
        assert_eq!(serialize_ass(sec.doc.script()), second_before);
        assert!(sec.doc.is_dirty());
        assert_eq!(sec.doc.undo_len(), 1);
        assert_eq!(sec.path.as_deref(), Some(second_path.as_path()));
    }
    assert_eq!(app.shell.window_title(), saved_title);
    for path in [&main_path, &second_path] {
        assert_eq!(fs::read(path).expect("untouched sources"), source_bytes);
    }
}

struct TestClock;
impl playback::Clock for TestClock {
    fn now_ns(&self) -> u64 {
        1_000_000_000
    }
}

struct OpenOnce(Option<std::path::PathBuf>);
impl app_core::media::FileDialogs for OpenOnce {
    fn pick_file(&mut self, _kind: app_core::media::PickKind) -> Option<std::path::PathBuf> {
        self.0.take()
    }

    fn pick_save(&mut self, _name: &str) -> Option<std::path::PathBuf> {
        None
    }
}

fn frame(app: &mut EditorApp, ctx: &egui::Context) {
    let mut out = ctx.run_ui(
        egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1280.0, 800.0),
            )),
            ..Default::default()
        },
        |ui| app.show(ui, &TestClock),
    );
    out.textures_delta.clear();
}

#[test]
fn media01_file_menu_and_drop_of_standalone_ass_or_srt_still_replace_the_document() {
    let tmp = tempdir().expect("isolated tempdir");
    let prior = tmp.path().join("prior.ass");
    let ass = tmp.path().join("ordinary-ass.ass");
    let srt = tmp.path().join("ordinary-srt.srt");
    fs::write(&prior, source_script()).expect("fake old script");
    let ass_text = String::from_utf8(source_script()).expect("synthetic ASS is UTF-8");
    fs::write(
        &ass,
        ass_text.replace("Before merge", "Opened standalone ASS"),
    )
    .expect("fake ASS");
    fs::write(
        &srt,
        "1\n00:00:01,000 --> 00:00:02,000\nOpened standalone SRT\n",
    )
    .expect("fake SRT");

    for (candidate, text) in [
        (&ass, "Opened standalone ASS"),
        (&srt, "Opened standalone SRT"),
    ] {
        // The standalone Open dispatcher is the baseline: unlike ASS, a converted subtitle
        // may deliberately have no writable backing path. Neither menu nor drop may merge it.
        let mut baseline = isolated_app(tmp.path());
        baseline
            .open_file(candidate)
            .expect("ordinary standalone open");
        let expected_path = baseline.current_path.clone();
        let expected_backing = baseline.shell.doc.path().map(Path::to_path_buf);
        let expected_title = baseline.shell.window_title();
        let expected_bytes = serialize_ass(baseline.shell.doc.script());
        drop(baseline);
        for drop in [false, true] {
            let mut app = isolated_app(tmp.path());
            app.open_file(&prior).expect("open prior document");
            let before_id = app.shell.doc.instance_id();
            let ctx = egui::Context::default();
            if drop {
                app.shell.dropped_files.push(candidate.clone());
            } else {
                app.file_dialogs = Some(Box::new(OpenOnce(Some(candidate.clone()))));
                app.execute_command("subtitle/open")
                    .expect("queue File > Open");
            }
            frame(&mut app, &ctx);
            frame(&mut app, &ctx);
            assert_eq!(
                app.shell.doc.script().events().next().expect("line").text(),
                text
            );
            assert_ne!(app.shell.doc.instance_id(), before_id);
            assert_eq!(serialize_ass(app.shell.doc.script()), expected_bytes);
            assert_eq!(app.current_path, expected_path);
            assert_eq!(app.shell.doc.path(), expected_backing.as_deref());
            assert_eq!(app.shell.window_title(), expected_title);
            assert!(!app.shell.doc.can_undo());
            assert!(!app.shell.doc.is_dirty());
            app.execute_command("edit/undo").expect("nothing to undo");
            assert_eq!(serialize_ass(app.shell.doc.script()), expected_bytes);
            assert_eq!(app.current_path, expected_path);
            assert_eq!(app.shell.window_title(), expected_title);
        }
    }
}

#[test]
fn media01_dropped_matroska_subtitle_container_only_edits_after_explicit_merge() {
    let tmp = tempdir().expect("isolated tempdir");
    let source = tmp.path().join("prior.ass");
    // .mks is a subtitle-container drop; .mkv is instead handled as opening video.
    let container = tmp.path().join("dropped.mks");
    fs::write(&source, source_script()).expect("fake old script");
    fs::write(&container, mixed_ass_srt()).expect("fake subtitle container");
    let mut app = isolated_app(tmp.path());
    app.open_file(&source).expect("prior destination");
    let original = serialize_ass(app.shell.doc.script());
    let ctx = egui::Context::default();
    app.shell.dropped_files.push(container);
    frame(&mut app, &ctx);
    let scan_deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while app.shell.mkv_dialog.in_progress {
        assert!(
            std::time::Instant::now() < scan_deadline,
            "dropped MKV scan worker did not finish"
        );
        std::thread::sleep(std::time::Duration::from_millis(1));
        frame(&mut app, &ctx);
    }
    assert_eq!(
        app.shell.dialogs.open,
        Some(ui_dialogs::ActiveDialog::MkvImport)
    );
    assert_eq!(serialize_ass(app.shell.doc.script()), original);
    assert!(!app.shell.doc.can_undo());

    select_both(&mut app);
    app_core::mkv_host::start_mkv_import_job(&mut app).expect("explicit merge after drop");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while app.shell.mkv_dialog.in_progress {
        app_core::mkv_host::poll_mkv_jobs(&mut app);
        assert!(
            std::time::Instant::now() < deadline,
            "import worker did not finish"
        );
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    assert_eq!(app.shell.doc.undo_len(), 1);
    assert!(serialize_ass(app.shell.doc.script()).contains("Tiếng Việt ASS"));
    app.execute_command("edit/undo")
        .expect("undo explicitly merged drop");
    assert_eq!(serialize_ass(app.shell.doc.script()), original);
    assert_eq!(app.current_path.as_deref(), Some(source.as_path()));
    assert!(!app.shell.doc.is_dirty());
}

fn dirty_fixture_track(doc: &mut document::DocumentController, after: &str) {
    doc.commit(
        "synthetic pending work",
        EditCommand::ModifyEventText {
            index: 0,
            before: "Before merge".to_owned(),
            after: after.to_owned(),
        },
        CommitType::TEXT,
    )
    .expect("dirty fake subtitle document");
}

fn fixture_for_video_menu(root: &Path, main_dirty: bool, second_dirty: bool) -> EditorApp {
    let main_path = root.join("main.ass");
    let second_path = root.join("second.ass");
    let source = source_script();
    fs::write(&main_path, &source).expect("fake Main");
    fs::write(&second_path, &source).expect("fake Second");
    let mut app = isolated_app(root);
    app.autosave_cfg.backup_dir = root.join("backup");
    app.open_file(&main_path).expect("load fake Main");
    app.open_second_subtitle(&second_path)
        .expect("load fake Second");
    app.set_second_subtitle_mode(second_sub::SecondSubMode::Editable);
    if main_dirty {
        dirty_fixture_track(&mut app.shell.doc, "Unsaved Main");
    }
    if second_dirty {
        dirty_fixture_track(
            &mut app.second_sub.as_mut().expect("active Second").doc,
            "Unsaved Second",
        );
    }
    frame(&mut app, &egui::Context::default());
    app
}

#[derive(Debug, PartialEq, Eq)]
struct FileVideoDocState {
    script: String,
    path: Option<std::path::PathBuf>,
    instance: u64,
    dirty: bool,
    undo: usize,
}

impl FileVideoDocState {
    fn capture(doc: &document::DocumentController, path: Option<&Path>) -> Self {
        Self {
            script: serialize_ass(doc.script()),
            path: path.map(Path::to_path_buf),
            instance: doc.instance_id(),
            dirty: doc.is_dirty(),
            undo: doc.undo_len(),
        }
    }

    fn main(app: &EditorApp) -> Self {
        Self::capture(&app.shell.doc, app.current_path.as_deref())
    }

    fn second(app: &EditorApp) -> Self {
        let sec = app.second_sub.as_ref().expect("Second was cleared");
        Self::capture(&sec.doc, sec.path.as_deref())
    }

    fn assert_same_content_and_history(&self, prior: &Self) {
        assert_eq!(self.script, prior.script);
        assert_eq!(self.path, prior.path);
        assert_eq!(self.dirty, prior.dirty);
        assert_eq!(self.undo, prior.undo);
        assert_ne!(
            self.instance, prior.instance,
            "revived stale document identity"
        );
    }
}

fn start_file_open_subtitles_from_video(
    app: &mut EditorApp,
    ctx: &egui::Context,
    source: Option<std::path::PathBuf>,
) {
    app.file_dialogs = Some(Box::new(OpenOnce(source)));
    // This is the actual File menu dispatch, not a direct MKV host call.
    app.shell.execute_command("subtitle/open/video");
    assert_ne!(
        app.shell.dialogs.open,
        Some(ui_dialogs::ActiveDialog::UnsavedChangesPrompt),
        "must identify the operation before presenting an unsaved-changes prompt"
    );
    frame(app, ctx);
}

fn settle_file_video(app: &mut EditorApp, ctx: &egui::Context) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while app.shell.mkv_dialog.in_progress {
        assert!(std::time::Instant::now() < deadline, "MKV worker timed out");
        std::thread::sleep(std::time::Duration::from_millis(1));
        frame(app, ctx);
    }
}

fn choose_file_video_tracks(
    app: &mut EditorApp,
    ctx: &egui::Context,
    tracks: Vec<u64>,
    mode: MultiTrackMode,
) {
    assert_eq!(
        app.shell.dialogs.open,
        Some(ui_dialogs::ActiveDialog::MkvImport),
        "initial scan must present the real track chooser"
    );
    // Same queued intent and dialog transition as MkvImportAction::ImportSelected.
    app.shell.pending_mkv_import = Some((tracks, mode));
    app.shell.pending_commands.push("mkv/import".to_owned());
    app.shell.dialogs.open = None;
    frame(app, ctx);
    settle_file_video(app, ctx);
}

fn cancel_file_video_prompt(app: &mut EditorApp, ctx: &egui::Context) {
    let mut out = ctx.run_ui(
        egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1280.0, 800.0),
            )),
            events: vec![egui::Event::Key {
                key: egui::Key::Escape,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }],
            ..Default::default()
        },
        |ui| app.show(ui, &TestClock),
    );
    out.textures_delta.clear();
    frame(app, ctx);
}

#[test]
fn media01_video_menu_merges_with_independently_dirty_second_or_main() {
    for (main_dirty, second_dirty) in [(false, true), (true, false), (true, true)] {
        let dir = tempdir().expect("fake case directory");
        let source = dir.path().join("mixed.mkv");
        fs::write(&source, mixed_ass_srt()).expect("fake two-track MKV");
        let mut app = fixture_for_video_menu(dir.path(), main_dirty, second_dirty);
        let ctx = egui::Context::default();
        let main = FileVideoDocState::main(&app);
        let second = FileVideoDocState::second(&app);

        start_file_open_subtitles_from_video(&mut app, &ctx, Some(source));
        settle_file_video(&mut app, &ctx);
        choose_file_video_tracks(
            &mut app,
            &ctx,
            vec![1, 2],
            MultiTrackMode::MergeSeparateStyles,
        );
        assert_ne!(
            app.shell.dialogs.open,
            Some(ui_dialogs::ActiveDialog::UnsavedChangesPrompt)
        );
        assert!(serialize_ass(app.shell.doc.script()).contains(r"\pos(540,340)"));
        let merged = FileVideoDocState::main(&app);
        assert_eq!(merged.undo, main.undo + 1);
        assert_eq!(FileVideoDocState::second(&app), second);
        app.execute_command("edit/undo")
            .expect("undo explicit Main merge");
        FileVideoDocState::main(&app).assert_same_content_and_history(&main);
        assert_eq!(FileVideoDocState::second(&app), second);
        app.execute_command("edit/redo")
            .expect("redo explicit Main merge");
        FileVideoDocState::main(&app).assert_same_content_and_history(&merged);
        assert_eq!(FileVideoDocState::second(&app), second);
        assert_eq!(
            fs::read(dir.path().join("second.ass")).expect("original Second bytes"),
            source_script(),
            "a Main merge must not save Second"
        );
    }
}

#[test]
fn media01_video_menu_cancel_preserves_documents_at_source_picker_and_track_picker() {
    let dir = tempdir().expect("fake case directory");
    let source = dir.path().join("mixed.mkv");
    fs::write(&source, mixed_ass_srt()).expect("fake two-track MKV");
    let mut app = fixture_for_video_menu(dir.path(), true, true);
    let ctx = egui::Context::default();
    let main = FileVideoDocState::main(&app);
    let second = FileVideoDocState::second(&app);

    start_file_open_subtitles_from_video(&mut app, &ctx, None);
    assert_eq!(app.shell.dialogs.open, None, "native file picker canceled");
    assert_eq!(FileVideoDocState::main(&app), main);
    assert_eq!(FileVideoDocState::second(&app), second);

    start_file_open_subtitles_from_video(&mut app, &ctx, Some(source));
    settle_file_video(&mut app, &ctx);
    assert_eq!(
        app.shell.dialogs.open,
        Some(ui_dialogs::ActiveDialog::MkvImport)
    );
    cancel_file_video_prompt(&mut app, &ctx);
    assert_eq!(app.shell.dialogs.open, None, "track chooser canceled");
    assert_eq!(FileVideoDocState::main(&app), main);
    assert_eq!(FileVideoDocState::second(&app), second);
}

#[test]
fn media01_video_menu_selected_or_automatic_replacement_guards_dirty_main() {
    for automatic in [false, true] {
        let dir = tempdir().expect("fake case directory");
        let source = dir.path().join("replace.mkv");
        let input = if automatic {
            synthetic_mkv(None)
        } else {
            mixed_ass_srt()
        };
        fs::write(&source, input).expect("fake MKV");
        let mut app = fixture_for_video_menu(dir.path(), true, true);
        let ctx = egui::Context::default();
        let main = FileVideoDocState::main(&app);
        let second = FileVideoDocState::second(&app);

        start_file_open_subtitles_from_video(&mut app, &ctx, Some(source));
        settle_file_video(&mut app, &ctx);
        if !automatic {
            choose_file_video_tracks(&mut app, &ctx, vec![1], MultiTrackMode::MergeSeparateStyles);
        }
        assert_eq!(
            app.shell.dialogs.open,
            Some(ui_dialogs::ActiveDialog::UnsavedChangesPrompt),
            "only prompt once replacement intent is known, including auto-import"
        );
        assert_eq!(FileVideoDocState::main(&app), main);
        assert_eq!(FileVideoDocState::second(&app), second);
        cancel_file_video_prompt(&mut app, &ctx);
        assert_ne!(
            app.shell.dialogs.open,
            Some(ui_dialogs::ActiveDialog::UnsavedChangesPrompt)
        );
        assert!(app.shell.file_menu.pending_unsaved_action.is_none());
        assert_eq!(FileVideoDocState::main(&app), main);
        assert_eq!(FileVideoDocState::second(&app), second);
        assert_eq!(
            fs::read(dir.path().join("main.ass")).expect("Main disk file"),
            source_script()
        );
        assert_eq!(
            fs::read(dir.path().join("second.ass")).expect("Second disk file"),
            source_script()
        );
    }
}

#[test]
fn media01_video_menu_selected_or_automatic_single_track_keeps_second() {
    for (automatic, second_dirty) in [(false, true), (true, true), (true, false)] {
        let dir = tempdir().expect("fake case directory");
        let source = dir.path().join("replace.mkv");
        let input = if automatic {
            synthetic_mkv(None)
        } else {
            mixed_ass_srt()
        };
        fs::write(&source, input).expect("fake MKV");
        let mut app = fixture_for_video_menu(dir.path(), false, second_dirty);
        let ctx = egui::Context::default();
        let main = FileVideoDocState::main(&app);
        let second = FileVideoDocState::second(&app);

        start_file_open_subtitles_from_video(&mut app, &ctx, Some(source));
        settle_file_video(&mut app, &ctx);
        if !automatic {
            choose_file_video_tracks(&mut app, &ctx, vec![1], MultiTrackMode::MergeSeparateStyles);
        }
        assert_ne!(
            app.shell.dialogs.open,
            Some(ui_dialogs::ActiveDialog::UnsavedChangesPrompt)
        );
        let opened = FileVideoDocState::main(&app);
        assert_ne!(
            opened.instance, main.instance,
            "single-track Open is not Merge"
        );
        assert_eq!(opened.undo, 0);
        assert!(opened.script.contains("SRT"));
        assert_eq!(FileVideoDocState::second(&app), second);
        assert_eq!(
            fs::read(dir.path().join("second.ass")).expect("Second disk file"),
            source_script()
        );
    }
}

fn click_file_video_confirmation(
    app: EditorApp,
    label_key: &str,
) -> egui_kittest::Harness<'static, EditorApp> {
    use egui_kittest::kittest::Queryable as _;

    let label = app
        .shell
        .catalog
        .get(label_key)
        .expect("localized prompt action")
        .to_owned();
    let mut harness = egui_kittest::Harness::builder()
        .with_size(egui::vec2(1280.0, 800.0))
        .with_accessibility_check(false)
        .build_ui_state(|ui, st: &mut EditorApp| st.show(ui, &TestClock), app);
    harness.run_steps(2);
    harness.get_by_label(label.as_str()).click();
    harness.run_steps(3);
    harness
}

#[test]
fn media01_video_menu_separate_prompts_only_for_documents_being_replaced() {
    for confirm in [
        None,
        Some("btn-cancel"),
        Some("btn-save"),
        Some("btn-dont-save"),
    ] {
        let dir = tempdir().expect("fake case directory");
        let source = dir.path().join("separate.mkv");
        fs::write(&source, mixed_ass_srt()).expect("fake two-track MKV");
        let mut app = fixture_for_video_menu(dir.path(), false, confirm.is_some());
        let ctx = egui::Context::default();
        let main = FileVideoDocState::main(&app);
        let second = FileVideoDocState::second(&app);
        let second_path = dir.path().join("second.ass");

        start_file_open_subtitles_from_video(&mut app, &ctx, Some(source));
        settle_file_video(&mut app, &ctx);
        choose_file_video_tracks(&mut app, &ctx, vec![1, 2], MultiTrackMode::SeparateScripts);
        if let Some(button) = confirm {
            assert_eq!(
                app.shell.dialogs.open,
                Some(ui_dialogs::ActiveDialog::UnsavedChangesPrompt),
                "Separate replaces this dirty Second, so confirmation is required"
            );
            assert_eq!(FileVideoDocState::main(&app), main);
            assert_eq!(FileVideoDocState::second(&app), second);
            let harness = click_file_video_confirmation(app, button);
            let app = harness.state();
            if button == "btn-cancel" {
                assert_eq!(FileVideoDocState::main(app), main);
                assert_eq!(FileVideoDocState::second(app), second);
                assert_eq!(
                    fs::read(&second_path).expect("original Second"),
                    source_script()
                );
                continue;
            }
            assert_ne!(FileVideoDocState::main(app).instance, main.instance);
            let new_second = FileVideoDocState::second(app);
            assert_ne!(new_second.instance, second.instance);
            assert!(new_second.script.contains(r"\pos(540,340)"));
            let old_file = fs::read_to_string(&second_path).expect("old Second file");
            if button == "btn-save" {
                assert!(
                    old_file.contains("Unsaved Second"),
                    "Save writes Second before replacement"
                );
            } else {
                assert_eq!(
                    old_file.as_bytes(),
                    source_script(),
                    "Don't Save does not write Second"
                );
            }
        } else {
            assert_ne!(
                app.shell.dialogs.open,
                Some(ui_dialogs::ActiveDialog::UnsavedChangesPrompt),
                "clean replacement requires no prompt"
            );
            assert_ne!(FileVideoDocState::main(&app).instance, main.instance);
            assert_ne!(FileVideoDocState::second(&app).instance, second.instance);
            assert_eq!(
                fs::read(&second_path).expect("original Second"),
                source_script()
            );
        }
    }
}

#[test]
fn media01_video_menu_failed_or_stale_separate_cannot_discard_either_side() {
    for stale in [false, true] {
        let dir = tempdir().expect("fake case directory");
        let source = dir.path().join("separate.mkv");
        fs::write(&source, mixed_ass_srt()).expect("fake two-track MKV");
        let mut app = fixture_for_video_menu(dir.path(), true, true);
        let ctx = egui::Context::default();
        let before_main = FileVideoDocState::main(&app);
        let second = FileVideoDocState::second(&app);

        start_file_open_subtitles_from_video(&mut app, &ctx, Some(source.clone()));
        settle_file_video(&mut app, &ctx);
        if !stale {
            // Change only the tiny synthetic container after scanning, before extraction.
            fs::write(&source, b"not a container").expect("break the synthetic source");
        }
        choose_file_video_tracks(&mut app, &ctx, vec![1, 2], MultiTrackMode::SeparateScripts);
        assert_eq!(FileVideoDocState::main(&app), before_main);
        assert_eq!(FileVideoDocState::second(&app), second);
        if stale {
            assert_eq!(
                app.shell.dialogs.open,
                Some(ui_dialogs::ActiveDialog::UnsavedChangesPrompt)
            );
            app.shell
                .install_doc(document::DocumentController::new(ScriptFile::new_default()));
            let newer_main = FileVideoDocState::main(&app);
            let harness = click_file_video_confirmation(app, "btn-dont-save");
            let app = harness.state();
            assert_eq!(
                FileVideoDocState::main(app),
                newer_main,
                "stale confirmation cannot install"
            );
            assert_eq!(
                FileVideoDocState::second(app),
                second,
                "no Second discard without import"
            );
        }
        assert_eq!(
            fs::read(dir.path().join("main.ass")).expect("Main file"),
            source_script()
        );
        assert_eq!(
            fs::read(dir.path().join("second.ass")).expect("Second file"),
            source_script()
        );
    }
}

#[test]
fn media01_video_menu_save_main_before_single_track_keeps_dirty_second() {
    let dir = tempdir().expect("fake case directory");
    let source = dir.path().join("one.mkv");
    fs::write(&source, synthetic_mkv(None)).expect("fake one-track MKV");
    let mut app = fixture_for_video_menu(dir.path(), true, true);
    let ctx = egui::Context::default();
    let main = FileVideoDocState::main(&app);
    let second = FileVideoDocState::second(&app);
    app.set_second_subtitle_edit_target(second_sub::EditTarget::Second);
    start_file_open_subtitles_from_video(&mut app, &ctx, Some(source));
    settle_file_video(&mut app, &ctx);
    assert_eq!(
        app.shell.file_menu.pending_unsaved_action,
        Some(
            ui_shell::file_menu_state::UnsavedPendingAction::ApplyMkvReplacement {
                main: true,
                second: false,
            }
        )
    );
    let harness = click_file_video_confirmation(app, "btn-save");
    let app = harness.state();
    let imported = FileVideoDocState::main(app);
    assert_ne!(imported.instance, main.instance);
    assert_eq!(imported.undo, 0);
    assert_eq!(FileVideoDocState::second(app), second);
    assert_eq!(
        app.second_sub.as_ref().expect("Second is open").edit_target,
        second_sub::EditTarget::Second
    );
    assert!(
        fs::read_to_string(dir.path().join("main.ass"))
            .expect("Main file")
            .contains("Unsaved Main")
    );
    assert_eq!(
        fs::read(dir.path().join("second.ass")).expect("untouched Second file"),
        source_script()
    );
}

#[test]
fn media01_video_menu_separate_save_failure_does_not_apply_either_track() {
    let dir = tempdir().expect("fake case directory");
    let source = dir.path().join("separate.mkv");
    fs::write(&source, mixed_ass_srt()).expect("fake two-track MKV");
    let mut app = fixture_for_video_menu(dir.path(), true, true);
    let invalid_parent = dir.path().join("not-a-directory");
    fs::write(&invalid_parent, b"synthetic file").expect("create invalid parent");
    app.second_sub.as_mut().expect("Second").path = Some(invalid_parent.join("blocked.ass"));
    let main = FileVideoDocState::main(&app);
    let second = FileVideoDocState::second(&app);
    let ctx = egui::Context::default();
    start_file_open_subtitles_from_video(&mut app, &ctx, Some(source));
    settle_file_video(&mut app, &ctx);
    choose_file_video_tracks(&mut app, &ctx, vec![1, 2], MultiTrackMode::SeparateScripts);
    assert_eq!(
        app.shell.file_menu.pending_unsaved_action,
        Some(
            ui_shell::file_menu_state::UnsavedPendingAction::ApplyMkvReplacement {
                main: true,
                second: true,
            }
        )
    );
    let harness = click_file_video_confirmation(app, "btn-save");
    let app = harness.state();
    let after = FileVideoDocState::main(app);
    assert_eq!(
        after.instance, main.instance,
        "do not apply any import on save error"
    );
    assert_eq!(after.script, main.script);
    assert_eq!(after.path, main.path);
    assert_eq!(FileVideoDocState::second(app), second);
    assert_eq!(
        fs::read(dir.path().join("second.ass")).expect("old Second file"),
        source_script()
    );
}
