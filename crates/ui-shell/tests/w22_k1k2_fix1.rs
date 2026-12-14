//! W22 PR #159 fix round 1 (real GUI acceptance of K1 / K2 on the owner's 725x485 lp window).
//! Each test failed on e19223d and passes now:
//! - D2: a top menu that scrolls opened beside its label, over the menu bar row; it must open
//!   below its label.
//! - A menu kept its scroll offset between openings (reopened with its top items hidden).
//! - A modal whose body scrolls hid its footer (OK / Cancel / Help) below the edge on open; the
//!   footer is now pinned outside the scrolled part and the body scroll starts at the top on
//!   each opening.
//! - Style Editor fits the owner's window and the app minimum without scrolling, and its
//!   "Secondary" colour header never breaks mid-word.
//! - Help opened from the Style Editor / Hotkeys named another dialog.

#![forbid(unsafe_code)]

use std::cell::RefCell;
use std::collections::HashSet;
use std::fmt::Write as _;
use std::rc::Rc;

use ass_core::ScriptFile;
use egui::{Key, Order, Pos2, Rect, Vec2};
use egui_kittest::Harness;
use egui_kittest::kittest::{By, NodeT, Queryable};
use i18n_catalog::Locale;
use playback::Clock;
use ui_dialogs::{ActiveDialog, HelpTopic};
use ui_shell::AppShell;

struct ZeroClock;
impl Clock for ZeroClock {
    fn now_ns(&self) -> u64 {
        0
    }
}

/// Owner's work-size window (1450x970 px at 200 %).
const OWNER_MIN: Vec2 = Vec2::new(725.0, 485.0);
/// The app's real minimum window.
const APP_MIN: Vec2 = Vec2::new(840.0, 520.0);

const TOP_MENUS: [&str; 9] = [
    "menu-file",
    "menu-edit",
    "menu-subtitle",
    "menu-timing",
    "menu-video",
    "menu-audio",
    "menu-automation",
    "menu-view",
    "menu-help",
];

const FOOTER_KEYS: [&str; 12] = [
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
];

/// Dialogs whose footer comes from the shared `ui_theme` footer helpers.
const FOOTER_DIALOGS: [&str; 20] = [
    "tool/style_editor",
    "time/shift",
    "tool/timing_processor",
    "tool/transform_framerate",
    "edit/find",
    "edit/find_replace",
    "tool/line/select",
    "tool/resample",
    "tool/styling_assistant",
    "tool/translation_assistant",
    "subtitle/properties",
    "subtitle/sort/dialog",
    "video/open/dummy",
    "video/jump",
    "automation/manager",
    "automation/kara_templater",
    "automation/template_doctor",
    "hlouis/select_by_style_dialog",
    "hlouis/clean_whitespace",
    "audio/equalizer",
];

struct Rig {
    harness: Harness<'static>,
    shell: Rc<RefCell<AppShell>>,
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
            // Like eframe's root `Ui` in `app`: the whole window, no margin (kittest's own
            // root has an 8 pt margin, which hid the D2 rounding miss at the window bottom).
            let full = ui.ctx().content_rect();
            let mut root = ui.new_child(egui::UiBuilder::new().max_rect(full));
            root.set_clip_rect(full);
            let ui = &mut root;
            // Stand-in for the app's caption bar (see `w22_menu_modal_layers.rs`).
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
        tag: format!("{locale:?} {}x{} @{ppp}", size.x, size.y),
    }
}

fn label(rig: &Rig, key: &str) -> String {
    rig.shell
        .borrow()
        .catalog
        .get(key)
        .unwrap_or_else(|| panic!("missing catalog key {key}"))
        .to_owned()
}

fn ids(h: &Harness<'_>) -> HashSet<String> {
    h.query_all(By::new().include_labels())
        .map(|n| format!("{:?}", n.accesskit_node().id()))
        .collect()
}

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

fn top_layer_rect(h: &Harness<'_>, order: Order) -> Option<Rect> {
    h.ctx.memory(|m| {
        let layer = m.areas().top_layer_id(order)?;
        m.area_rect(layer.id)
    })
}

