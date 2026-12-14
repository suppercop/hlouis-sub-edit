//! W22 plan item 3: every dialog at the owner's minimum window (725x485 logical points, the
//! 2880x1800 @200 % screen), a working size and a maximised size, at 100/125/150/200 %, in
//! English and Vietnamese. Checks, under a stand-in for the app's caption bar:
//! - the dialog window lies inside the client area (never on the caption bar, never off-window);
//! - every footer button is inside the dialog window and footer buttons do not overlap;
//! - no text label runs past the dialog's left / right edge (would be clipped);
//! - Preferences: the same on every page.

#![forbid(unsafe_code)]

use std::cell::RefCell;
use std::collections::HashSet;
use std::fmt::Write as _;
use std::rc::Rc;

use ass_core::ScriptFile;
use egui::{Order, Rect, Vec2};
use egui_kittest::Harness;
use egui_kittest::kittest::{By, NodeT, Queryable};
use i18n_catalog::Locale;
use playback::Clock;
use ui_shell::AppShell;

struct ZeroClock;
impl Clock for ZeroClock {
    fn now_ns(&self) -> u64 {
        0
    }
}

const OWNER_MIN: Vec2 = Vec2::new(725.0, 485.0);
/// The app's real minimum window (`main.rs` `initial_viewport_metrics`).
const APP_MIN: Vec2 = Vec2::new(840.0, 520.0);
const WORKING: Vec2 = Vec2::new(1280.0, 800.0);
const MAXIMISED: Vec2 = Vec2::new(1920.0, 1040.0);
const SCALES: [f32; 4] = [1.0, 1.25, 1.5, 2.0];

/// Commands that open an in-app (egui) dialog without media loaded.
const DIALOG_COMMANDS: [&str; 30] = [
    "app/options",
    "app/hotkeys",
    "tool/style_editor",
    "tool/styles_manager",
    "subtitle/open/video",
    "time/shift",
    "tool/timing_processor",
    "tool/kanji_timer",
    "tool/transform_framerate",
    "edit/find",
    "edit/find_replace",
    "tool/line/select",
    "tool/resample",
    "tool/styling_assistant",
    "tool/translation_assistant",
    "subtitle/properties",
    "tool/fonts_collector",
    "subtitle/attachment",
    "subtitle/spellcheck",
    "subtitle/sort/dialog",
    "subtitle/export",
    "video/open/dummy",
    "video/jump",
    "app/about",
    "automation/manager",
    "automation/kara_templater",
    "automation/template_doctor",
    "hlouis/select_by_style_dialog",
    "hlouis/clean_whitespace",
    "audio/equalizer",
];

/// Catalog keys of dialog footer buttons.
const FOOTER_KEYS: [&str; 13] = [
    "btn-ok",
    "btn-cancel",
    "btn-apply",
    "btn-close",
    "btn-help",
    "btn-save",
    "btn-dont-save",
    "btn-open",
    "btn-yes",
    "btn-no",
    "btn-skip",
    "btn-discard",
    "prefs-btn-reset-page",
];

const PREFS_PAGES: [&str; 6] = [
    "prefs-page-general",
    "prefs-page-audio",
    "prefs-page-video",
    "prefs-page-interface",
    "prefs-page-spelling",
    "prefs-page-advanced",
];

struct Rig {
    harness: Harness<'static>,
    shell: Rc<RefCell<AppShell>>,
    caption_bottom: f32,
    size: Vec2,
    tag: String,
}

fn rig(locale: Locale, size: Vec2, ppp: f32) -> Rig {
    let shell = Rc::new(RefCell::new(AppShell::new(ScriptFile::new_default())));
    shell.borrow_mut().set_locale(locale);
    let caption_h = ui_shell::caption_bar_height(shell.borrow().grid.row_height);
    let s_ui = Rc::clone(&shell);
    let mut inited = false;
    let mut harness = Harness::builder()
        .with_size(size)
        .with_pixels_per_point(ppp)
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
    harness.run_steps(3);
    Rig {
        harness,
        shell,
        caption_bottom: caption_h,
        size,
        tag: format!("{locale:?} {}x{} @{ppp}", size.x, size.y),
    }
}

fn ids(h: &Harness<'_>) -> HashSet<String> {
    h.query_all(By::new().include_labels())
        .map(|n| format!("{:?}", n.accesskit_node().id()))
        .collect()
}

/// (role, text, rect) of every node that appeared since `before`.
fn new_nodes(
    h: &Harness<'_>,
    before: &HashSet<String>,
) -> Vec<(egui::accesskit::Role, String, Rect)> {
    h.query_all(By::new().include_labels())
        .filter(|n| !before.contains(&format!("{:?}", n.accesskit_node().id())))
        .filter_map(|n| {
            let a = n.accesskit_node();
            let text = a.label().or_else(|| a.value())?;
            (!text.trim().is_empty()).then(|| (a.role(), text, n.rect()))
        })
        .collect()
}

