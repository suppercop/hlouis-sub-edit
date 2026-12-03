use app_core::{EditorApp, app_text_extents};
use ass_core::{EventKind, parse_ass};
use karaskel::TextExtents as _;
use std::fmt::Write as _;

/// Aegisub 3.5.1 `kara-templater.lua` rounding: `math.floor(v + 0.5)`.
fn aegisub_round(v: f64) -> i64 {
    #[allow(clippy::cast_possible_truncation)]
    let r = (v + 0.5).floor() as i64;
    r
}

/// Golden test for W6-H Item 3: verifies `EditorApp::execute_command("automation/kara_templater/apply")`
/// on the 100-line x two `{\k50}` syllables fixture using the app's real TrueType `FontTextExtents`
/// provider (`Ubuntu-Light` bundled via `egui::FontDefinitions::default()`), deriving exact expected
/// `\pos(x,y)` coordinates from Aegisub 3.5.1's `karaskel-auto4.lua` + `kara-templater.lua` math.
#[test]
fn aegisub_351_real_font_golden_100_lines_two_k50_syls_exact_pos() {
    let mut src = String::from(
        "[Script Info]\nScriptType: v4.00+\nPlayResX: 1920\nPlayResY: 1080\n\n\
         [V4+ Styles]\n\
         Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\n\
         Style: Default,Ubuntu-Light,40,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1\n\n\
         [Events]\n\
         Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n\
         Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template syl,!retime(\"syl\",0,0)!{\\pos($x,$y)}\n",
    );
    for i in 0..100u32 {
        let _ = writeln!(
            src,
            "Dialogue: 0,0:00:{:02}.00,0:00:{:02}.00,Default,,0,0,0,karaoke,{{\\k50}}Hello {{\\k50}}World",
            i % 58,
            (i % 58) + 1
        );
    }

    let script = parse_ass(&src).value;
    let style = script.styles().next().expect("Default style").clone();
    let provider = app_text_extents(&script);
    let face = provider
        .face_for("Ubuntu-Light")
        .expect("Ubuntu-Light real TrueType face must be loaded by app_text_extents");

    // Derive exact Aegisub 3.5.1 karaskel-auto4.lua + kara-templater.lua coordinates from real
    // OpenType table metrics (`head.unitsPerEm`, `OS/2.usWinAscent/usWinDescent`, `hmtx.advanceWidth`).
    let m_line = provider.extents(&style, "Hello World");
    let m_s1_body = provider.extents(&style, "Hello");
    let m_space = provider.extents(&style, " ");
    let m_s2_body = provider.extents(&style, "World");

    // Confirm proportional real glyph metrics (not fixed 0.55 * fontsize fallback).
    let fallback_w_s1 = 5.0 * 40.0 * 0.55;
    assert!(
        (m_s1_body.width - fallback_w_s1).abs() > 1.0,
        "expected real proportional Ubuntu-Light width, got {} (fallback={})",
        m_s1_body.width,
        fallback_w_s1
    );

    // Aegisub karaskel-auto4.lua (`preproc_line_pos`) for alignment=2 (bottom-center):
    //   line.center = res_x / 2 = 960.0
    //   line.left   = line.center - line.width / 2
    //   line.bottom = res_y - margin_v = 1070.0
    //   line.y      = line.bottom (an1..3 -> valign == "bottom")
    //   For each syl:
    //     syl.width  = text_extents(style, syl.text_spacestripped)
    //     syl.left   = curx + text_extents(style, syl.prespace)
    //     syl.center = syl.left + syl.width / 2
    //     curx      += prespacewidth + syl.width + postspacewidth
    //   syl[0] (""):       width=0, center=0 -> x = line.left
    //   syl[1] ("Hello "): body="Hello", postspace=" " -> center = m_s1_body.width / 2
    //   syl[2] ("World"):  left = m_s1_body.width + m_space.width -> center = left + m_s2_body.width / 2
    //   kara-templater.lua rounds $x and $y with `math.floor(v + 0.5)`.
    let line_left = 960.0 - m_line.width * 0.5;
    let line_bottom = 1080.0 - 10.0;
    let exp_y = aegisub_round(line_bottom);
    let exp_x0 = aegisub_round(line_left);
    let exp_x1 = aegisub_round(line_left + m_s1_body.width * 0.5);
    let exp_x2 = aegisub_round(line_left + m_s1_body.width + m_space.width + m_s2_body.width * 0.5);

    eprintln!(
        "\n=== REAL FONT GOLDEN (Ubuntu-Light, 40pt, 1920x1080, an2, mv=10) ===\n\
         unitsPerEm={}, ascent={}, descent={}, ext_lead={}\n\
         line_w={:.4}, line_h={:.4}, s1_body_w={:.4}, space_w={:.4}, s2_body_w={:.4}\n\
         expected syl[0]: \\pos({exp_x0},{exp_y}) text=\"\"\n\
         expected syl[1]: \\pos({exp_x1},{exp_y}) text=\"Hello \"\n\
         expected syl[2]: \\pos({exp_x2},{exp_y}) text=\"World\"\n\
         ==================================================================",
        face.units_per_em(),
        face.ascent_units(),
        face.descent_units(),
        face.ext_lead_units(),
        m_line.width,
        m_line.height,
        m_s1_body.width,
        m_space.width,
        m_s2_body.width
    );

    let mut app = EditorApp::new_without_demo_media(script);
    app.execute_command("automation/kara_templater/apply")
        .expect("apply karaoke template");

    let fx_lines: Vec<String> = app
        .shell
        .doc
        .script()
        .events()
        .filter(|e| e.kind() == EventKind::Dialogue && e.effect() == "fx")
        .map(|e| e.text().to_owned())
        .collect();

    assert_eq!(
        fx_lines.len(),
        300,
        "100 lines x (syl[0] + 2 syllables) must emit exactly 300 fx lines"
    );

    let exp0 = format!("{{\\pos({exp_x0},{exp_y})}}");
    let exp1 = format!("{{\\pos({exp_x1},{exp_y})}}Hello ");
    let exp2 = format!("{{\\pos({exp_x2},{exp_y})}}World");

    for line_idx in 0..100 {
        assert_eq!(fx_lines[line_idx * 3], exp0, "line {line_idx} syl[0]");
        assert_eq!(fx_lines[line_idx * 3 + 1], exp1, "line {line_idx} syl[1]");
        assert_eq!(fx_lines[line_idx * 3 + 2], exp2, "line {line_idx} syl[2]");
    }
}