fn wheel(h: &mut Harness<'_>, at: Pos2, dy: f32) {
    h.hover_at(at);
    h.event(egui::Event::MouseWheel {
        unit: egui::MouseWheelUnit::Point,
        delta: Vec2::new(0.0, dy),
        phase: egui::TouchPhase::Move,
        source: egui::MouseWheelSource::Unknown,
        modifiers: egui::Modifiers::NONE,
    });
    h.run();
}

fn open_menu(rig: &mut Rig, key: &str) -> Option<(Rect, Rect)> {
    let title = label(rig, key);
    let btn = rig.harness.query_all_by_label(&title).next()?;
    let btn_rect = btn.rect();
    btn.click();
    // Several frames: egui re-picks the popup side from the last frame's size.
    rig.harness.run_steps(6);
    Some((btn_rect, top_layer_rect(&rig.harness, Order::Foreground)?))
}

fn check_menus_open_below_labels(locale: Locale, size: Vec2, ppp: f32) -> String {
    let mut rig = rig(locale, size, ppp);
    rig.shell.borrow_mut().file_menu.video_path_loaded = true;
    let mut report = String::new();
    for key in TOP_MENUS {
        let Some((btn, popup)) = open_menu(&mut rig, key) else {
            let _ = writeln!(report, "{} {key}: menu did not open", rig.tag);
            continue;
        };
        // Below the label: left-aligned with it, or right-aligned near the window's right edge.
        let aligned =
            (popup.left() - btn.left()).abs() <= 4.0 || (popup.right() - btn.right()).abs() <= 4.0;
        if popup.top() < btn.bottom() - 1.0 || !aligned {
            let _ = writeln!(
                report,
                "{} {key}: popup {popup:?} not below its label {btn:?}",
                rig.tag
            );
        }
        rig.harness.key_press(Key::Escape);
        rig.harness.run_steps(2);
    }
    report
}

/// D2: every top menu (the scrolling Video / Subtitle ones included) opens below its label,
/// never beside it over the menu bar row.
#[test]
fn w22_fix1_d2_top_menus_open_below_their_label() {
    let mut report = String::new();
    // Fractional window sizes and scales too: the GUI run (1450x970 px at 200 %) placed the
    // scrolling Video / Subtitle menus beside their label when the popup missed the space under
    // the label by a rounding fraction.
    for size in [
        OWNER_MIN,
        APP_MIN,
        Vec2::new(724.5, 484.5),
        Vec2::new(725.25, 485.75),
    ] {
        for ppp in [1.0, 1.25, 1.5, 1.75, 2.0, 2.25] {
            for locale in [Locale::En, Locale::Vi] {
                report.push_str(&check_menus_open_below_labels(locale, size, ppp));
            }
        }
    }
    assert!(report.is_empty(), "{report}");
}

/// A menu scrolled to its end, closed and reopened starts at its first item again.
#[test]
fn w22_fix1_menu_reopens_scrolled_to_the_top() {
    let mut report = String::new();
    for key in ["menu-video", "menu-subtitle"] {
        let mut rig = rig(Locale::En, OWNER_MIN, 1.0);
        rig.shell.borrow_mut().file_menu.video_path_loaded = true;
        let before = ids(&rig.harness);
        let Some((_, popup)) = open_menu(&mut rig, key) else {
            let _ = writeln!(report, "{key}: did not open");
            continue;
        };
        let first_at_open = new_nodes(&rig.harness, &before)
            .into_iter()
            .min_by(|a, b| a.2.top().total_cmp(&b.2.top()))
            .expect("menu items");
        for _ in 0..12 {
            wheel(&mut rig.harness, popup.center(), -400.0);
        }
        rig.harness.key_press(Key::Escape);
        rig.harness.run_steps(2);
        let Some((_, popup2)) = open_menu(&mut rig, key) else {
            let _ = writeln!(report, "{key}: did not reopen");
            continue;
        };
        let again = rig
            .harness
            .query_all_by_label(&first_at_open.1)
            .map(|n| n.rect())
            .find(|r| popup2.expand(1.0).contains_rect(*r));
        match again {
            Some(r) if (r.top() - first_at_open.2.top()).abs() <= 1.0 => {}
            other => {
                let _ = writeln!(
                    report,
                    "{key}: reopened scrolled: first item {:?} was {:?}, now {other:?} (popup {popup2:?})",
                    first_at_open.1, first_at_open.2
                );
            }
        }
    }
    assert!(report.is_empty(), "{report}");
}

