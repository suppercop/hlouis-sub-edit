use super::{DraftStamp, EditorApp};
use crate::{dialogs_extra_bridge, mkv_host, second_sub_bridge};
use ass_core::{ScriptFile, parse_ass, serialize_ass_bytes};
use mkv_import::ImportOutput;
use std::fs;
use std::path::Path;

const ASS: &str = "[Script Info]\nScriptType: v4.00+\nPlayResX: 1920\nPlayResY: 1080\n\
[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n\
Dialogue: 0,0:00:01.00,0:00:03.00,Default,,0,0,0,,{\\pos(200,240)}Synthetic fixture\n";
const SECOND_JOB: u64 = 71;
const SECOND_CLOCK: u64 = 887;
const MAIN_CLOCK: u64 = 311;
const RETRY_AT: u64 = 1274;
const FILTER: ui_grid::LineFilter = ui_grid::LineFilter::Dialogue;

struct SecondBefore {
    stamp: DraftStamp,
    commit: u64,
    id: u64,
    bytes: Vec<u8>,
}

fn fake_stamp(doc: &document::DocumentController) -> DraftStamp {
    // Represent the revision of a previously protected timing draft; no real user profile.
    DraftStamp {
        doc_id: doc.instance_id(),
        time: Some((53, doc.selection_revision())),
        karaoke: None,
    }
}

fn sandbox(folder: &Path) -> (EditorApp, SecondBefore) {
    let mut app = EditorApp::new_without_demo_media(ScriptFile::new_default());
    app.autosave_cfg.autosave_dir = folder.join("autosave");
    app.autosave_cfg.backup_dir = folder.join("backup");
    let main = folder.join("main.ass");
    fs::write(&main, ASS).expect("write fake main");
    app.open_file(&main).expect("open fake main");
    let second = parse_ass(&ASS.replace("Synthetic fixture", "Second has work")).value;
    app.open_second_subtitle_script(
        second,
        Some(folder.join("second.ass")),
        second_sub::SecondSubFormat::Ass,
    );
    app.set_second_subtitle_mode(second_sub::SecondSubMode::Editable);
    app.shell.grid.model.set_line_filter(FILTER);
    let sec = app
        .second_sub
        .as_mut()
        .expect("independent Second document");
    sec.set_active_line_filter(FILTER);
    sec.doc.mark_recovered_dirty();
    let before = SecondBefore {
        stamp: fake_stamp(&sec.doc),
        commit: sec.doc.autosave_commit_id(),
        id: sec.doc.instance_id(),
        bytes: serialize_ass_bytes(sec.doc.script()),
    };
    sec.autosave_enqueued_commit = Some(before.commit);
    app.protected_autosave_draft[1] = Some(before.stamp);
    app.second_sub_last_autosave_ns = SECOND_CLOCK;
    app.autosave_consecutive_errors = 2;
    app.autosave_backoff_until_ns = RETRY_AT;
    app.last_autosave_error_notice = Some((RETRY_AT, "synthetic busy job".to_owned()));
    app.record_enqueued_autosave_job(
        autosave::EnqueuedAutosaveJob {
            job_id: SECOND_JOB,
            superseded_job_id: None,
        },
        true,
        before.commit,
        Some(before.stamp),
    );
    (app, before)
}

fn queue_main(app: &mut EditorApp, id: u64) -> u64 {
    let cid = app.shell.doc.autosave_commit_id();
    let stamp = fake_stamp(&app.shell.doc);
    app.protected_autosave_draft[0] = Some(stamp);
    app.autosave_enqueued_commit = Some(cid);
    app.shell.last_autosave_ns = MAIN_CLOCK;
    app.record_enqueued_autosave_job(
        autosave::EnqueuedAutosaveJob {
            job_id: id,
            superseded_job_id: None,
        },
        false,
        cid,
        Some(stamp),
    );
    cid
}

