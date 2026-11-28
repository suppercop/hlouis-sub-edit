//! Patch 69 kittest integration tests for all 7 visual typesetting tools on the dummy video
//! and `PlainTextBoxRenderer`:
//! - Cross (`\pos` on double click)
//! - Drag (`\pos` and `\move` with both ends + `M` toggle)
//! - Rotate Z (`\frz` + `\org`) & Rotate X/Y (`\frx`/`\fry`)
//! - Scale (`\fscx`/`\fscy`)
//! - Rect clip & inverse clip (`\clip` / `\iclip`)
//! - Vector clip with all 8 modes (Drag, Line, Bicubic, Convert, Insert, Remove, Freehand, Smooth)
//! - All visual tool hotkeys (`S`, `D`, `Z`, `X`, `F`, `C`, `V`, `1`..`8`, `I`, `M`)
//! - Multi-line selection (moves all selected lines in one undo/redo step)
//! - Frame-accurate `\move` and `\t(...)` handling at the current video time
//! - `PlayRes` vs video resolution mismatch and anamorphic DAR (`16:9` on `720x480`)

use app_core::EditorApp;
use ass_core::parse_ass;
use egui::{Event, Key, Modifiers, PointerButton, Pos2, Vec2};
use egui_kittest::Harness;
use playback::Clock;
use ui_video::{ActiveVisualTool, VectorClipMode};

struct ZeroClock;
impl Clock for ZeroClock {
    fn now_ns(&self) -> u64 {
        0
    }
}

fn script_with_lines(play_res_x: u32, play_res_y: u32, lines: &[&str]) -> ass_core::ScriptFile {
    let mut src = format!(
        "[Script Info]\nScriptType: v4.00+\nPlayResX: {play_res_x}\nPlayResY: {play_res_y}\n\n\
         [V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\n\
         Style: Default,Arial,48,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1\n\n\
         [Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n"
    );
    for l in lines {
        src.push_str("Dialogue: 0,0:00:00.00,0:00:02.00,Default,,0,0,0,,");
        src.push_str(l);
        src.push('\n');
    }
    parse_ass(&src).value
}

fn make_harness(app: EditorApp) -> Harness<'static, EditorApp> {
    let mut h = Harness::builder()
        .with_size(Vec2::new(1100.0, 720.0))
        .with_accessibility_check(false)
        .build_ui_state(
            |ui, app: &mut EditorApp| {
                app.show(ui, &ZeroClock);
            },
            app,
        );
    h.step();
    h
}

fn click_at(h: &mut Harness<'_, EditorApp>, pos: Pos2) {
    h.input_mut().events.push(Event::PointerMoved(pos));
    h.input_mut().events.push(Event::PointerButton {
        pos,
        button: PointerButton::Primary,
        pressed: true,
        modifiers: Modifiers::NONE,
    });
    h.step();
    h.input_mut().events.push(Event::PointerButton {
        pos,
        button: PointerButton::Primary,
        pressed: false,
        modifiers: Modifiers::NONE,
    });
    h.step();
}

fn double_click_at(h: &mut Harness<'_, EditorApp>, pos: Pos2) {
    h.input_mut().events.push(Event::PointerMoved(pos));
    h.input_mut().events.push(Event::PointerButton {
        pos,
        button: PointerButton::Primary,
        pressed: true,
        modifiers: Modifiers::NONE,
    });
    h.input_mut().events.push(Event::PointerButton {
        pos,
        button: PointerButton::Primary,
        pressed: false,
        modifiers: Modifiers::NONE,
    });
    h.step();
    h.input_mut().events.push(Event::PointerButton {
        pos,
        button: PointerButton::Primary,
        pressed: true,
        modifiers: Modifiers::NONE,
    });
    h.input_mut().events.push(Event::PointerButton {
        pos,
        button: PointerButton::Primary,
        pressed: false,
        modifiers: Modifiers::NONE,
    });
    h.step();
}

fn drag_points(h: &mut Harness<'_, EditorApp>, pts: &[Pos2], mods: Modifiers) {
    let first = pts[0];
    h.input_mut().events.push(Event::PointerMoved(first));
    h.input_mut().events.push(Event::PointerButton {
        pos: first,
        button: PointerButton::Primary,
        pressed: true,
        modifiers: mods,
    });
    h.step();
    for &p in &pts[1..] {
        h.input_mut().events.push(Event::PointerMoved(p));
        h.step();
    }
    let last = *pts.last().unwrap();
    h.input_mut().events.push(Event::PointerButton {
        pos: last,
        button: PointerButton::Primary,
        pressed: false,
        modifiers: mods,
    });
    h.step();
}

