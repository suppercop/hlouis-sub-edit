//! End-to-end integration tests for all 6 P11 Aegisub-fork tools.

use app_core::EditorApp;
use ass_core::{ScriptFile, parse_ass, serialize_ass};
use ui_audio::SpectrumFreqScale;
use ui_video::{ActiveVisualTool, VectorClipMode, VisualOverlayEvent};

fn app_with_script(src: &str) -> EditorApp {
    EditorApp::new_without_demo_media(parse_ass(src).value)
}

#[test]
fn p11_line_folding_roundtrips_extradata_and_skips_folded_lines() {
    let src = concat!(
        "[Script Info]\nScriptType: v4.00+\n\n",
        "[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n",
        "Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,Line 0\n",
        "Dialogue: 0,0:00:02.00,0:00:03.00,Default,,0,0,0,,Line 1\n",
        "Dialogue: 0,0:00:03.00,0:00:04.00,Default,,0,0,0,,Line 2\n",
        "Dialogue: 0,0:00:04.00,0:00:05.00,Default,,0,0,0,,Line 3\n",
        "Dialogue: 0,0:00:05.00,0:00:06.00,Default,,0,0,0,,Line 4\n",
    );
    let mut app = app_with_script(src);
    assert_eq!(app.shell.grid.model.visible_row_count(), 5);

    // Select lines 1..=3 and create a collapsed fold.
    app.shell.grid.model.set_selection(Some(1), &[1, 2, 3]);
    app.execute_command("grid/fold/create")
        .expect("create fold");
    assert_eq!(app.shell.grid.model.visible_row_count(), 3); // 0, 1, 4

    // Next/Prev line navigation skips folded lines 2 & 3.
    app.shell.doc.set_selection(Some(1), &[1]);
    app.execute_command("grid/line/next").expect("next line");
    assert_eq!(app.shell.doc.active_line(), Some(4));
    app.execute_command("grid/line/prev").expect("prev line");
    assert_eq!(app.shell.doc.active_line(), Some(1));

    // Serialized ASS contains [Aegisub Extradata] + _aegi_folddata and round-trips on reload.
    let saved = serialize_ass(app.shell.doc.script());
    assert!(saved.contains("[Aegisub Extradata]"));
    assert!(saved.contains("_aegi_folddata"));

    let reloaded = app_with_script(&saved);
    assert_eq!(reloaded.shell.grid.model.folds().len(), 1);
    assert_eq!(reloaded.shell.grid.model.visible_row_count(), 3);
}

#[test]
fn p11_quick_filter_toggle_and_overlaps_filter() {
    let src = concat!(
        "[Script Info]\nScriptType: v4.00+\n\n",
        "[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n",
        "Dialogue: 0,0:00:01.00,0:00:04.00,Default,Alice,0,0,0,,Hello\n",
        "Dialogue: 0,0:00:02.00,0:00:05.00,Sign,Bob,0,0,0,,Sign text\n",
        "Dialogue: 0,0:00:10.00,0:00:12.00,Default,Alice,0,0,0,,Later\n",
    );
    let mut app = app_with_script(src);
    assert!(!app.shell.grid.filter.open);
    app.execute_command("grid/filter/toggle")
        .expect("toggle filter");
    assert!(app.shell.grid.filter.open);

    app.shell.grid.filter.overlaps_only = true;
    app.shell.grid.apply_quick_filter(app.shell.doc.script());
    assert_eq!(app.shell.grid.model.visible_row_count(), 2);

    app.shell.grid.filter.clear();
    app.shell.grid.apply_quick_filter(app.shell.doc.script());
    assert_eq!(app.shell.grid.model.visible_row_count(), 3);
}

#[test]
fn p11_perspective_tool_and_vector_clip_mode_commands() {
    let src = concat!(
        "[Script Info]\nScriptType: v4.00+\nPlayResX: 1920\nPlayResY: 1080\n\n",
        "[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n",
        "Dialogue: 0,0:00:01.00,0:00:03.00,Default,,0,0,0,,Sign\n",
    );
    let mut app = app_with_script(src);

    // Vector clip hotkey-bindable commands switch modes cleanly.
    for (cmd, want) in [
        ("tool/visual/vector_clip/drag", VectorClipMode::Drag),
        ("tool/visual/vector_clip/line", VectorClipMode::Line),
        ("tool/visual/vector_clip/bezier", VectorClipMode::Bicubic),
        ("tool/visual/vector_clip/convert", VectorClipMode::Convert),
        ("tool/visual/vector_clip/insert", VectorClipMode::Insert),
        ("tool/visual/vector_clip/delete", VectorClipMode::Remove),
        ("tool/visual/vector_clip/freehand", VectorClipMode::Freehand),
        (
            "tool/visual/vector_clip/freehand_smooth",
            VectorClipMode::FreehandSmooth,
        ),
    ] {
        app.execute_command(cmd).expect(cmd);
        assert_eq!(app.shell.video.active_tool, ActiveVisualTool::VectorClip);
        assert_eq!(app.shell.video.vclip_mode, want);
    }

    // Perspective tool command + quad drag writes ASS perspective tags and undoes cleanly.
    app.execute_command("tool/visual/perspective")
        .expect("perspective tool");
    assert_eq!(app.shell.video.active_tool, ActiveVisualTool::Perspective);

    app.shell
        .video
        .overlay
        .pending_events
        .push(VisualOverlayEvent::DragBegin {
            tool: ActiveVisualTool::Perspective,
        });
    app.shell
        .video
        .overlay
        .pending_events
        .push(VisualOverlayEvent::Perspective {
            quad: [
                [740.0, 380.0],
                [1120.0, 410.0],
                [1240.0, 690.0],
                [680.0, 640.0],
            ],
            half_w: 200.0,
            half_h: 100.0,
        });
    app.shell
        .video
        .overlay
        .pending_events
        .push(VisualOverlayEvent::DragEnd {
            tool: ActiveVisualTool::Perspective,
        });
    app_core::visual_tools_bridge::process_pending_visual_events(&mut app);

    let text = app
        .shell
        .doc
        .effective_event_text(0)
        .expect("line 0 text")
        .to_owned();
    for tag in [
        r"\pos(", r"\org(", r"\frx", r"\fry", r"\frz", r"\fscx", r"\fscy", r"\fax",
    ] {
        assert!(text.contains(tag), "missing {tag} in {text}");
    }
    assert!(app.shell.doc.undo().expect("undo").is_some());
    assert_eq!(app.shell.doc.effective_event_text(0), Some("Sign"));
}

#[test]
fn p11_settings_wire_undo_budget_and_spectrum_freq_scale() {
    let mut app = EditorApp::new_without_demo_media(ScriptFile::new_default());
    app.shell.settings.general.undo_memory_mb = 64;
    app.shell.settings.audio.spectrum_freq_scale = 2; // Mel
    app.apply_settings_to_shell();
    assert_eq!(app.shell.doc.undo_max_bytes(), 64 * 1024 * 1024);
    assert_eq!(app.shell.audio.spectrum_freq_scale, SpectrumFreqScale::Mel);
}