/// Footer buttons of the open dialog that appeared since `before`.
fn footer_buttons(rig: &Rig, before: &HashSet<String>) -> Vec<(String, Rect)> {
    let cat = rig.shell.borrow().catalog.clone();
    let footer: HashSet<&str> = FOOTER_KEYS.iter().filter_map(|k| cat.get(k)).collect();
    new_nodes(&rig.harness, before)
        .into_iter()
        .filter(|(role, text, _)| {
            *role == egui::accesskit::Role::Button && footer.contains(text.as_str())
        })
        .map(|(_, t, r)| (t, r))
        .collect()
}

fn open_dialog(rig: &mut Rig, cmd: &str) -> Option<Rect> {
    rig.shell.borrow_mut().execute_command(cmd);
    rig.harness.run_steps(16);
    top_layer_rect(&rig.harness, Order::Foreground)
}

/// Footer buttons are visible as soon as a dialog opens (no scrolling), and stay put when its
/// body is scrolled: they are never part of the scrolled body.
fn check_pinned_footers(locale: Locale, size: Vec2, ppp: f32, cmds: &[&str]) -> String {
    let mut report = String::new();
    for cmd in cmds {
        let mut rig = rig(locale, size, ppp);
        let before = ids(&rig.harness);
        let Some(win) = open_dialog(&mut rig, cmd) else {
            continue;
        };
        let tag = format!("{} {cmd}", rig.tag);
        let at_open = footer_buttons(&rig, &before);
        if at_open.is_empty() {
            let _ = writeln!(report, "{tag}: no footer buttons");
            continue;
        }
        for (t, r) in &at_open {
            if !win.expand(0.75).contains_rect(*r) {
                let _ = writeln!(
                    report,
                    "{tag}: footer {t:?} {r:?} hidden on open (window {win:?})"
                );
            }
        }
        for _ in 0..6 {
            wheel(&mut rig.harness, win.center(), -400.0);
        }
        let after = footer_buttons(&rig, &before);
        for (t, r) in &at_open {
            if let Some((_, r2)) = after.iter().find(|(t2, _)| t2 == t)
                && (r2.min - r.min).length() > 0.75
            {
                let _ = writeln!(
                    report,
                    "{tag}: footer {t:?} scrolled with the body: {r:?} -> {r2:?}"
                );
            }
        }
    }
    report
}

#[test]
fn w22_fix1_modal_footers_pinned_and_visible_on_open() {
    let mut report = String::new();
    for size in [OWNER_MIN, APP_MIN] {
        for locale in [Locale::En, Locale::Vi] {
            report.push_str(&check_pinned_footers(locale, size, 1.0, &FOOTER_DIALOGS));
        }
    }
    for ppp in [1.25, 1.5, 2.0] {
        report.push_str(&check_pinned_footers(
            Locale::Vi,
            OWNER_MIN,
            ppp,
            &["tool/style_editor", "time/shift", "tool/resample"],
        ));
    }
    assert!(report.is_empty(), "{report}");
}

