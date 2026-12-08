//! Vector 2 Permanent Executable Stateful Property-Invariant Monkey Oracle.
//!
//! Runs `25` deterministic seeds × `150` randomized multi-pane editor transitions (`3,750` total
//! operations across Grid, `EditBox`, Audio, Video, Visual Tools, Dialogs, Filters, Folds, and
//! Undo/Redo) and verifies strict cross-pane invariants after EVERY single transition.

use app_core::EditorApp;
use app_core::media::DummyVideoProvider;
use ass_core::{AssTime, EditCommand, EventKind, FoldRange, ScriptFile, parse_ass};
use dialogs_model::{
    JumpToMode, ShiftAffectKind, ShiftDirectionKind, ShiftModeKind, ShiftTargetKind,
};
use document::CommitType;
use keyframes::{TimeType, Timecodes};
use playback::Clock;
use std::fmt::Write as _;
use std::sync::atomic::{AtomicU64, Ordering};
use timing_controller::TimeRangeMs;
use ui_audio::AudioPanelAction;
use ui_grid::LineFilter;
use ui_video::{ActiveVisualTool, OverlayMoveTarget, VisualOverlayEvent};

struct StepClock(AtomicU64);
impl StepClock {
    fn new() -> Self {
        Self(AtomicU64::new(0))
    }
    fn tick(&self) {
        self.0.fetch_add(16_000_000, Ordering::Relaxed);
    }
}
impl Clock for StepClock {
    fn now_ns(&self) -> u64 {
        self.0.load(Ordering::Relaxed)
    }
}

/// Deterministic `SplitMix64` PRNG (zero external RNG dependencies, 100% reproducible).
struct Rng(u64);
impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed.wrapping_add(0x9E37_79B9_7F4A_7C15))
    }
    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
    fn gen_range(&mut self, upper: usize) -> usize {
        if upper <= 1 {
            return 0;
        }
        usize::try_from(self.next_u64() % u64::try_from(upper).unwrap_or(1)).unwrap_or(0)
    }
    fn gen_u32(&mut self, upper: u32) -> u32 {
        if upper <= 1 {
            return 0;
        }
        u32::try_from(self.next_u64() % u64::from(upper)).unwrap_or(0)
    }
    fn gen_bool(&mut self) -> bool {
        (self.next_u64() & 1) == 1
    }
}

fn seed_script(lines: usize) -> ScriptFile {
    let mut raw = String::from(
        "[Script Info]\n\
         ScriptType: v4.00+\n\
         PlayResX: 1920\n\
         PlayResY: 1080\n\n\
         [V4+ Styles]\n\
         Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\n\
         Style: Default,Arial,48,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1\n\
         Style: Sign,Arial,48,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1\n\n\
         [Events]\n\
         Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n",
    );
    for i in 0..lines {
        let s = u32::try_from(i).unwrap_or(0) * 110;
        let e = s + 160;
        let style = if i % 3 == 0 { "Sign" } else { "Default" };
        let text = match i % 4 {
            0 => format!("alpha line {i}  extra"),
            1 => format!(r"{{\k40}}Ka{{\k60}}ra_{i}"),
            2 => format!(r"beta hoà bình \N part {i}"),
            _ => format!(r"{{\pos(200,300)}}gamma {i}"),
        };
        let _ = writeln!(
            raw,
            "Dialogue: 0,{},{},{style},,0,0,0,,{text}",
            AssTime::from_cs(s),
            AssTime::from_cs(e)
        );
    }
    parse_ass(&raw).value
}