fn dialog_rect(h: &Harness<'_>) -> Option<Rect> {
    h.ctx.memory(|m| {
        let layer = m.areas().top_layer_id(Order::Foreground)?;
        m.area_rect(layer.id)
    })
}

/// Checks the open dialog; `what` names it in the report.
fn check_open_dialog(rig: &mut Rig, before: &HashSet<String>, what: &str, report: &mut String) {
    let tag = format!("{} {what}", rig.tag);
    let Some(win) = dialog_rect(&rig.harness) else {
        let _ = writeln!(report, "{tag}: no dialog window");
        return;
    };
    let eps = 0.75;
    if win.top() < rig.caption_bottom - eps
        || win.left() < -eps
        || win.right() > rig.size.x + eps
        || win.bottom() > rig.size.y + eps
    {
        let _ = writeln!(
            report,
            "{tag}: window {win:?} leaves the client area (caption bottom {:.1})",
            rig.caption_bottom
        );
    }
    // A body taller than the client area scrolls: footer buttons must be reachable at its end.
    for _ in 0..10 {
        rig.harness.hover_at(win.center());
        rig.harness.event(egui::Event::MouseWheel {
            unit: egui::MouseWheelUnit::Point,
            delta: Vec2::new(0.0, -400.0),
            phase: egui::TouchPhase::Move,
            source: egui::MouseWheelSource::Unknown,
            modifiers: egui::Modifiers::NONE,
        });
        rig.harness.run_steps(2);
    }
    let cat = rig.shell.borrow().catalog.clone();
    let footer: HashSet<&str> = FOOTER_KEYS.iter().filter_map(|k| cat.get(k)).collect();
    let nodes = new_nodes(&rig.harness, before);
    let mut buttons = Vec::new();
    for (role, text, r) in &nodes {
        if !win.expand(eps).contains_rect(*r) && footer.contains(text.as_str()) {
            let _ = writeln!(
                report,
                "{tag}: footer button {text:?} {r:?} outside window {win:?}"
            );
        }
        if footer.contains(text.as_str()) && *role == egui::accesskit::Role::Button {
            buttons.push((text.clone(), *r));
        }
        let is_text = matches!(role, egui::accesskit::Role::Label);
        if is_text
            && r.width() > 0.0
            && (r.right() > win.right() + eps || r.left() < win.left() - eps)
            && r.bottom() > win.top()
            && r.top() < win.bottom()
        {
            let _ = writeln!(
                report,
                "{tag}: text {text:?} {r:?} runs past the window edge {win:?}"
            );
        }
    }
    for (i, (a, ra)) in buttons.iter().enumerate() {
        for (b, rb) in &buttons[i + 1..] {
            if ra.shrink(1.0).intersects(rb.shrink(1.0)) {
                let _ = writeln!(report, "{tag}: footer {a:?} overlaps {b:?}");
            }
        }
    }
}

fn sweep_dialogs(locale: Locale, size: Vec2, ppp: f32, commands: &[&str]) -> (String, usize) {
    let mut report = String::new();
    let mut opened = 0;
    for cmd in commands {
        let mut rig = rig(locale, size, ppp);
        let before = ids(&rig.harness);
        rig.shell.borrow_mut().execute_command(cmd);
        rig.harness.run_steps(16);
        if dialog_rect(&rig.harness).is_none() {
            continue;
        }
        opened += 1;
        if *cmd == "app/options" {
            let cat = rig.shell.borrow().catalog.clone();
            for page in PREFS_PAGES {
                let name = cat.get(page).unwrap_or(page).to_owned();
                if let Some(n) = rig.harness.query_all_by_label(&name).last() {
                    n.click();
                }
                rig.harness.run_steps(8);
                check_open_dialog(&mut rig, &before, &format!("{cmd} [{name}]"), &mut report);
            }
        } else {
            check_open_dialog(&mut rig, &before, cmd, &mut report);
        }
    }
    (report, opened)
}

#[test]
fn w22_every_dialog_fits_the_owner_min_window_en_vi() {
    let mut report = String::new();
    for size in [OWNER_MIN, APP_MIN] {
        for locale in [Locale::En, Locale::Vi] {
            let (r, opened) = sweep_dialogs(locale, size, 1.0, &DIALOG_COMMANDS);
            assert!(opened >= 20, "{locale:?}: only {opened} dialogs opened");
            report.push_str(&r);
        }
    }
    assert!(report.is_empty(), "{report}");
}

#[test]
fn w22_main_dialogs_fit_at_every_size_and_scale() {
    let main = [
        "app/options",
        "app/hotkeys",
        "tool/style_editor",
        "tool/styles_manager",
        "subtitle/open/video",
    ];
    let mut report = String::new();
    for size in [OWNER_MIN, APP_MIN, WORKING, MAXIMISED] {
        for ppp in SCALES {
            for locale in [Locale::En, Locale::Vi] {
                report.push_str(&sweep_dialogs(locale, size, ppp, &main).0);
            }
        }
    }
    assert!(report.is_empty(), "{report}");
}