/// Style Editor fits without scrolling: every control is inside the window on open, a wheel
/// over the body moves nothing, and no colour header wraps.
#[test]
fn w22_fix1_style_editor_fits_without_scrolling() {
    let mut report = String::new();
    for size in [OWNER_MIN, APP_MIN] {
        for locale in [Locale::En, Locale::Vi] {
            let mut rig = rig(locale, size, 1.0);
            let before = ids(&rig.harness);
            let Some(win) = open_dialog(&mut rig, "tool/style_editor") else {
                let _ = writeln!(report, "{}: Style Editor did not open", rig.tag);
                continue;
            };
            let tag = rig.tag.clone();
            let nodes = new_nodes(&rig.harness, &before);
            for (role, t, r) in &nodes {
                if matches!(
                    role,
                    egui::accesskit::Role::Button
                        | egui::accesskit::Role::Label
                        | egui::accesskit::Role::CheckBox
                        | egui::accesskit::Role::RadioButton
                        | egui::accesskit::Role::TextInput
                        | egui::accesskit::Role::SpinButton
                        | egui::accesskit::Role::ComboBox
                ) && r.width() > 0.0
                    && !win.expand(0.75).contains_rect(*r)
                {
                    let _ = writeln!(report, "{tag}: {role:?} {t:?} {r:?} outside {win:?}");
                }
            }
            let headers = [
                "dlg-style-ed-hdr-primary",
                "dlg-style-ed-hdr-secondary",
                "dlg-style-ed-hdr-outline",
                "dlg-style-ed-hdr-shadow",
            ]
            .map(|k| label(&rig, k));
            let rects: Vec<Rect> = headers
                .iter()
                .filter_map(|h| {
                    nodes
                        .iter()
                        .find(|(role, t, _)| *role == egui::accesskit::Role::Label && t == h)
                        .map(|n| n.2)
                })
                .collect();
            if rects.len() == 4 {
                let one_line = rects.iter().map(Rect::height).fold(f32::MAX, f32::min);
                for (h, r) in headers.iter().zip(&rects) {
                    if r.height() > one_line * 1.5 {
                        let _ = writeln!(report, "{tag}: colour header {h:?} wraps: {r:?}");
                    }
                }
                for i in 0..3 {
                    if rects[i].right() > rects[i + 1].left() + 0.5 {
                        let _ = writeln!(
                            report,
                            "{tag}: colour headers {:?} / {:?} overlap",
                            headers[i],
                            headers[i + 1]
                        );
                    }
                }
            } else {
                let _ = writeln!(report, "{tag}: colour headers not found ({rects:?})");
            }
            let probe = nodes
                .iter()
                .find(|(role, _, _)| *role == egui::accesskit::Role::Label)
                .map(|n| (n.1.clone(), n.2));
            for _ in 0..4 {
                wheel(&mut rig.harness, win.center(), -400.0);
            }
            if let Some((t, r)) = probe
                && let Some(r2) = rig
                    .harness
                    .query_all_by_label(&t)
                    .filter(|n| n.accesskit_node().role() == egui::accesskit::Role::Label)
                    .map(|n| n.rect())
                    .find(|r2| (r2.left() - r.left()).abs() < 0.5)
                && (r2.top() - r.top()).abs() > 0.5
            {
                let _ = writeln!(
                    report,
                    "{tag}: Style Editor body scrolls ({t:?} {r:?} -> {r2:?})"
                );
            }
        }
    }
    assert!(report.is_empty(), "{report}");
}

/// A dialog whose body scrolls opens at the top of its body each time.
#[test]
fn w22_fix1_modal_body_reopens_at_the_top() {
    let mut rig = rig(Locale::En, OWNER_MIN, 1.0);
    let before = ids(&rig.harness);
    let win = open_dialog(&mut rig, "time/shift").expect("Shift Times");
    let first = new_nodes(&rig.harness, &before)
        .into_iter()
        .filter(|(role, _, _)| *role == egui::accesskit::Role::Label)
        .min_by(|a, b| a.2.top().total_cmp(&b.2.top()))
        .expect("labels");
    for _ in 0..6 {
        wheel(&mut rig.harness, win.center(), -400.0);
    }
    rig.harness.key_press(Key::Escape);
    rig.harness.run_steps(8);
    assert!(
        rig.shell.borrow().dialogs.open.is_none(),
        "Esc closes Shift Times"
    );
    let _ = open_dialog(&mut rig, "time/shift").expect("Shift Times again");
    let again = rig
        .harness
        .query_all_by_label(&first.1)
        .map(|n| n.rect())
        .find(|r| (r.left() - first.2.left()).abs() < 0.5)
        .expect("first label again");
    assert!(
        (again.top() - first.2.top()).abs() <= 0.5,
        "Shift Times reopened scrolled: {:?} was {:?}, now {again:?}",
        first.1,
        first.2
    );
}