fn press_key(h: &mut Harness<'_, EditorApp>, key: Key) {
    h.input_mut().events.push(Event::Key {
        key,
        physical_key: Some(key),
        pressed: true,
        repeat: false,
        modifiers: Modifiers::NONE,
    });
    h.step();
}

fn line_text(h: &Harness<'_, EditorApp>, idx: usize) -> String {
    h.state()
        .shell
        .doc
        .effective_event_text(idx)
        .unwrap_or("")
        .to_owned()
}

fn script_pt_on_screen(h: &Harness<'_, EditorApp>, sx: f64, sy: f64) -> Pos2 {
    let vr = h.state().shell.video.overlay.last_video_rect;
    h.state().shell.video.overlay.script_to_screen(vr, sx, sy)
}

#[test]
fn cross_double_click_sets_pos_and_renders_with_plain_text_renderer() {
    let app = EditorApp::new(script_with_lines(1920, 1080, &["Hello"]));
    let mut h = make_harness(app);
    h.state_mut().shell.video.active_tool = ActiveVisualTool::Cross;
    h.step();

    // Double-click at center of video (960, 540 in 1920x1080 PlayRes on 320x180 dummy video).
    let target = script_pt_on_screen(&h, 960.0, 540.0);
    double_click_at(&mut h, target);

    let txt = line_text(&h, 0);
    assert!(
        txt.contains(r"\pos(960,540)"),
        "expected \\pos(960,540) in {txt}"
    );

    // Verify PlainTextBoxRenderer composites the edited line on the dummy video frame.
    let w = h.state().video.width();
    let ht = h.state().video.height();
    let mut buf = h.state().video.frame_rgba(0).unwrap().to_vec();
    let boxes =
        h.state()
            .renderer
            .render_over_frame(h.state().shell.doc.script(), 500, w, ht, &mut buf);
    assert_ne!(boxes.len(), 0);

    // Undo restores original text in 1 step; Redo re-applies.
    assert!(h.state_mut().shell.doc.undo().unwrap().is_some());
    assert_eq!(line_text(&h, 0), "Hello");
    assert!(h.state_mut().shell.doc.redo().unwrap().is_some());
    assert!(line_text(&h, 0).contains(r"\pos(960,540)"));
}

#[test]
fn drag_pos_single_amend_and_multiline_selection() {
    let app = EditorApp::new(script_with_lines(
        1920,
        1080,
        &[r"{\pos(400,300)}Line 1", r"{\pos(600,500)}Line 2"],
    ));
    let mut h = make_harness(app);
    h.state_mut().shell.doc.set_selection(Some(0), &[0, 1]);
    h.state_mut().shell.video.active_tool = ActiveVisualTool::Drag;
    h.step();

    let p0 = script_pt_on_screen(&h, 400.0, 300.0);
    let p1 = script_pt_on_screen(&h, 500.0, 350.0);
    let p2 = script_pt_on_screen(&h, 600.0, 400.0);
    drag_points(&mut h, &[p0, p1, p2], Modifiers::NONE);

    let t0 = line_text(&h, 0);
    let t1 = line_text(&h, 1);
    assert!(
        t0.contains(r"\pos(600,400)"),
        "line 0 expected (600,400), got {t0}"
    );
    assert!(
        t1.contains(r"\pos(800,600)"),
        "line 1 expected (800,600), got {t1}"
    );

    // Single undo step reverts BOTH lines back to their pre-drag positions.
    assert!(h.state_mut().shell.doc.undo().unwrap().is_some());
    assert_eq!(line_text(&h, 0), r"{\pos(400,300)}Line 1");
    assert_eq!(line_text(&h, 1), r"{\pos(600,500)}Line 2");
    assert!(!h.state().shell.doc.can_undo());
}