fn assert_preserved(app: &mut EditorApp, before: &SecondBefore, stage: &str) {
    assert_eq!(
        app.protected_autosave_draft[1],
        Some(before.stamp),
        "{stage}: protected draft"
    );
    assert_eq!(
        app.second_sub_last_autosave_ns, SECOND_CLOCK,
        "{stage}: retry clock"
    );
    assert_eq!(
        app.autosave_consecutive_errors, 2,
        "{stage}: shared retries"
    );
    assert_eq!(
        app.autosave_backoff_until_ns, RETRY_AT,
        "{stage}: shared backoff"
    );
    assert_eq!(
        app.last_autosave_error_notice
            .as_ref()
            .map(|(at, notice)| (*at, notice.as_str())),
        Some((RETRY_AT, "synthetic busy job")),
        "{stage}: shared error notice",
    );
    let job = &app.autosave_jobs[&SECOND_JOB];
    assert!(
        job.is_second && !job.cancelled,
        "{stage}: live worker token"
    );
    assert_eq!(job.commit_id, before.commit, "{stage}");
    assert_eq!(job.doc_id, Some(before.id), "{stage}");
    assert_eq!(job.draft, Some(before.stamp), "{stage}");
    assert!(
        app.autosave_queue.contains(&(true, before.commit)),
        "{stage}: queue"
    );
    assert_eq!(
        app.shell.grid.model.line_filter(),
        FILTER,
        "{stage}: shared filter"
    );
    second_sub_bridge::sync_pre_show(app);
    let sec = app.second_sub.as_ref().expect("Second not detached");
    assert_eq!(
        sec.active_line_filter(),
        FILTER,
        "{stage}: preserved after frame sync"
    );
    assert_eq!(
        sec.autosave_enqueued_commit,
        Some(before.commit),
        "{stage}: pending commit"
    );
    assert_eq!(sec.doc.instance_id(), before.id, "{stage}: same document");
    assert!(sec.doc.is_dirty(), "{stage}: dirty edits retained");
    assert_eq!(
        serialize_ass_bytes(sec.doc.script()),
        before.bytes,
        "{stage}: Second bytes"
    );
}

#[test]
fn w23_main_mkv_swap_keeps_second_recovery_during_merge_undo_redo() {
    let tmp = tempfile::tempdir().expect("fixture");
    let (mut app, second) = sandbox(tmp.path());
    for (i, stage) in ["merge", "undo", "redo"].into_iter().enumerate() {
        let main_job = 91 + u64::try_from(i).expect("short sequence");
        queue_main(&mut app, main_job);
        if stage == "merge" {
            let output = parse_ass(&ASS.replace("Synthetic fixture", "Merged output")).value;
            assert_eq!(
                mkv_host::apply_mkv_selection_output(
                    &mut app,
                    &tmp.path().join("fake.mkv"),
                    ImportOutput::Merged(output),
                    &[],
                    false,
                    true,
                )
                .expect("real explicit merge install branch"),
                1,
            );
        } else {
            app.execute_command(if stage == "undo" {
                "edit/undo"
            } else {
                "edit/redo"
            })
            .expect("apply Main history command");
        }
        assert_preserved(&mut app, &second, stage);
        assert!(
            app.autosave_jobs[&main_job].cancelled,
            "{stage}: cancel outgoing Main only"
        );
        assert!(!app.has_active_main_autosave_job(), "{stage}");
        assert_eq!(
            app.autosave_in_flight, 1,
            "{stage}: counted Second still in flight"
        );
        assert_eq!(app.autosave_enqueued_commit, None, "{stage}");
        assert_eq!(app.protected_autosave_draft[0], None, "{stage}");
        assert_eq!(app.shell.last_autosave_ns, 0, "{stage}");
    }
}

fn assert_main_still_queued(app: &EditorApp, id: u64, commit: u64, stamp: Option<DraftStamp>) {
    assert_eq!(app.shell.doc.instance_id(), id);
    assert_eq!(app.autosave_in_flight, 2);
    assert!(!app.autosave_jobs[&90].cancelled);
    assert!(app.autosave_queue.contains(&(false, commit)));
    assert_eq!(app.protected_autosave_draft[0], stamp);
    assert_eq!(app.autosave_enqueued_commit, Some(commit));
    assert_eq!(app.shell.last_autosave_ns, MAIN_CLOCK);
}