/// Help from the Style Editor and from Hotkeys names that dialog (EN + VI).
#[test]
fn w22_fix1_help_from_style_editor_and_hotkeys_names_the_dialog() {
    for locale in [Locale::En, Locale::Vi] {
        for (cmd, topic, title_key) in [
            (
                "tool/style_editor",
                HelpTopic::StyleEditor,
                "dlg-help-style-editor-title",
            ),
            ("app/hotkeys", HelpTopic::Hotkeys, "dlg-help-hotkeys-title"),
        ] {
            let mut rig = rig(locale, Vec2::new(1280.0, 800.0), 1.0);
            let _ = open_dialog(&mut rig, cmd).expect("dialog");
            let help = label(&rig, "btn-help");
            rig.harness
                .query_all_by_label(&help)
                .last()
                .expect("Help button")
                .click();
            rig.harness.run_steps(8);
            assert_eq!(
                rig.shell.borrow().dialogs.open_help,
                Some(topic),
                "{locale:?} {cmd}: wrong help topic"
            );
            let title = label(&rig, title_key);
            assert_eq!(
                ActiveDialog::Help(topic).title(&rig.shell.borrow().catalog),
                title
            );
            assert!(
                rig.harness.query_all_by_label(&title).next().is_some(),
                "{locale:?} {cmd}: help window titled {title:?} not shown"
            );
            let other = label(&rig, "dlg-help-styles-title");
            assert_ne!(title, other);
        }
    }
}

/// Preferences > General (Import button) and Preferences > Advanced (Styles catalog folder +
/// Browse...) fit inside the owner's 725x485 window in EN and VI without controls overflowing
/// the dialog edge.
#[test]
fn w22_fix1_prefs_general_and_advanced_fit_owner_min() {
    let mut report = String::new();
    for locale in [Locale::En, Locale::Vi] {
        for ppp in [1.0, 2.0] {
            for (page, bottom_key) in [
                (ui_preferences::PrefsPage::General, "prefs-import-aegisub"),
                (ui_preferences::PrefsPage::Advanced, "prefs-adv-styles-dir"),
            ] {
                let mut rig = rig(locale, OWNER_MIN, ppp);
                let before = ids(&rig.harness);
                rig.shell.borrow_mut().execute_command("app/options");
                rig.shell.borrow_mut().prefs_dialog.active_page = page;
                rig.harness.run_steps(10);
                let Some(win) = top_layer_rect(&rig.harness, Order::Foreground) else {
                    let _ = writeln!(report, "{} {page:?}: Preferences did not open", rig.tag);
                    continue;
                };
                let tag = format!("{} {page:?}", rig.tag);
                let nodes = new_nodes(&rig.harness, &before);
                let target_lbl = label(&rig, bottom_key);
                let target_nodes: Vec<_> =
                    nodes.iter().filter(|(_, t, _)| t == &target_lbl).collect();
                if target_nodes.is_empty() {
                    let _ = writeln!(report, "{tag}: missing {bottom_key:?} ({target_lbl:?})");
                }
                for (role, t, r) in &nodes {
                    if matches!(
                        role,
                        egui::accesskit::Role::Button
                            | egui::accesskit::Role::TextInput
                            | egui::accesskit::Role::CheckBox
                            | egui::accesskit::Role::ComboBox
                            | egui::accesskit::Role::SpinButton
                    ) && r.width() > 0.0
                        && !win.expand(1.0).contains_rect(*r)
                    {
                        let _ = writeln!(report, "{tag}: {role:?} {t:?} {r:?} outside {win:?}");
                    }
                }
            }
        }
    }
    assert!(report.is_empty(), "{report}");
}

/// An x-only scrolling modal (such as MKV import at 725x485 @200% in VI) must never collapse its
/// body height and pin its footer over the top content row.
#[test]
fn w22_fix1_x_only_scroll_modal_footer_below_body() {
    let mut rig = rig(Locale::Vi, OWNER_MIN, 2.0);
    let before = ids(&rig.harness);
    rig.shell.borrow_mut().dialogs.open = Some(ActiveDialog::MkvImport);
    rig.harness.run_steps(6);
    let win = top_layer_rect(&rig.harness, Order::Foreground).expect("MKV import modal");
    let nodes = new_nodes(&rig.harness, &before);
    let cancel_lbl = label(&rig, "btn-cancel");
    let footer_btn = nodes
        .iter()
        .find(|(role, t, _)| *role == egui::accesskit::Role::Button && t == &cancel_lbl)
        .expect("Cancel footer button");
    assert!(
        win.expand(1.0).contains_rect(footer_btn.2),
        "MKV import footer {footer_btn:?} outside window {win:?}"
    );
    assert!(
        footer_btn.2.top() > win.top() + 100.0,
        "MKV import footer collapsed onto top of modal: footer {:?}, win {win:?}",
        footer_btn.2
    );
}