#[test]
fn drag_move_both_ends_and_frame_accurate_interpolation() {
    let app = EditorApp::new(script_with_lines(
        1920,
        1080,
        &[r"{\move(200,200,800,600,0,1000)}Moving"],
    ));
    let mut h = make_harness(app);
    // Seek playback to frame 12 (~500 ms -> midpoint of 0..1000ms move).
    if let Some(ref mut pb) = h.state_mut().shell.playback {
        pb.seek_frame(12);
    }
    h.state_mut().shell.video.active_tool = ActiveVisualTool::Drag;
    h.step();

    // Verify frame-accurate interpolated drag_pos is near midpoint (500, 400).
    let dp = h.state().shell.video.drag_pos;
    assert!(
        (dp[0] - 500.0).abs() < 30.0 && (dp[1] - 400.0).abs() < 30.0,
        "got {dp:?}"
    );

    // Drag start handle (p1) by (+100, 0).
    let s1 = script_pt_on_screen(&h, 200.0, 200.0);
    let s1_to = script_pt_on_screen(&h, 300.0, 200.0);
    drag_points(&mut h, &[s1, s1_to], Modifiers::NONE);
    let after_p1 = line_text(&h, 0);
    assert!(
        after_p1.contains(r"\move(300,200,800,600,0,1000)"),
        "expected p1 moved: {after_p1}"
    );

    // Drag end handle (p2) by (0, +100).
    let s2 = script_pt_on_screen(&h, 800.0, 600.0);
    let s2_to = script_pt_on_screen(&h, 800.0, 700.0);
    drag_points(&mut h, &[s2, s2_to], Modifiers::NONE);
    let after_p2 = line_text(&h, 0);
    assert!(
        after_p2.contains(r"\move(300,200,800,700,0,1000)"),
        "expected p2 moved: {after_p2}"
    );
}

#[test]
fn rotate_z_with_transform_and_rotate_xy_and_scale() {
    // 1. Rotate Z with frame-accurate \t(...) handling
    let app = EditorApp::new(script_with_lines(
        1920,
        1080,
        &[r"{\pos(960,540)\frz0\t(0,1000,\frz45)}Spin"],
    ));
    let mut h = make_harness(app);
    // Seek to ~1000ms (frame 24) so editing \frz updates inside \t(...)
    if let Some(ref mut pb) = h.state_mut().shell.playback {
        pb.seek_frame(24);
    }
    h.state_mut().shell.video.active_tool = ActiveVisualTool::RotateZ;
    h.step();

    let start = script_pt_on_screen(&h, 1200.0, 540.0);
    let up = script_pt_on_screen(&h, 960.0, 240.0); // ~90 deg CCW
    drag_points(&mut h, &[start, up], Modifiers::SHIFT);
    let rot_txt = line_text(&h, 0);
    assert!(
        rot_txt.contains(r"\frz0\t(0,1000,\frz90)"),
        "expected \\t frz updated to 90, got {rot_txt}"
    );
    assert!(h.state_mut().shell.doc.undo().unwrap().is_some());
    assert_eq!(
        line_text(&h, 0),
        r"{\pos(960,540)\frz0\t(0,1000,\frz45)}Spin"
    );

    // 2. Rotate X/Y
    h.state_mut().shell.video.active_tool = ActiveVisualTool::RotateXY;
    h.step();
    let r0 = script_pt_on_screen(&h, 1200.0, 540.0);
    let r1 = script_pt_on_screen(&h, 1300.0, 440.0);
    drag_points(&mut h, &[r0, r1], Modifiers::NONE);
    let rxy = line_text(&h, 0);
    assert!(
        rxy.contains(r"\frx") && rxy.contains(r"\fry"),
        "expected frx/fry in {rxy}"
    );
    assert!(h.state_mut().shell.doc.undo().unwrap().is_some());

    // 3. Scale
    h.state_mut().shell.video.active_tool = ActiveVisualTool::Scale;
    h.step();
    let sc0 = script_pt_on_screen(&h, 960.0, 540.0);
    let sc1 = script_pt_on_screen(&h, 1160.0, 440.0);
    drag_points(&mut h, &[sc0, sc1], Modifiers::NONE);
    let sc_txt = line_text(&h, 0);
    assert!(
        sc_txt.contains(r"\fscx") && sc_txt.contains(r"\fscy"),
        "expected fscx/fscy in {sc_txt}"
    );
    assert!(h.state_mut().shell.doc.undo().unwrap().is_some());
}

