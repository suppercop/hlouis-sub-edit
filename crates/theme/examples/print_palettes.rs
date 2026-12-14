//! Prints an HTML swatch sheet of all themes and `EyeComfort` strengths for visual review:
//! a small mock of the main window (menu, grid rows in every state, edit box syntax, buttons,
//! warning / error text), the WCAG contrast of the key text / control pairs, and every token.
//! Run with: `cargo run -p theme --example print_palettes > palettes.html`

use std::fmt::Write as _;
use theme::{BaseTheme, Palette, Rgba8, ThemeSpec, contrast, palette};

fn specs() -> Vec<(String, ThemeSpec)> {
    let mut v = vec![
        ("Light".to_owned(), ThemeSpec::Light),
        ("Dark".to_owned(), ThemeSpec::Dark),
        ("Aqua Splash".to_owned(), ThemeSpec::AquaSplash),
    ];
    for (name, base) in [
        ("Light", BaseTheme::Light),
        ("Dark", BaseTheme::Dark),
        ("Aqua Splash", BaseTheme::AquaSplash),
    ] {
        for strength in [0u8, 60, 100] {
            v.push((
                format!("Eye Comfort {name} ({strength}%)"),
                ThemeSpec::EyeComfort { base, strength },
            ));
        }
    }
    v
}

fn hex(c: Rgba8) -> String {
    c.to_hex()
}

/// Key `(label, fg, bg, minimum)` pairs shown in the contrast table.
fn key_pairs(p: &Palette) -> Vec<(&'static str, Rgba8, Rgba8, f64)> {
    vec![
        ("text on window", p.text_primary, p.window_bg, 4.5),
        ("text on grid", p.text_primary, p.grid_bg, 4.5),
        ("text on zebra row", p.text_primary, p.grid_zebra_bg, 4.5),
        (
            "text on selected row",
            p.text_primary,
            p.grid_selected_bg,
            4.5,
        ),
        ("text on active row", p.text_primary, p.grid_active_bg, 4.5),
        (
            "text on comment row",
            p.text_primary,
            p.grid_comment_bg,
            4.5,
        ),
        (
            "secondary text on window",
            p.text_secondary,
            p.window_bg,
            4.5,
        ),
        (
            "selection text on selection",
            p.selection_text,
            p.selection_bg,
            4.5,
        ),
        ("warning text on window", p.warning, p.window_bg, 4.5),
        ("error text on window", p.error, p.window_bg, 4.5),
        ("ok text on dialog", p.grid_cps_ok, p.dialog_bg, 4.5),
        ("link / accent on panel", p.focus_ring, p.panel_bg, 4.5),
        ("control border on panel", p.control_border, p.panel_bg, 3.0),
        ("control border on menu", p.control_border, p.menu_bg, 3.0),
        ("focus ring on window", p.focus_ring, p.window_bg, 3.0),
        ("disabled text on window", p.text_disabled, p.window_bg, 3.0),
    ]
}

fn mock(html: &mut String, p: &Palette) {
    let row = |bg: Rgba8, fg: Rgba8, label: &str| {
        format!(
            "<div style='background:{};color:{};padding:3px 8px;border-bottom:1px solid {}'>{label}</div>",
            hex(bg),
            hex(fg),
            hex(p.border)
        )
    };
    let _ = write!(
        html,
        "<div class='mock' style='background:{win};color:{txt};border:1px solid {bd}'>\
         <div style='background:{menu};padding:4px 8px;border-bottom:1px solid {bd}'>File &nbsp; Edit &nbsp; \
         <span style='background:{hover};padding:1px 4px'>Video (hover)</span> &nbsp; \
         <span style='color:{dis}'>Disabled</span></div>\
         <div style='padding:6px 8px;display:flex;gap:6px;align-items:center'>\
         <span class='btn' style='background:{panel};border:1px solid {cb}'>Button</span>\
         <span class='btn' style='background:{panel};border:1px solid {fr};outline:1px solid {fr}'>Focused</span>\
         <span class='btn' style='background:{sel};color:{seltxt};border:1px solid {cb}'>Selected</span>\
         <span style='color:{sec}'>Secondary label</span>\
         <span style='color:{warn}'>Warning text</span>\
         <span style='color:{err}'>Error text</span>\
         <span style='color:{ok}'>OK text</span>\
         <a style='color:{fr}'>link</a></div>",
        win = hex(p.window_bg),
        txt = hex(p.text_primary),
        bd = hex(p.border),
        menu = hex(p.menu_bg),
        hover = hex(p.hover),
        dis = hex(p.text_disabled),
        panel = hex(p.panel_bg),
        cb = hex(p.control_border),
        fr = hex(p.focus_ring),
        sel = hex(p.selection_bg),
        seltxt = hex(p.selection_text),
        sec = hex(p.text_secondary),
        warn = hex(p.warning),
        err = hex(p.error),
        ok = hex(p.grid_cps_ok),
    );
    let _ = write!(
        html,
        "<div style='background:{};margin:0 8px 6px;border:1px solid {}'>",
        hex(p.grid_bg),
        hex(p.border)
    );
    html.push_str(&row(
        p.grid_bg,
        p.text_primary,
        "1 &nbsp; 0:00:01.00 &nbsp; Normal row",
    ));
    html.push_str(&row(
        p.grid_zebra_bg,
        p.text_primary,
        "2 &nbsp; 0:00:02.00 &nbsp; Zebra row",
    ));
    html.push_str(&row(
        p.grid_selected_bg,
        p.text_primary,
        "3 &nbsp; 0:00:03.00 &nbsp; Selected row",
    ));
    html.push_str(&row(
        p.grid_active_bg,
        p.text_primary,
        "4 &nbsp; 0:00:04.00 &nbsp; Active row",
    ));
    html.push_str(&row(
        p.grid_comment_bg,
        p.text_primary,
        "5 &nbsp; 0:00:05.00 &nbsp; Comment row",
    ));
    html.push_str(&row(
        p.grid_selected_comment_bg,
        p.text_primary,
        "6 &nbsp; 0:00:06.00 &nbsp; Selected comment row",
    ));
    let _ = write!(
        html,
        "<div style='display:flex;gap:4px;padding:3px 8px'>\
         <span style='background:{};color:{}' class='chip'>CPS warn</span>\
         <span style='background:{};color:{}' class='chip'>CPS error</span>\
         <span style='background:{};color:{}' class='chip'>overlap</span></div></div>",
        hex(p.grid_cps_warn),
        hex(p.text_inverse),
        hex(p.grid_cps_error),
        hex(p.text_inverse),
        hex(p.grid_overlap),
        hex(p.text_inverse),
    );
    mock_editbox(html, p);
}

