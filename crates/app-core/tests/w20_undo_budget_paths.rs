//! W20 [UPGRADE] regression suite: the applied Preferences undo budget (`general.undo_memory_mb` +
//! `general.undo_levels`) must survive every path that creates or replaces a document / undo
//! stack. Before the fix, File > New, Open (ASS / SRT / MKV) and the second subtitle silently fell
//! back to `DocumentController`'s 256 MiB / 10-step default while Settings still said 16 MiB.

use app_core::EditorApp;
use ass_core::{AssEvent, AssTime, ScriptFile};
use second_sub::SecondSubFormat;
use std::path::Path;
use tempfile::tempdir;

const MIB: usize = 1024 * 1024;
const CUSTOM_MB: u32 = 16;
const CUSTOM_LEVELS: u32 = 37;

const SAMPLE_ASS: &[u8] = b"[Script Info]\nScriptType: v4.00+\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:00.00,0:00:01.00,Default,,0,0,0,,Synthetic line\n";
const SAMPLE_SRT: &[u8] = b"1\n00:00:00,000 --> 00:00:01,000\nSynthetic line\n";

fn app_with_custom_budget() -> EditorApp {
    let mut script = ScriptFile::new_default();
    script
        .ensure_events_section_mut()
        .push_event(AssEvent::dialogue(
            AssTime::from_cs(0),
            AssTime::from_cs(900),
            "initial",
        ));
    let mut app = EditorApp::new_without_demo_media(script);
    app.shell.settings.general.undo_memory_mb = CUSTOM_MB;
    app.shell.settings.general.undo_levels = CUSTOM_LEVELS;
    app.apply_prefs_to_shell();
    assert_custom_budget(&app.shell.doc, "after Apply");
    app
}

fn assert_custom_budget(doc: &document::DocumentController, what: &str) {
    assert_eq!(
        doc.undo_max_bytes(),
        CUSTOM_MB as usize * MIB,
        "{what}: undo memory cap must stay at the applied {CUSTOM_MB} MiB"
    );
    assert_eq!(
        doc.undo_min_steps(),
        CUSTOM_LEVELS as usize,
        "{what}: undo level floor must stay at the applied {CUSTOM_LEVELS} steps"
    );
}

fn write(path: &Path, bytes: &[u8]) {
    std::fs::write(path, bytes).expect("write fixture");
}

#[test]
fn w20_new_script_keeps_applied_undo_budget() {
    let mut app = app_with_custom_budget();
    app.new_script();
    assert_custom_budget(&app.shell.doc, "File > New");
    assert_eq!(app.shell.settings.general.undo_memory_mb, CUSTOM_MB);
}

#[test]
fn w20_open_ass_keeps_applied_undo_budget() {
    let dir = tempdir().expect("tempdir");
    let path = dir.path().join("w20.ass");
    write(&path, SAMPLE_ASS);
    let mut app = app_with_custom_budget();
    app.open_file(&path).expect("open ass");
    assert_custom_budget(&app.shell.doc, "Open .ass");
}

#[test]
fn w20_open_srt_keeps_applied_undo_budget() {
    let dir = tempdir().expect("tempdir");
    let path = dir.path().join("w20.srt");
    write(&path, SAMPLE_SRT);
    let mut app = app_with_custom_budget();
    app.open_file(&path).expect("open srt");
    assert_custom_budget(&app.shell.doc, "Open .srt");
}

#[test]
fn w20_save_new_open_round_trip_keeps_applied_undo_budget() {
    // The W19 probe sequence: Apply -> Save As -> New -> Open the saved file.
    let dir = tempdir().expect("tempdir");
    let path = dir.path().join("w20_round_trip.ass");
    let mut app = app_with_custom_budget();
    app.save_as(&path).expect("save as");
    assert_custom_budget(&app.shell.doc, "Save As");
    app.new_script();
    assert_custom_budget(&app.shell.doc, "New after Save As");
    app.open_file(&path).expect("reopen");
    assert_custom_budget(&app.shell.doc, "Open after New");
    app.shell.doc.reload_from_disk().expect("reload");
    assert_custom_budget(&app.shell.doc, "Reload from disk");
}

#[test]
fn w20_open_mkv_keeps_applied_undo_budget() {
    let dir = tempdir().expect("tempdir");
    let path = dir.path().join("w20.mkv");
    write(&path, &build_synthetic_mkv_one_track());
    let mut app = app_with_custom_budget();
    app.open_file(&path).expect("open mkv");
    assert_eq!(app.shell.doc.script().events().count(), 1);
    assert_custom_budget(&app.shell.doc, "Open .mkv");
}