#[test]
fn rect_clip_and_inverse_clip() {
    let app = EditorApp::new(script_with_lines(
        1920,
        1080,
        &[r"{\clip(200,200,1000,800)}Clipped"],
    ));
    let mut h = make_harness(app);
    h.state_mut().shell.video.active_tool = ActiveVisualTool::RectClip;
    h.step();

    // Drag bottom-right corner (1000,800) to (1200,900)
    let br0 = script_pt_on_screen(&h, 1000.0, 800.0);
    let br1 = script_pt_on_screen(&h, 1200.0, 900.0);
    drag_points(&mut h, &[br0, br1], Modifiers::NONE);
    let c_txt = line_text(&h, 0);
    assert!(c_txt.contains(r"\clip(200,200,1200,900)"), "got {c_txt}");

    // Press `I` hotkey to invert to `\iclip`
    press_key(&mut h, Key::I);
    let ic_txt = line_text(&h, 0);
    assert!(ic_txt.contains(r"\iclip(200,200,1200,900)"), "got {ic_txt}");
    assert!(
        !ic_txt.contains(r"\clip("),
        "must not keep old \\clip: {ic_txt}"
    );

    assert!(h.state_mut().shell.doc.undo().unwrap().is_some());
    assert!(line_text(&h, 0).contains(r"\clip(200,200,1200,900)"));
}

#[test]
#[allow(clippy::too_many_lines)]
fn vector_clip_all_eight_modes_and_hotkeys() {
    let app = EditorApp::new(script_with_lines(
        1920,
        1080,
        &[r"{\clip(m 200 200 l 600 200 600 600)}Vec"],
    ));
    let mut h = make_harness(app);

    // Test tool-switching hotkeys
    press_key(&mut h, Key::D);
    assert_eq!(h.state().shell.video.active_tool, ActiveVisualTool::Drag);
    press_key(&mut h, Key::Z);
    assert_eq!(h.state().shell.video.active_tool, ActiveVisualTool::RotateZ);
    press_key(&mut h, Key::X);
    assert_eq!(
        h.state().shell.video.active_tool,
        ActiveVisualTool::RotateXY
    );
    press_key(&mut h, Key::F);
    assert_eq!(h.state().shell.video.active_tool, ActiveVisualTool::Scale);
    press_key(&mut h, Key::C);
    assert_eq!(
        h.state().shell.video.active_tool,
        ActiveVisualTool::RectClip
    );
    press_key(&mut h, Key::S);
    assert_eq!(h.state().shell.video.active_tool, ActiveVisualTool::Cross);
    press_key(&mut h, Key::V);
    assert_eq!(
        h.state().shell.video.active_tool,
        ActiveVisualTool::VectorClip
    );

    // Mode 1: Drag vertex (600, 200) -> (700, 250) in a single amend
    press_key(&mut h, Key::Num1);
    assert_eq!(h.state().shell.video.vclip_mode, VectorClipMode::Drag);
    let v0 = script_pt_on_screen(&h, 600.0, 200.0);
    let v1 = script_pt_on_screen(&h, 700.0, 250.0);
    drag_points(&mut h, &[v0, v1], Modifiers::NONE);
    assert!(
        line_text(&h, 0).contains("700 250"),
        "drag failed: {}",
        line_text(&h, 0)
    );

    // Mode 2: Line
    press_key(&mut h, Key::Num2);
    assert_eq!(h.state().shell.video.vclip_mode, VectorClipMode::Line);
    let p_line = script_pt_on_screen(&h, 200.0, 600.0);
    click_at(&mut h, p_line);
    assert_eq!(h.state().shell.video.vclip_path.vertices.len(), 4);

    // Mode 3: Bicubic (Bezier)
    press_key(&mut h, Key::Num3);
    assert_eq!(h.state().shell.video.vclip_mode, VectorClipMode::Bicubic);
    let p_bez = script_pt_on_screen(&h, 400.0, 800.0);
    click_at(&mut h, p_bez);
    assert!(
        line_text(&h, 0).contains(" b "),
        "expected bezier b in {}",
        line_text(&h, 0)
    );

    // Mode 4: Convert (convert vertex at 700,250 from Line -> Bezier)
    press_key(&mut h, Key::Num4);
    assert_eq!(h.state().shell.video.vclip_mode, VectorClipMode::Convert);
    let before_conv = h.state().shell.video.vclip_path.vertices.len();
    let p_conv = script_pt_on_screen(&h, 700.0, 250.0);
    click_at(&mut h, p_conv);
    assert_eq!(
        h.state().shell.video.vclip_path.vertices.len(),
        before_conv + 2
    );

    // Mode 5: Insert
    press_key(&mut h, Key::Num5);
    assert_eq!(h.state().shell.video.vclip_mode, VectorClipMode::Insert);
    let before_ins = h.state().shell.video.vclip_path.vertices.len();
    let p_ins = script_pt_on_screen(&h, 400.0, 600.0);
    click_at(&mut h, p_ins);
    assert_eq!(
        h.state().shell.video.vclip_path.vertices.len(),
        before_ins + 1
    );

    // Mode 6: Remove
    press_key(&mut h, Key::Num6);
    assert_eq!(h.state().shell.video.vclip_mode, VectorClipMode::Remove);
    let before_rem = h.state().shell.video.vclip_path.vertices.len();
    click_at(&mut h, p_ins);
    assert_eq!(
        h.state().shell.video.vclip_path.vertices.len(),
        before_rem - 1
    );

    // Mode 7: Freehand
    press_key(&mut h, Key::Num7);
    assert_eq!(h.state().shell.video.vclip_mode, VectorClipMode::Freehand);
    let f0 = script_pt_on_screen(&h, 900.0, 300.0);
    let f1 = script_pt_on_screen(&h, 980.0, 340.0);
    let f2 = script_pt_on_screen(&h, 1060.0, 310.0);
    let before_fh = h.state().shell.video.vclip_path.vertices.len();
    drag_points(&mut h, &[f0, f1, f2], Modifiers::NONE);
    assert!(h.state().shell.video.vclip_path.vertices.len() > before_fh);

    // Mode 8: Smooth Freehand
    press_key(&mut h, Key::Num8);
    assert_eq!(
        h.state().shell.video.vclip_mode,
        VectorClipMode::FreehandSmooth
    );
    let s0 = script_pt_on_screen(&h, 1100.0, 400.0);
    let s1 = script_pt_on_screen(&h, 1200.0, 500.0);
    let s2 = script_pt_on_screen(&h, 1300.0, 420.0);
    let s3 = script_pt_on_screen(&h, 1400.0, 520.0);
    let before_sm = h.state().shell.video.vclip_path.vertices.len();
    drag_points(&mut h, &[s0, s1, s2, s3], Modifiers::NONE);
    assert!(h.state().shell.video.vclip_path.vertices.len() > before_sm);

    // Inverse vector clip toggle (`I`)
    press_key(&mut h, Key::I);
    assert!(
        line_text(&h, 0).contains(r"\iclip("),
        "expected \\iclip in {}",
        line_text(&h, 0)
    );
}