/// Edit-box line with every syntax token colour.
fn mock_editbox(html: &mut String, p: &Palette) {
    let _ = write!(
        html,
        "<div style='background:{};margin:0 8px 8px;padding:4px 8px;font-family:monospace;border:1px solid {}'>\
         <span style='color:{}'>{{</span><span style='color:{}'>\\k</span><span style='color:{}'>20</span>\
         <span style='color:{}'>\\fad</span><span style='color:{}'>(100,200)</span><span style='color:{}'>}}</span>\
         <span style='color:{}'>Line text</span> <span style='color:{}'>\\N</span> \
         <span style='color:{}'>{{comment}}</span> <span style='color:{}'>m 0 0 l 10 10</span> \
         <span style='color:{}'>\\bad</span></div></div>",
        hex(p.grid_bg),
        hex(p.control_border),
        hex(p.syntax_brace),
        hex(p.syntax_karaoke),
        hex(p.syntax_tag_value),
        hex(p.syntax_tag_name),
        hex(p.syntax_tag_value),
        hex(p.syntax_brace),
        hex(p.syntax_plain),
        hex(p.syntax_escape),
        hex(p.syntax_comment),
        hex(p.syntax_drawing),
        hex(p.syntax_error),
    );
}

fn main() {
    let mut html = String::from(
        "<!doctype html><html><head><meta charset='utf-8'><title>hlouis-sub-edit Palettes</title><style>\
         body{font-family:system-ui,sans-serif;margin:24px;background:#1a1b1e;color:#e4e5e8}h2{margin-top:28px}\
         .grid{display:grid;grid-template-columns:repeat(auto-fill,minmax(170px,1fr));gap:6px}\
         .sw{padding:8px;border-radius:6px;border:1px solid #444;font-size:12px}\
         .box{height:24px;border-radius:4px;margin-bottom:4px;border:1px solid rgba(128,128,128,.35)}\
         .mock{max-width:760px;font-size:13px;margin:8px 0}.btn{padding:2px 10px;border-radius:3px}\
         .chip{padding:1px 6px;border-radius:3px;font-size:12px}table{border-collapse:collapse;font-size:12px}\
         td,th{border:1px solid #444;padding:2px 6px}.bad{color:#ff8080;font-weight:bold}</style></head>\
         <body><h1>hlouis-sub-edit Theme Swatches</h1>",
    );

    for (label, spec) in specs() {
        let p = palette(spec);
        let body_c = contrast(p.text_primary, p.window_bg);
        let _ = write!(
            html,
            "<h2>{label} - body contrast {body_c:.2}:1, mean linear blue {:.4}</h2>",
            p.mean_linear_blue()
        );
        mock(&mut html, &p);
        html.push_str(
            "<table><tr><th>pair</th><th>fg</th><th>bg</th><th>ratio</th><th>min</th></tr>",
        );
        for (name, fg, bg, min) in key_pairs(&p) {
            let c = contrast(fg, bg);
            let cls = if c < min { " class='bad'" } else { "" };
            let _ = write!(
                html,
                "<tr><td>{name}</td><td>{}</td><td>{}</td><td{cls}>{c:.2}:1</td><td>{min}:1</td></tr>",
                hex(fg),
                hex(bg)
            );
        }
        html.push_str("</table><div class='grid' style='margin-top:8px'>");
        for (name, c) in p.all_tokens() {
            let h = hex(c);
            let _ = write!(
                html,
                "<div class='sw'><div class='box' style='background:{h}'></div><b>{name}</b><br>{h}</div>"
            );
        }
        html.push_str("</div>");
    }
    html.push_str("</body></html>");
    println!("{html}");
}