fn attach_video(app: &mut EditorApp) {
    let tc = Timecodes::from_cfr(24_000, 1_001).expect("23.976 cfr");
    app.video = Box::new(DummyVideoProvider::new(128, 72, 600, 24));
    app.shell
        .attach_video(tc, 600, vec![0, 24, 48, 72, 96, 120, 144], 128, 72);
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ScriptSnapshot {
    rows: Vec<(u32, u32, String)>,
}

fn capture_snapshot(app: &EditorApp) -> ScriptSnapshot {
    let rows = app
        .shell
        .doc
        .script()
        .events()
        .enumerate()
        .map(|(i, ev)| {
            let txt = app
                .shell
                .doc
                .effective_event_text(i)
                .unwrap_or_else(|| ev.text())
                .to_owned();
            (ev.start().as_cs(), ev.end().as_cs(), txt)
        })
        .collect();
    ScriptSnapshot { rows }
}

fn assert_all_invariants(
    app: &EditorApp,
    seed: u64,
    step: usize,
    op_name: &str,
    allow_active_drag: bool,
) {
    let ctx_msg = format!("seed={seed} step={step} op={op_name}");
    let event_count = app
        .shell
        .doc
        .script()
        .events_section()
        .map_or(0, ass_core::EventsSection::event_count);

    // Invariant 1: doc.selection() == grid.model.selected_indices(), all in bounds,
    // and every selected index is inside visible_slice() when a filter/fold is active!
    let doc_sel = app.shell.doc.selection();
    let grid_sel = app.shell.grid.model.selected_indices();
    assert_eq!(
        doc_sel,
        grid_sel.as_slice(),
        "INV-1 selection mismatch ({ctx_msg}): doc={doc_sel:?} grid={grid_sel:?}"
    );
    for &idx in doc_sel {
        assert!(
            idx < event_count,
            "INV-1 out-of-bounds selected index {idx} >= {event_count} ({ctx_msg})"
        );
    }
    if let Some(vis) = app.shell.grid.model.visible_slice() {
        for &idx in doc_sel {
            assert!(
                vis.binary_search(&idx).is_ok(),
                "INV-1 hidden row {idx} selected while visible_slice={vis:?} ({ctx_msg})"
            );
        }
    }

    // Invariant 2: doc.active_line() == grid.model.active_row() (when non-empty visible rows exist
    // or empty).
    let doc_act = app.shell.doc.active_line();
    let grid_act = app.shell.grid.model.active_row();
    assert_eq!(
        doc_act, grid_act,
        "INV-2 active line mismatch ({ctx_msg}): doc={doc_act:?} grid={grid_act:?}"
    );
    if let Some(a) = doc_act {
        assert!(
            a < event_count,
            "INV-2 out-of-bounds active line {a} >= {event_count} ({ctx_msg})"
        );
        assert!(
            doc_sel.contains(&a),
            "INV-2 active line {a} not in selection {doc_sel:?} ({ctx_msg})"
        );
        if let Some(vis) = app.shell.grid.model.visible_slice() {
            assert!(
                vis.binary_search(&a).is_ok(),
                "INV-2 active line {a} is hidden (visible_slice={vis:?}) ({ctx_msg})"
            );
        }
    } else if app.shell.grid.model.visible_row_count() > 0 && !doc_sel.is_empty() {
        panic!("INV-2 non-empty selection {doc_sel:?} with active_line=None ({ctx_msg})");
    }

    // Invariant 3: Audio video_marker_ms == Some(pb.current_time_ms()) whenever playback attached.
    if let Some(pb) = app.shell.playback.as_ref() {
        assert_eq!(
            app.shell.audio.video_marker_ms,
            Some(pb.current_time_ms()),
            "INV-3 video_marker_ms out of sync ({ctx_msg})"
        );
    }

    // Invariant 5a: No inverted start > end on ANY event!
    for (idx, ev) in app.shell.doc.script().events().enumerate() {
        assert!(
            ev.start() <= ev.end(),
            "INV-5 inverted timestamp on row {idx}: start={:?} > end={:?} ({ctx_msg})",
            ev.start(),
            ev.end()
        );
    }

    // Invariant 5b: No stuck visual drag flags outside an active mid-drag transition.
    if !allow_active_drag {
        assert!(
            !app.visual_drag.is_active(),
            "INV-5 stuck visual_drag.active_drag ({ctx_msg})"
        );
        assert!(
            !app.shell.video.overlay.is_dragging(),
            "INV-5 stuck video.overlay.is_dragging() ({ctx_msg})"
        );
    }
}

fn assert_flush_and_undo_redo_roundtrip(
    app: &mut EditorApp,
    ctx: &egui::Context,
    clock: &StepClock,
    seed: u64,
    step: usize,
    op_name: &str,
) {
    let ctx_msg = format!("seed={seed} step={step} op={op_name}");
    // Invariant 5c: flush_amend() leaves doc.script() matching effective_event_text for every line.
    let _ = app.shell.doc.flush_amend();
    for (i, ev) in app.shell.doc.script().events().enumerate() {
        assert_eq!(
            app.shell.doc.effective_event_text(i),
            Some(ev.text()),
            "INV-5 post-flush effective_event_text diverged on row {i} ({ctx_msg})"
        );
    }

    if !app.shell.doc.can_undo() {
        return;
    }

    // Invariant 4: Undo followed by Redo restores exact event count, exact event texts,
    // and exact start/end centiseconds!
    let before = capture_snapshot(app);
    app.execute_command("edit/undo")
        .unwrap_or_else(|e| panic!("INV-4 undo failed ({ctx_msg}): {e}"));
    app.media_post_show(ctx, clock);
    assert_all_invariants(app, seed, step, &format!("{op_name}->undo"), false);

    app.execute_command("edit/redo")
        .unwrap_or_else(|e| panic!("INV-4 redo failed ({ctx_msg}): {e}"));
    app.media_post_show(ctx, clock);
    assert_all_invariants(app, seed, step, &format!("{op_name}->redo"), false);

    let after = capture_snapshot(app);
    assert_eq!(
        before.rows.len(),
        after.rows.len(),
        "INV-4 undo->redo changed event count ({ctx_msg})"
    );
    assert_eq!(
        before, after,
        "INV-4 undo->redo failed to restore exact texts & timestamps ({ctx_msg})"
    );
}

#[test]
#[allow(clippy::too_many_lines)]
fn vector2_stateful_invariant_monkey_oracle_25_seeds_x_150_steps() {
    let egui_ctx = egui::Context::default();
    let clock = StepClock::new();

    for seed in 0u64..25 {
        let mut rng = Rng::new(seed.wrapping_mul(0x517C_C1B7_2722_0A95) ^ 0xA5A5_15B0);
        let mut app = EditorApp::new_without_demo_media(seed_script(10));
        attach_video(&mut app);
        app.sync_ui_from_doc();
        app.media_post_show(&egui_ctx, &clock);
        assert_all_invariants(&app, seed, 0, "init", false);

        for step in 0..150usize {
            clock.tick();
            let ev_count = app
                .shell
                .doc
                .script()
                .events_section()
                .map_or(0, ass_core::EventsSection::event_count);
            let vis_rows: Vec<usize> = match app.shell.grid.model.visible_slice() {
                Some(v) => v.to_vec(),
                None => (0..ev_count).collect(),
            };

            // Pick a randomized multi-pane editor transition from the full 26-action alphabet.
            let action = rng.gen_range(100);
            let mut op_name = "noop";
            let mut expect_undo_roundtrip = false;

            match action {
                // 0..6: Grid single click on a random visible row
                0..=5 => {
                    op_name = "grid_click_visible";
                    if !vis_rows.is_empty() {
                        let r = vis_rows[rng.gen_range(vis_rows.len())];
                        app.shell.grid.model.click(r);
                        let sel = app.shell.grid.model.selected_indices();
                        app.shell
                            .doc
                            .set_selection(app.shell.grid.model.active_row(), &sel);
                    }
                }
                // 6..11: Grid multi-select random subset of visible rows
                6..=10 => {
                    op_name = "grid_multi_select_visible";
                    if !vis_rows.is_empty() {
                        let k = 1 + rng.gen_range(vis_rows.len().min(4));
                        let mut subset = Vec::with_capacity(k);
                        for _ in 0..k {
                            subset.push(vis_rows[rng.gen_range(vis_rows.len())]);
                        }
                        subset.sort_unstable();
                        subset.dedup();
                        let act = subset.first().copied();
                        app.shell.doc.set_selection(act, &subset);
                        app.shell.grid.model.set_selection(act, &subset);
                    }
                }
                // 11..15: subtitle/select/all (via shell command forwarding!)
                11..=14 => {
                    op_name = "subtitle/select/all";
                    app.shell.execute_command("subtitle/select/all");
                }
                // 15..20: Insert line before or after
                15..=19 => {
                    if ev_count < 32 {
                        let cmd = if rng.gen_bool() {
                            "subtitle/insert/before"
                        } else {
                            "subtitle/insert/after"
                        };
                        op_name = cmd;
                        let _ = app.execute_command(cmd);
                        expect_undo_roundtrip = true;
                    }
                }
                // 20..24: Delete selected lines (when at least 1 row selected and > 1 total rows)
                20..=23 => {
                    op_name = "edit/line/delete";
                    if !app.shell.doc.selection().is_empty()
                        && app.shell.doc.selection().len() < ev_count
                    {
                        let _ = app.execute_command("edit/line/delete");
                        expect_undo_roundtrip = true;
                    }
                }
                // 24..27: Duplicate selected
                24..=26 => {
                    op_name = "edit/line/duplicate";
                    if !app.shell.doc.selection().is_empty() && ev_count < 28 {
                        let _ = app.execute_command("edit/line/duplicate");
                        expect_undo_roundtrip = true;
                    }
                }
                // 27..31: Split line (newline / estimate / karaoke)
                27..=30 => {
                    if app.shell.doc.active_line().is_some() && ev_count < 28 {
                        let cmd = match rng.gen_range(3) {
                            0 => "edit/line/split/by_newline",
                            1 => "edit/line/split/estimate",
                            _ => "edit/line/split/by_karaoke",
                        };
                        op_name = cmd;
                        let _ = app.execute_command(cmd);
                        expect_undo_roundtrip = true;
                    }
                }
                // 31..34: Join concatenate (when >= 2 rows selected)
                31..=33 => {
                    op_name = "edit/line/join/concatenate";
                    if app.shell.doc.selection().len() >= 2 {
                        let _ = app.execute_command("edit/line/join/concatenate");
                        expect_undo_roundtrip = true;
                    }
                }
                // 34..40: Fold create / toggle / expand all + persist_folds_to_doc
                34..=39 => {
                    op_name = "fold_ops";
                    match rng.gen_range(3) {
                        0 if ev_count >= 4 => {
                            let start = rng.gen_range(ev_count - 2);
                            let end = (start + 1 + rng.gen_range(3)).min(ev_count - 1);
                            app.shell.grid.model.set_folds(vec![FoldRange {
                                id: u32::try_from(step).unwrap_or(0) + 1,
                                start,
                                end,
                                collapsed: rng.gen_bool(),
                            }]);
                            app.persist_folds_to_doc();
                        }
                        1 => {
                            let mut folds = app.shell.grid.model.folds().to_vec();
                            for f in &mut folds {
                                f.collapsed = !f.collapsed;
                            }
                            app.shell.grid.model.set_folds(folds);
                            app.persist_folds_to_doc();
                        }
                        _ => {
                            app.shell.grid.model.set_folds(Vec::new());
                            app.persist_folds_to_doc();
                        }
                    }
                }
                // 40..46: QuickFilter text / overlaps_only toggle
                40..=45 => {
                    op_name = "quick_filter";
                    match rng.gen_range(4) {
                        0 => app.shell.grid.filter.text = "alpha".to_owned(),
                        1 => app.shell.grid.filter.text = "beta".to_owned(),
                        2 => {
                            app.shell.grid.filter.text.clear();
                            app.shell.grid.filter.overlaps_only =
                                !app.shell.grid.filter.overlaps_only;
                        }
                        _ => {
                            app.shell.grid.filter.clear();
                        }
                    }
                    app.shell.grid.apply_quick_filter_with_text_override(
                        app.shell.doc.script(),
                        app.shell.doc.amended_text_line(),
                    );
                    let sel = app.shell.grid.model.selected_indices();
                    app.shell
                        .doc
                        .set_selection(app.shell.grid.model.active_row(), &sel);
                }
                // 46..51: LineFilter switch (All / Dialogue / Karaoke)
                46..=50 => {
                    op_name = "line_filter";
                    let lf = match rng.gen_range(3) {
                        0 => LineFilter::All,
                        1 => LineFilter::Dialogue,
                        _ => LineFilter::Karaoke,
                    };
                    app.shell.set_line_filter(lf);
                }
                // 51..58: EditBox live text amend (`amend_text`) + optional flush (`✓`)
                51..=57 => {
                    op_name = "editbox_amend_text";
                    if let Some(act) = app.shell.doc.active_line() {
                        let new_txt = match rng.gen_range(4) {
                            0 => format!("alpha edited {step}  spaces"),
                            1 => format!(r"{{\k30}}Si{{\k40}}ng_{step}"),
                            2 => format!("hoà bình toả sáng {step}"),
                            _ => format!(r"{{\pos(120,240)}}moved_{step}"),
                        };
                        if app.shell.doc.amend_text(act, "typing", &new_txt).is_ok()
                            && let Some(ev) = app
                                .shell
                                .doc
                                .script()
                                .events_section()
                                .and_then(|s| s.get_event(act))
                        {
                            let eff = app
                                .shell
                                .doc
                                .effective_event_text(act)
                                .unwrap_or_else(|| ev.text())
                                .to_owned();
                            app.shell.grid.sync_row_text_only(act, ev, &eff);
                            if app.shell.grid.filter.is_active() {
                                app.shell.grid.apply_quick_filter_with_text_override(
                                    app.shell.doc.script(),
                                    app.shell.doc.amended_text_line(),
                                );
                            }
                            let g_act = app.shell.grid.model.active_row();
                            let g_sel = app.shell.grid.model.selected_indices();
                            if g_act != app.shell.doc.active_line()
                                || g_sel.as_slice() != app.shell.doc.selection()
                            {
                                app.shell.doc.set_selection(g_act, &g_sel);
                                app.shell.editbox.invalidate_cache();
                            }
                        }
                        if rng.gen_bool() {
                            let _ = app.shell.doc.flush_amend();
                            expect_undo_roundtrip = true;
                        }
                    }
                }
                // 58..63: EditBox style / comment / layer / margin metadata edit
                58..=62 => {
                    op_name = "editbox_metadata";
                    if let Some(act) = app.shell.doc.active_line()
                        && let Some(ev) = app
                            .shell
                            .doc
                            .script()
                            .events_section()
                            .and_then(|s| s.get_event(act))
                            .cloned()
                    {
                        let mut after = ev.clone();
                        match rng.gen_range(4) {
                            0 => {
                                after.set_kind(if ev.kind() == EventKind::Dialogue {
                                    EventKind::Comment
                                } else {
                                    EventKind::Dialogue
                                });
                            }
                            1 => after.set_style(if ev.style() == "Sign" {
                                "Default".to_owned()
                            } else {
                                "Sign".to_owned()
                            }),
                            2 => after.set_layer((ev.layer() + 1) % 4),
                            _ => after.set_margin_l((ev.margin_l() + 10) % 50),
                        }
                        let cmd = EditCommand::ModifyEvent {
                            index: act,
                            before: Box::new(ev),
                            after: Box::new(after),
                        };
                        if app
                            .shell
                            .doc
                            .commit("editbox meta", cmd, CommitType::EVERYTHING)
                            .is_ok()
                        {
                            app.sync_ui_from_doc();
                        }
                        expect_undo_roundtrip = true;
                    }
                }
                // 63..68: EditBox Time-mode & Frame-mode timing edits (amend_time + commit)
                63..=67 => {
                    op_name = "editbox_time_or_frame_edit";
                    if let Some(act) = app.shell.doc.active_line() {
                        let tc = app.shell.playback.as_ref().map_or_else(
                            || Timecodes::from_cfr(24_000, 1_001).expect("cfr"),
                            |pb| pb.timecodes().clone(),
                        );
                        let (s_cs, e_cs) = if rng.gen_bool() {
                            let sf = rng.gen_u32(120);
                            let ef = sf + rng.gen_u32(40);
                            (
                                tc.frame_to_time_cs(sf, TimeType::Start),
                                tc.frame_to_time_cs(ef, TimeType::End),
                            )
                        } else {
                            let s = rng.gen_u32(400) * 5;
                            let e = s + 20 + rng.gen_u32(200);
                            (s, e)
                        };
                        if let Some(ev) = app
                            .shell
                            .doc
                            .script()
                            .events_section()
                            .and_then(|s| s.get_event(act))
                        {
                            let cmd =
                                EditCommand::ModifyEventTimes(vec![ass_core::EventTimeChange {
                                    index: act,
                                    before_start: ev.start(),
                                    before_end: ev.end(),
                                    after_start: AssTime::from_cs(s_cs),
                                    after_end: AssTime::from_cs(e_cs.max(s_cs)),
                                }]);
                            if app
                                .shell
                                .doc
                                .commit("editbox timing", cmd, CommitType::TIMES)
                                .is_ok()
                            {
                                app.sync_ui_from_doc();
                            }
                            expect_undo_roundtrip = true;
                        }
                    }
                }
                // 68..74: Audio selection drag + commit OR KaraokeCommit (including end widening)
                68..=73 => {
                    if rng.gen_bool() {
                        op_name = "audio_drag_commit";
                        if app.shell.doc.active_line().is_some() {
                            let s_ms = i64::from(rng.gen_u32(200)) * 50;
                            let e_ms = s_ms + 300 + i64::from(rng.gen_u32(100)) * 20;
                            app.shell.audio.active_selection = TimeRangeMs {
                                start_ms: s_ms,
                                end_ms: e_ms,
                            };
                            app.shell.audio.auto_commit = rng.gen_bool();
                            let _ = app.execute_command("audio/commit");
                            expect_undo_roundtrip = true;
                        }
                    } else {
                        op_name = "audio_karaoke_commit";
                        if let Some(act) = app.shell.doc.active_line()
                            && let Some(ev) = app
                                .shell
                                .doc
                                .script()
                                .events_section()
                                .and_then(|s| s.get_event(act))
                                .cloned()
                        {
                            let mut k = ui_audio::KaraokeTimingController::from_event(act, &ev);
                            let n_b = k.syllable_count();
                            if n_b > 0 {
                                let new_end = i64::from(ev.end().as_cs()) * 10 + 400;
                                if k.begin_drag_boundary(n_b).is_ok() {
                                    let _ =
                                        k.update_drag_boundary_shift(new_end, &[], 0, true, true);
                                    k.end_drag_boundary();
                                }
                                app.shell.karaoke = Some(k);
                                app.shell.last_audio_action = Some(AudioPanelAction::KaraokeCommit);
                            }
                        }
                    }
                }
                // 74..80: Video frame step / keyframe jump / line jump / JumpTo frame
                74..=79 => match rng.gen_range(7) {
                    0 => {
                        op_name = "video/frame/next";
                        app.shell
                            .pending_commands
                            .push("video/frame/next".to_owned());
                    }
                    1 => {
                        op_name = "video/frame/prev";
                        app.shell
                            .pending_commands
                            .push("video/frame/prev".to_owned());
                    }
                    2 => {
                        op_name = "video/frame/next/keyframe";
                        app.shell
                            .pending_commands
                            .push("video/frame/next/keyframe".to_owned());
                    }
                    3 => {
                        op_name = "video/frame/prev/keyframe";
                        app.shell
                            .pending_commands
                            .push("video/frame/prev/keyframe".to_owned());
                    }
                    4 => {
                        op_name = "video/jump/start";
                        let _ = app.execute_command("video/jump/start");
                    }
                    5 => {
                        op_name = "video/jump/end";
                        let _ = app.execute_command("video/jump/end");
                    }
                    _ => {
                        op_name = "dialog/jump_to/apply";
                        app.shell.dialogs.models.jump_to.mode = JumpToMode::Frame;
                        app.shell.dialogs.models.jump_to.frame = rng.gen_u32(200);
                        let _ = app.execute_command("dialog/jump_to/apply");
                    }
                },
                // 80..86: Visual tool drag (Drag or Perspective) + DragEnd OR mid-drag Undo!
                80..=85 => {
                    if app.shell.doc.active_line().is_some() {
                        let use_persp = rng.gen_bool();
                        let tool = if use_persp {
                            ActiveVisualTool::Perspective
                        } else {
                            ActiveVisualTool::Drag
                        };
                        app.shell.video.active_tool = tool;
                        app.shell
                            .video
                            .overlay
                            .pending_events
                            .push(VisualOverlayEvent::DragBegin { tool });
                        if use_persp {
                            app.shell.video.overlay.pending_events.push(
                                VisualOverlayEvent::Perspective {
                                    quad: [
                                        [780.0, 400.0],
                                        [1120.0, 420.0],
                                        [1100.0, 620.0],
                                        [800.0, 600.0],
                                    ],
                                    half_w: 140.0,
                                    half_h: 80.0,
                                },
                            );
                        } else {
                            app.shell.video.overlay.pending_events.push(
                                VisualOverlayEvent::DragPos {
                                    dx: 25.0,
                                    dy: -15.0,
                                    move_target: OverlayMoveTarget::Both,
                                },
                            );
                        }
                        app_core::visual_tools_bridge::sync_video_overlay_from_doc(&mut app);
                        app_core::visual_tools_bridge::process_pending_visual_events(&mut app);
                        app.media_post_show(&egui_ctx, &clock);
                        assert_all_invariants(&app, seed, step, "visual_mid_drag", true);

                        if rng.gen_bool() && app.shell.doc.can_undo() {
                            // Mid-drag Undo -> MUST cancel active drag cleanly!
                            op_name = "visual_mid_drag_undo";
                            let _ = app.execute_command("edit/undo");
                            app.shell
                                .video
                                .overlay
                                .pending_events
                                .push(VisualOverlayEvent::DragEnd { tool });
                            app_core::visual_tools_bridge::process_pending_visual_events(&mut app);
                        } else {
                            op_name = if use_persp {
                                "visual_perspective_commit"
                            } else {
                                "visual_drag_commit"
                            };
                            app.shell
                                .video
                                .overlay
                                .pending_events
                                .push(VisualOverlayEvent::DragEnd { tool });
                            app_core::visual_tools_bridge::process_pending_visual_events(&mut app);
                            expect_undo_roundtrip = true;
                        }
                    }
                }
                // 86..93: Dialog ops (Shift Times frames, TPP, Clean Text, Normalize tone marks,
                // Select Overlaps, Select by Style)
                86..=92 => match rng.gen_range(6) {
                    0 => {
                        op_name = "dialog/shift_times/apply";
                        let st = &mut app.shell.dialogs.models.shift_times;
                        st.mode = ShiftModeKind::Frames;
                        st.frames = rng.gen_u32(3);
                        st.direction = if rng.gen_bool() {
                            ShiftDirectionKind::Forward
                        } else {
                            ShiftDirectionKind::Backward
                        };
                        st.target = ShiftTargetKind::Both;
                        st.affect = if app.shell.doc.selection().is_empty() {
                            ShiftAffectKind::All
                        } else {
                            ShiftAffectKind::Selected
                        };
                        let _ = app.execute_command("dialog/shift_times/apply");
                        expect_undo_roundtrip = true;
                    }
                    1 => {
                        op_name = "dialog/tpp/apply";
                        let tpp = &mut app.shell.dialogs.models.tpp;
                        tpp.enable_keyframes = true;
                        tpp.kf_start_before_ms = 150;
                        tpp.kf_start_after_ms = 150;
                        tpp.kf_end_before_ms = 150;
                        tpp.kf_end_after_ms = 150;
                        let _ = app.execute_command("dialog/tpp/apply");
                        expect_undo_roundtrip = true;
                    }
                    2 => {
                        op_name = "hlouis/clean_whitespace";
                        app.shell.execute_command("hlouis/clean_whitespace");
                        app.shell.dialogs.open = None;
                        let _ = app.execute_command("hlouis/clean_whitespace");
                        expect_undo_roundtrip = true;
                    }
                    3 => {
                        op_name = "normalize_tone_marks";
                        app.shell.settings.spellcheck.tone_style = if rng.gen_bool() {
                            "modern".to_owned()
                        } else {
                            "traditional".to_owned()
                        };
                        let _ = app.shell.normalize_tone_marks_command(false);
                        expect_undo_roundtrip = true;
                    }
                    4 => {
                        op_name = "automation/select_overlaps";
                        let _ = app.execute_command("automation/select_overlaps");
                    }
                    _ => {
                        op_name = "hlouis/select_by_style";
                        app.shell.execute_command("hlouis/select_by_style");
                    }
                },
                // 93..98: Undo / Redo
                93..=97 => {
                    if rng.gen_bool() {
                        op_name = "edit/undo";
                        let _ = app.execute_command("edit/undo");
                    } else {
                        op_name = "edit/redo";
                        let _ = app.execute_command("edit/redo");
                    }
                }
                // 98..100: new_script (rare reset)
                _ => {
                    op_name = "new_script";
                    app.new_script();
                }
            }

            // Always run a post-show transport sync so queued shell commands / audio actions /
            // video markers / visual events settle cleanly.
            app.media_post_show(&egui_ctx, &clock);
            assert_all_invariants(&app, seed, step, op_name, false);

            // Verify exact Undo -> Redo roundtrip + flush_amend consistency periodically on edits!
            if expect_undo_roundtrip && step % 3 == 0 {
                assert_flush_and_undo_redo_roundtrip(
                    &mut app, &egui_ctx, &clock, seed, step, op_name,
                );
            }
        }
    }
}