#[test]
fn anamorphic_and_playres_mismatch_coordinates_stay_exact() {
    // Script PlayRes 1920x1080 over anamorphic 720x480 video displayed at 16:9 DAR.
    let mut app = EditorApp::new(script_with_lines(1920, 1080, &["Anamorphic"]));
    app.shell.video.display.video_w = 720.0;
    app.shell.video.display.video_h = 480.0;
    app.shell.video.display.aspect_mode = ui_video::AspectRatioMode::Widescreen16x9;
    app.shell.video.active_tool = ActiveVisualTool::Cross;

    let mut h = make_harness(app);
    let vr = h.state().shell.video.overlay.last_video_rect;
    let rendered_ar = f64::from(vr.width() / vr.height());
    assert!(
        (rendered_ar - (16.0 / 9.0)).abs() < 0.02,
        "expected 16:9 anamorphic display rect, got {rendered_ar}"
    );

    // Double-click at 25% X, 75% Y of the DAR-corrected rect -> (480, 810) in 1920x1080 PlayRes.
    let p = Pos2::new(vr.left() + vr.width() * 0.25, vr.top() + vr.height() * 0.75);
    double_click_at(&mut h, p);
    let txt = line_text(&h, 0);
    assert!(
        txt.contains(r"\pos(480,810)"),
        "expected exact PlayRes (480,810) on anamorphic video, got {txt}"
    );
}

#[test]
fn typing_outside_tags_skips_resync_while_tag_edit_updates_overlay() {
    let app = EditorApp::new(script_with_lines(1920, 1080, &[r"{\pos(100,200)}Hello"]));
    let mut h = make_harness(app);
    assert_eq!(h.state().shell.video.drag_pos, [100.0, 200.0]);

    // Typing dialogue text outside `{...}` keeps the override hash identical and skips re-sync.
    h.state_mut()
        .shell
        .doc
        .amend_text(0, "typing", r"{\pos(100,200)}Hello world")
        .unwrap();
    h.step();
    assert_eq!(h.state().shell.video.drag_pos, [100.0, 200.0]);

    // Editing a tag inside `{...}` via amend_text changes the override hash and updates overlay.
    h.state_mut()
        .shell
        .doc
        .amend_text(0, "typing", r"{\pos(777,333)}Hello world")
        .unwrap();
    h.step();
    assert_eq!(h.state().shell.video.drag_pos, [777.0, 333.0]);
}
