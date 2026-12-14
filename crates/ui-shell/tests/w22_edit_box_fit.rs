//! W22 D6 / D7: the edit box at the owner's minimum window (725x485 logical points), the app's
//! minimum (840x520) and a working size, at 100/125/150/200 %, in English and Vietnamese, with
//! a long Style name and a long Vietnamese line selected.
//! - D6: every control of the three toolbar rows lies inside the edit box (rows wrap instead of
//!   running past the right edge: Effect, Time / Frame, Show Original, the margin boxes).
//! - D7: the subtitle text area keeps at least two whole text lines visible.

#![forbid(unsafe_code)]

use std::cell::RefCell;
use std::fmt::Write as _;
use std::rc::Rc;

use ass_core::ScriptFile;
use egui::Vec2;
use egui_kittest::Harness;
use egui_kittest::kittest::Queryable;
use i18n_catalog::Locale;
use playback::Clock;
use ui_shell::AppShell;

struct ZeroClock;
impl Clock for ZeroClock {
    fn now_ns(&self) -> u64 {
        0
    }
}

const SIZES: [Vec2; 3] = [
    Vec2::new(725.0, 485.0),
    Vec2::new(840.0, 520.0),
    Vec2::new(1280.0, 800.0),
];
const SCALES: [f32; 4] = [1.0, 1.25, 1.5, 2.0];

/// Edit box controls by catalog key (their accessible labels).
const CONTROL_KEYS: [&str; 16] = [
    "panel-edit-comment",
    "grid-col-style",
    "btn-edit",
    "grid-col-actor",
    "grid-col-effect",
    "grid-col-start",
    "grid-col-end",
    "editbox-duration",
    "editbox-margin-left",
    "editbox-margin-right",
    "editbox-margin-vertical",
    "editbox-bold-lbl",
    "editbox-time",
    "editbox-frame",
    "editbox-show-original",
    "editbox-subtitle-text",
];

fn make_script() -> ScriptFile {
    let s = "[Script Info]\nTitle: W22 edit box\nScriptType: v4.00+\nPlayResX: 1920\nPlayResY: 1080\n\n\
         [V4+ Styles]\n\
         Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\n\
         Style: Default,Arial,48,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1\n\
         Style: Tên kiểu tiếng Việt rất dài,Arial,40,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1\n\n\
         [Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n\
         Dialogue: 0,0:00:00.00,0:00:01.50,Default,Người nói 0,0,0,0,,Dòng ngắn\n\
         Dialogue: 0,0:00:02.00,0:00:03.50,Tên kiểu tiếng Việt rất dài,Người nói 1,0,0,0,,Nguyễn Thị Hồng Nhung nói rằng trời hôm nay đẹp quá, chúng ta hãy cùng nhau đi dạo dọc bờ sông Hương nhé! Thêm một câu nữa để dòng thật dài.\n";
    ass_core::parse_ass(s).value
}

fn check(locale: Locale, size: Vec2, ppp: f32, report: &mut String) {
    let shell = Rc::new(RefCell::new(AppShell::new(make_script())));
    {
        let mut s = shell.borrow_mut();
        s.headless_no_rfd = true;
        s.set_locale(locale);
        s.doc.set_selection(Some(1), &[1]);
    }
    let caption_h = ui_shell::caption_bar_height(shell.borrow().grid.row_height);
    let s_ui = Rc::clone(&shell);
    let mut inited = false;
    let mut harness = Harness::builder()
        .with_size(size)
        .with_pixels_per_point(ppp)
        .with_max_steps(24)
        .with_accessibility_check(false)
        .build_ui(move |ui| {
            ui.ctx()
                .set_missing_glyph_policy(egui::MissingGlyphPolicy::Tofu);
            egui::Panel::top("w22_test_caption")
                .exact_size(caption_h)
                .show(ui, |_| {});
            let mut s = s_ui.borrow_mut();
            if !inited {
                s.theme.install_fonts(ui.ctx());
                inited = true;
            }
            s.show(ui, None, None, &ZeroClock);
        });
    harness.run_steps(8);
    let tag = format!("{locale:?} {}x{} @{ppp}", size.x, size.y);
    let Some(edit) = shell.borrow().last_pane_rects.edit_box else {
        let _ = writeln!(report, "{tag}: no edit box");
        return;
    };
    let cat = shell.borrow().catalog.clone();
    let eps = 0.75;
    for key in CONTROL_KEYS {
        let label = cat.get(key).unwrap_or(key).to_owned();
        let Some(r) = harness
            .query_all_by_label(&label)
            .map(|n| n.rect())
            .find(|r| r.intersects(edit) || r.left() >= edit.left() - eps)
        else {
            let _ = writeln!(report, "{tag}: {label:?} ({key}) not found");
            continue;
        };
        if key == "editbox-subtitle-text" {
            // D7: two whole lines of text stay visible inside the edit box.
            let visible = r.intersect(edit);
            if r.right() > edit.right() + eps {
                let _ = writeln!(
                    report,
                    "{tag}: text area {r:?} wider than edit box {edit:?}"
                );
            }
            if visible.height() < 38.0 {
                let _ = writeln!(
                    report,
                    "{tag}: text area shows {:.1} pt (< 2 lines) in edit box {edit:?}",
                    visible.height()
                );
            }
        } else if !edit.expand(eps).contains_rect(r) {
            // D6: a control past the edit box edge is cut by its clip rect.
            let _ = writeln!(report, "{tag}: {label:?} {r:?} outside edit box {edit:?}");
        }
    }
}

#[test]
fn w22_d6_d7_edit_box_controls_fit_and_text_keeps_two_lines() {
    let mut report = String::new();
    for size in SIZES {
        for ppp in SCALES {
            for locale in [Locale::En, Locale::Vi] {
                check(locale, size, ppp, &mut report);
            }
        }
    }
    assert!(report.is_empty(), "{report}");
}