#[test]
fn w23_failed_ass_open_never_cancels_either_document_autosave() {
    let tmp = tempfile::tempdir().expect("fixture");
    let (mut app, second) = sandbox(tmp.path());
    let id = app.shell.doc.instance_id();
    let commit = queue_main(&mut app, 90);
    let main_stamp = app.protected_autosave_draft[0];
    let invalid = tmp.path().join("invalid.ass");
    fs::write(&invalid, "Not a subtitle").expect("fake broken ASS");
    for path in [tmp.path().join("missing.ass"), invalid] {
        assert!(
            app.open_file(&path).is_err(),
            "must not install broken file"
        );
        assert_preserved(&mut app, &second, "failed Open");
        assert_main_still_queued(&app, id, commit, main_stamp);
    }
}

#[test]
fn w23_cancelled_ass_encoding_open_never_cancels_either_document_autosave() {
    let tmp = tempfile::tempdir().expect("fixture");
    let (mut app, second) = sandbox(tmp.path());
    let id = app.shell.doc.instance_id();
    let commit = queue_main(&mut app, 90);
    let main_stamp = app.protected_autosave_draft[0];
    let ambiguous = tmp.path().join("ask-encoding.ass");
    fs::write(&ambiguous, b"[Script Info]\nTitle: Caf\xe9\n")
        .expect("synthetic ambiguous encoding");
    app.open_file(&ambiguous).expect("show encoding chooser");
    assert_eq!(
        app.shell.dialogs.open,
        Some(ui_dialogs::ActiveDialog::ChooseEncoding)
    );
    // Mirrors the UI Cancel transition, then drains the actual host pending-action handler.
    app.shell.dialogs.open = None;
    dialogs_extra_bridge::process_pending_extra_actions(&mut app);
    assert_preserved(&mut app, &second, "cancel encoding chooser");
    assert_main_still_queued(&app, id, commit, main_stamp);
}

#[test]
fn w23_resample_main_keeps_second_autosave_and_filter() {
    let tmp = tempfile::tempdir().expect("fixture");
    let (mut app, second) = sandbox(tmp.path());
    let before = serialize_ass_bytes(app.shell.doc.script());
    app.apply_resample(&ass_tools::ResampleOptions {
        dest_x: 3840,
        dest_y: 2160,
        source_override: None,
        ar_mode: ass_tools::AspectRatioMode::AddBorders,
        margin_left: 0,
        margin_right: 0,
        margin_top: 0,
        margin_bottom: 0,
        ycbcr_matrix: None,
    })
    .expect("resample Main");
    assert_ne!(serialize_ass_bytes(app.shell.doc.script()), before);
    assert_preserved(&mut app, &second, "successfully resampled Main");
}

#[test]
fn w23_successful_ordinary_open_keeps_close_and_cancel_lifecycle() {
    let tmp = tempfile::tempdir().expect("fixture");
    let (mut app, _) = sandbox(tmp.path());
    let _ = queue_main(&mut app, 90);
    let next = tmp.path().join("other.ass");
    fs::write(
        &next,
        ASS.replace("Synthetic fixture", "Replacement document"),
    )
    .expect("fixture");
    // This is the low-level installer after the File dialog's already-confirmed replacement.
    app.open_file(&next).expect("commit ordinary replacement");
    assert_eq!(app.current_path.as_deref(), Some(next.as_path()));
    assert!(app.second_sub.is_none());
    assert_eq!(app.protected_autosave_draft, [None; 2]);
    assert!(app.autosave_jobs[&SECOND_JOB].cancelled);
    assert!(app.autosave_jobs[&90].cancelled);
    assert!(app.autosave_queue.is_empty());
    assert_eq!(app.autosave_in_flight, 0);
    assert_eq!(app.shell.grid.model.line_filter(), ui_grid::LineFilter::All);
}