#[test]
fn w20_second_subtitle_uses_and_follows_applied_undo_budget() {
    let dir = tempdir().expect("tempdir");
    let path = dir.path().join("w20_second.ass");
    write(&path, SAMPLE_ASS);
    let mut app = app_with_custom_budget();
    app.open_second_subtitle(&path).expect("open second");
    let sec = app.second_sub.as_ref().expect("second sub");
    assert_custom_budget(&sec.doc, "Open second subtitle");

    app.open_second_subtitle_script(ScriptFile::new_default(), None, SecondSubFormat::Ass);
    let sec = app.second_sub.as_ref().expect("second sub");
    assert_custom_budget(&sec.doc, "Second subtitle from script");

    // A later Apply must reach the second subtitle's own undo stack too.
    app.shell.settings.general.undo_memory_mb = 48;
    app.shell.settings.general.undo_levels = 12;
    app.apply_prefs_to_shell();
    let sec = app.second_sub.as_ref().expect("second sub");
    assert_eq!(sec.doc.undo_max_bytes(), 48 * MIB);
    assert_eq!(sec.doc.undo_min_steps(), 12);
    assert_eq!(app.shell.doc.undo_max_bytes(), 48 * MIB);
}

#[test]
fn w20_unapplied_settings_edit_does_not_leak_into_new_document() {
    // Only an *applied* budget counts: editing settings without Apply must not change New.
    let mut app = app_with_custom_budget();
    app.shell.settings.general.undo_memory_mb = 99;
    app.new_script();
    assert_eq!(app.shell.doc.undo_max_bytes(), CUSTOM_MB as usize * MIB);
}

fn build_synthetic_mkv_one_track() -> Vec<u8> {
    fn enc_vint(v: u64) -> Vec<u8> {
        if v < 0x7f {
            vec![(v & 0x7f) as u8 | 0x80]
        } else if v < 0x3fff {
            vec![((v >> 8) & 0x3f) as u8 | 0x40, (v & 0xff) as u8]
        } else {
            vec![
                ((v >> 16) & 0x1f) as u8 | 0x20,
                ((v >> 8) & 0xff) as u8,
                (v & 0xff) as u8,
            ]
        }
    }
    fn elem(id: &[u8], payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(id.len() + 4 + payload.len());
        out.extend_from_slice(id);
        out.extend_from_slice(&enc_vint(payload.len() as u64));
        out.extend_from_slice(payload);
        out
    }
    let ebml = elem(&[0x1A, 0x45, 0xDF, 0xA3], &elem(&[0x42, 0x82], b"matroska"));
    let info = elem(
        &[0x15, 0x49, 0xA9, 0x66],
        &elem(&[0x2A, 0xD7, 0xB1], &[0x0F, 0x42, 0x40]),
    );
    let mut entry = Vec::new();
    entry.extend_from_slice(&elem(&[0xD7], &[1]));
    entry.extend_from_slice(&elem(&[0x83], &[0x11]));
    entry.extend_from_slice(&elem(&[0x86], b"S_TEXT/UTF8"));
    entry.extend_from_slice(&elem(&[0x22, 0xB5, 0x9C], b"eng"));
    let tracks = elem(&[0x16, 0x54, 0xAE, 0x6B], &elem(&[0xAE], &entry));

    let mut blk = vec![0x81, 0x00, 0x00, 0x00];
    blk.extend_from_slice(b"Synthetic MKV line");
    let mut bg = elem(&[0xA1], &blk);
    bg.extend_from_slice(&elem(&[0x9B], &[0x03, 0xE8]));
    let mut cluster = elem(&[0xE7], &[0x03, 0xE8]);
    cluster.extend_from_slice(&elem(&[0xA0], &bg));
    let cluster_el = elem(&[0x1F, 0x43, 0xB6, 0x75], &cluster);

    let mut seg_body = Vec::new();
    seg_body.extend_from_slice(&info);
    seg_body.extend_from_slice(&tracks);
    seg_body.extend_from_slice(&cluster_el);
    let segment = elem(&[0x18, 0x53, 0x80, 0x67], &seg_body);

    let mut out = Vec::new();
    out.extend_from_slice(&ebml);
    out.extend_from_slice(&segment);
    out
}