fn add_fake_recovery(app: &mut EditorApp, stem: &str) {
    let path = autosave::write_autosave_now(
        &app.autosave_cfg.autosave_dir,
        stem,
        ASS.replace("Synthetic fixture", "Restored from the fake snapshot")
            .as_bytes(),
        5,
        None,
    )
    .expect("write fake recovery snapshot");
    let modified = fs::metadata(&path)
        .expect("get fake snapshot metadata")
        .modified()
        .expect("snapshot has timestamp");
    assert_eq!(
        path.file_name()
            .and_then(std::ffi::OsStr::to_str)
            .is_some_and(autosave::is_second_sub_autosave_filename),
        stem.ends_with(".second"),
        "fixture must exercise the requested Main/Second branch",
    );
    app.recovery_candidates
        .push(crate::RecoveryCandidate { path, modified });
}

#[test]
fn w23_main_recovery_keeps_dirty_second_and_its_editbox_cache_and_autosave() {
    let tmp = tempfile::tempdir().expect("fixture");
    let (mut app, second) = sandbox(tmp.path());
    app.set_second_subtitle_edit_target(second_sub::EditTarget::Second);
    let sec = app.second_sub.as_mut().expect("Second exists");
    sec.doc.set_selection(Some(0), &[0]);
    sec.doc
        .amend_text(0, "typing Second", "Uncommitted Second text")
        .expect("live edit not yet committed");
    app.shell.editbox.sync_active_line(&sec.doc, None);
    let cache_refreshes = app.shell.editbox.event_cache_refreshes();
    let main_before = app.shell.doc.instance_id();
    let main_job = 90;
    let _ = queue_main(&mut app, main_job);
    assert!(!app.shell.doc.is_dirty());
    add_fake_recovery(&mut app, "w23-main");
    app.recover_candidate(0)
        .expect("only outgoing Main requires a clean document");
    assert_preserved(&mut app, &second, "recover Main without detaching Second");
    assert_ne!(app.shell.doc.instance_id(), main_before);
    assert!(app.shell.doc.is_dirty());
    assert_eq!(app.current_path, None);
    assert_eq!(
        app.shell
            .doc
            .script()
            .events()
            .next()
            .expect("recover Main row")
            .text(),
        r"{\pos(200,240)}Restored from the fake snapshot"
    );
    assert!(app.autosave_jobs[&main_job].cancelled);
    assert_eq!(app.shell.last_autosave_ns, 0);
    let sec = app.second_sub.as_ref().expect("Second exists");
    assert_eq!(sec.edit_target, second_sub::EditTarget::Second);
    assert_eq!(
        sec.doc.amended_text_line(),
        Some((0, "Uncommitted Second text"))
    );
    assert_eq!(
        sec.doc.effective_event_text(0),
        Some("Uncommitted Second text")
    );
    app.shell.editbox.sync_active_line(&sec.doc, None);
    assert_eq!(
        app.shell.editbox.event_cache_refreshes(),
        cache_refreshes,
        "updating Main must not refresh (and rewrite pending timing fields in) the Second editbox"
    );
}

#[test]
fn w23_crash_recovery_still_refuses_to_replace_its_dirty_target() {
    let tmp = tempfile::tempdir().expect("fixture");
    let (mut app, second) = sandbox(tmp.path());
    let main_id = app.shell.doc.instance_id();
    app.shell.doc.mark_recovered_dirty();
    add_fake_recovery(&mut app, "w23-main");
    add_fake_recovery(&mut app, "w23-other.second");
    for i in 0..2 {
        assert!(app.recover_candidate(i).is_err());
        assert_eq!(app.recovery_candidates.len(), 2, "no candidate removed");
        assert_eq!(app.shell.doc.instance_id(), main_id);
        assert_preserved(&mut app, &second, "recovery refused for dirty target");
    }
}
