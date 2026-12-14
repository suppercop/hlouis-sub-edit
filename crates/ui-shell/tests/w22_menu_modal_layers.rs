//! W22 K1 / K2 / layering: the owner's screen (2880x1800 @200 %) gives a 725x485 logical-point
//! window. There the Video menu was cut at the bottom and could not scroll (K1), and the
//! Preferences X sat on the app caption bar X (K2). These tests run the shell under a stand-in
//! caption bar, like `app` does, and check that every top menu and modal stays inside the client
//! area under it, can reach its last item, and takes only the clicks meant for it.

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
use ui_shell::AppShell;

struct ZeroClock;
impl Clock for ZeroClock {
    fn now_ns(&self) -> u64 {
        0
    }
}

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

/// Owner's work-size window in logical points (W21 GUI QA, 1450x970 px at 200 %), below the
/// app minimum and reachable through restored geometry.
const OWNER_MIN: Vec2 = Vec2::new(725.0, 485.0);
/// The app's real minimum window (`main.rs` `initial_viewport_metrics`), 1706x1111 px at 200 %.
const APP_MIN: Vec2 = Vec2::new(840.0, 520.0);

struct Rig {
    harness: Harness<'static>,
    shell: Rc<RefCell<AppShell>>,
    /// Bottom of the stand-in caption bar: nothing of the shell may be placed above it.
    caption_bottom: f32,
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
            // Stand-in for `app`'s caption bar: a top panel drawn before the shell, whose
            // min / max / close buttons are native on Windows and take any click over them.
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

fn node_ids(harness: &Harness<'_>) -> HashSet<String> {
    harness
        .query_all(By::new())
        .map(|n| format!("{:?}", n.accesskit_node().id()))
        .collect()
}

/// Labelled nodes that appeared since `before`, with their (unclipped) rects.
fn new_items(harness: &Harness<'_>, before: &HashSet<String>) -> Vec<(String, Rect)> {
    harness
        .query_all(By::new())
        .filter(|n| !before.contains(&format!("{:?}", n.accesskit_node().id())))
        .filter_map(|n| {
            let label = n.accesskit_node().label()?;
            (!label.is_empty()).then(|| (label, n.rect()))
        })
        .collect()
}

fn top_layer_rect(harness: &Harness<'_>, order: Order) -> Option<Rect> {
    harness.ctx.memory(|m| {
        let layer = m.areas().top_layer_id(order)?;
        m.area_rect(layer.id)
    })
}

fn wheel(harness: &mut Harness<'_>, at: Pos2, dy: f32) {
    harness.hover_at(at);
    harness.event(egui::Event::MouseWheel {
        unit: egui::MouseWheelUnit::Point,
        delta: Vec2::new(0.0, dy),
        phase: egui::TouchPhase::Move,
        source: egui::MouseWheelSource::Unknown,
        modifiers: egui::Modifiers::NONE,
    });
    harness.run();
}

/// Opens each top menu and checks it opens under the menu bar, inside the window, and that its
/// last item can be scrolled into view. Returns one line per problem.
fn check_top_menus(locale: Locale, size: Vec2, ppp: f32) -> String {
    let mut rig = rig(locale, size, ppp);
    let mut report = String::new();
    let menu_bar_bottom = rig
        .harness
        .query_all_by_label(&label(&rig, "menu-file"))
        .next()
        .map_or(rig.caption_bottom, |n| n.rect().bottom());
    for key in TOP_MENUS {
        let title = label(&rig, key);
        let before = node_ids(&rig.harness);
        rig.harness
            .query_all_by_label(&title)
            .next()
            .unwrap_or_else(|| panic!("{locale:?}: top menu {title:?} not found"))
            .click();
        rig.harness.run();
        let tag = format!("{locale:?} {}x{} @{ppp} {title}", size.x, size.y);
        let Some(popup) = top_layer_rect(&rig.harness, Order::Foreground) else {
            let _ = writeln!(report, "{tag}: menu did not open");
            continue;
        };
        let items = new_items(&rig.harness, &before);
        if items.is_empty() {
            let _ = writeln!(report, "{tag}: no menu items found");
        }
        if popup.top() < menu_bar_bottom - 0.5 {
            let _ = writeln!(
                report,
                "{tag}: popup top {:.1} covers the menu bar / caption (bar bottom {:.1})",
                popup.top(),
                menu_bar_bottom
            );
        }
        if popup.bottom() > size.y + 0.5 || popup.right() > size.x + 0.5 || popup.left() < -0.5 {
            let _ = writeln!(report, "{tag}: popup {popup:?} leaves the window");
        }
        // Scroll to the end: the last item must then lie inside the visible popup.
        for _ in 0..12 {
            wheel(&mut rig.harness, popup.center(), -400.0);
        }
        let items = new_items(&rig.harness, &before);
        if let Some((last, r)) = items
            .iter()
            .max_by(|a, b| a.1.bottom().total_cmp(&b.1.bottom()))
            && (r.bottom() > popup.bottom() + 0.5 || r.bottom() > size.y + 0.5)
        {
            let _ = writeln!(
                report,
                "{tag}: last item {last:?} bottom {:.1} unreachable (popup bottom {:.1}, window {:.1})",
                r.bottom(),
                popup.bottom(),
                size.y
            );
        }
        rig.harness.key_press(Key::Escape);
        rig.harness.run();
    }
    report
}

#[test]
fn w22_k1_every_top_menu_fits_and_scrolls_at_the_owner_min_window() {
    let mut report = String::new();
    for size in [OWNER_MIN, APP_MIN] {
        for locale in [Locale::En, Locale::Vi] {
            report.push_str(&check_top_menus(locale, size, 1.0));
        }
    }
    assert!(report.is_empty(), "{report}");
}

#[test]
fn w22_k1_top_menus_fit_at_every_display_scale() {
    let mut report = String::new();
    for ppp in [1.25, 1.5, 2.0] {
        for locale in [Locale::En, Locale::Vi] {
            report.push_str(&check_top_menus(locale, OWNER_MIN, ppp));
        }
    }
    assert!(report.is_empty(), "{report}");
}

/// Opens Preferences and returns the rects of its close X and footer buttons.
fn prefs_controls(rig: &Rig) -> (Rect, Vec<(String, Rect)>) {
    let close = label(rig, "dlg-close-window");
    let x = rig
        .harness
        .query_all_by_label(&close)
        .last()
        .map(|n| n.rect())
        .expect("Preferences close X");
    let footer = [
        "btn-ok",
        "btn-apply",
        "btn-cancel",
        "btn-help",
        "prefs-btn-reset-page",
    ]
    .into_iter()
    .filter_map(|k| rig.shell.borrow().catalog.get(k).map(str::to_owned))
    .filter_map(|l| {
        let r = rig.harness.query_all_by_label(&l).last()?.rect();
        Some((l, r))
    })
    .collect();
    (x, footer)
}

#[test]
fn w22_k2_preferences_stays_under_the_caption_bar_at_narrow_windows() {
    let mut report = String::new();
    for size in [
        OWNER_MIN,
        APP_MIN,
        Vec2::new(640.0, 420.0),
        Vec2::new(1280.0, 800.0),
    ] {
        for locale in [Locale::En, Locale::Vi] {
            let mut rig = rig(locale, size, 1.0);
            rig.shell.borrow_mut().execute_command("app/options");
            rig.harness.run_steps(16);
            let tag = format!("{locale:?} {}x{}", size.x, size.y);
            let (x, footer) = prefs_controls(&rig);
            if x.top() < rig.caption_bottom - 0.5 {
                let _ = writeln!(
                    report,
                    "{tag}: Preferences X {x:?} overlaps the caption bar (bottom {:.1})",
                    rig.caption_bottom
                );
            }
            if footer.len() < 5 {
                let _ = writeln!(report, "{tag}: footer buttons missing: {footer:?}");
            }
            for (l, r) in &footer {
                if r.top() < rig.caption_bottom || r.bottom() > size.y || r.right() > size.x {
                    let _ = writeln!(report, "{tag}: footer {l:?} {r:?} outside the client area");
                }
            }
            // The X must take the click: Preferences closes, nothing else happens.
            // A pointer click at the X centre: before W22 that point was on the caption bar,
            // whose native close button takes it.
            if let Some(n) = rig
                .harness
                .query_all_by_label(&label(&rig, "dlg-close-window"))
                .last()
            {
                n.click();
            }
            rig.harness.run_steps(16);
            if rig.shell.borrow().dialogs.open.is_some() {
                let _ = writeln!(report, "{tag}: clicking the Preferences X did not close it");
            }
        }
    }
    assert!(report.is_empty(), "{report}");
}

fn visible_orders(harness: &Harness<'_>, order: Order) -> usize {
    harness.ctx.memory(|m| {
        m.areas()
            .visible_layer_ids()
            .into_iter()
            .filter(|l| l.order == order)
            .count()
    })
}

/// Layering: with a modal open, the menu bar, toolbar tooltips and widgets behind it take no
/// input; a stacked Help window takes the clicks over Preferences and closes on its own.
#[test]
fn w22_layers_modal_blocks_menus_and_tooltips_behind_it_and_stacks_help() {
    let mut report = String::new();
    for locale in [Locale::En, Locale::Vi] {
        let mut rig = rig(locale, Vec2::new(1280.0, 800.0), 1.0);
        let tag = format!("{locale:?}");
        rig.shell.borrow_mut().execute_command("app/options");
        rig.harness.run_steps(16);
        let prefs = top_layer_rect(&rig.harness, Order::Foreground).expect("Preferences window");

        // 1. A click on the File menu title behind the modal opens no menu.
        let first_item = label(&rig, "menu-file-new");
        let before = rig.harness.query_all_by_label(&first_item).count();
        if let Some(n) = rig
            .harness
            .query_all_by_label(&label(&rig, "menu-file"))
            .next()
        {
            n.click();
        }
        rig.harness.run_steps(4);
        if rig.harness.query_all_by_label(&first_item).count() > before {
            let _ = writeln!(report, "{tag}: File menu opened over / behind Preferences");
            rig.harness.key_press(Key::Escape);
            rig.harness.run_steps(4);
        }

        // 2. Hovering the toolbar beside the modal shows no tooltip from behind it.
        let toolbar_y = rig.caption_bottom + 40.0;
        let hover_at = Pos2::new((prefs.left() - 20.0).max(10.0), toolbar_y);
        for _ in 0..40 {
            rig.harness.hover_at(hover_at);
            rig.harness.step();
        }
        if visible_orders(&rig.harness, Order::Tooltip) > 0 {
            let _ = writeln!(report, "{tag}: a tooltip from behind the modal is shown");
        }

        // 3. Help over Preferences: on top, takes the clicks, closes alone.
        if let Some(n) = rig
            .harness
            .query_all_by_label(&label(&rig, "btn-help"))
            .last()
        {
            n.click();
        }
        rig.harness.run_steps(16);
        if rig.shell.borrow().dialogs.open_help.is_none() {
            let _ = writeln!(report, "{tag}: Help did not open from Preferences");
            continue;
        }
        let ok = label(&rig, "btn-ok");
        let ok_pos = rig
            .harness
            .query_all_by_label(&ok)
            .map(|n| n.rect().center())
            .find(|p| prefs.contains(*p));
        if let Some(p) = ok_pos {
            let help = top_layer_rect(&rig.harness, Order::Foreground);
            // Click Preferences' OK only where Help does not cover it: the Help scrim must eat it.
            if help.is_none_or(|h| !h.contains(p)) {
                rig.harness.hover_at(p);
                rig.harness.event(egui::Event::PointerButton {
                    pos: p,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                });
                rig.harness.event(egui::Event::PointerButton {
                    pos: p,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::NONE,
                });
                rig.harness.run_steps(8);
                if rig.shell.borrow().dialogs.open.is_none() {
                    let _ = writeln!(report, "{tag}: a click through Help reached Preferences OK");
                    continue;
                }
            }
        }
        rig.harness.key_press(Key::Escape);
        rig.harness.run_steps(16);
        let s = rig.shell.borrow();
        if s.dialogs.open_help.is_some() {
            let _ = writeln!(report, "{tag}: Escape did not close the stacked Help");
        }
        if s.dialogs.open.is_none() {
            let _ = writeln!(report, "{tag}: Escape on Help also closed Preferences");
        }
    }
    assert!(report.is_empty(), "{report}");
}

/// W22 D15: an open dialog the user did not move re-centres when the main window is maximised.
#[test]
fn w22_d15_open_preferences_recentres_after_maximise() {
    let mut rig = rig(Locale::En, Vec2::new(840.0, 520.0), 1.0);
    rig.shell.borrow_mut().execute_command("app/options");
    rig.harness.run_steps(16);
    rig.harness.set_size(Vec2::new(1920.0, 1040.0));
    rig.harness.run_steps(16);
    let win = top_layer_rect(&rig.harness, Order::Foreground).expect("Preferences window");
    let client_center = Pos2::new(960.0, f32::midpoint(rig.caption_bottom, 1040.0));
    let off = win.center() - client_center;
    assert!(
        off.x.abs() < 24.0 && off.y.abs() < 24.0,
        "Preferences {win:?} not centred after maximise (offset {off:?})"
    );
}

/// W22 D13: Preferences > Advanced. Hovering a folder field whose path is fully visible shows
/// no tooltip (it only repeated the path and covered the row below); a path the field cuts
/// still shows the full path.
#[test]
fn w22_d13_folder_tooltip_only_when_the_path_is_cut() {
    let long_path = format!("C:/{}", "very_long_folder_name/".repeat(24));
    for (path, want_tooltip) in [("C:/subs/backup", false), (long_path.as_str(), true)] {
        let mut rig = rig(Locale::En, Vec2::new(1280.0, 800.0), 1.0);
        rig.shell.borrow_mut().settings.paths.autobackup_dir = path.to_owned();
        rig.shell.borrow_mut().execute_command("app/options");
        rig.harness.run_steps(8);
        let advanced = label(&rig, "prefs-page-advanced");
        rig.harness
            .query_all_by_label(&advanced)
            .last()
            .expect("Advanced page")
            .click();
        rig.harness.run_steps(8);
        let field = rig
            .harness
            .query_all_by_value(path)
            .last()
            .map(|n| n.rect())
            .expect("autobackup folder field");
        for _ in 0..60 {
            rig.harness.hover_at(field.center());
            rig.harness.step();
        }
        let shown = visible_orders(&rig.harness, Order::Tooltip) > 0;
        assert_eq!(
            shown, want_tooltip,
            "path {path:?}: tooltip shown = {shown}, field {field:?}"
        );
    }
}

/// W22 review: the scroll area that keeps menus and modal bodies inside a short window must
/// not eat clicks. A large window: the Video menu is full height (egui's 400 pt first-pass
/// area size must not stick) and the Style Editor holds still, so OK takes the click. A small
/// window: scroll to the end, then the last items still take the click.
#[test]
fn w22_clicks_reach_items_in_scrolled_menus_and_modal_footers() {
    let mut report = String::new();
    for size in [Vec2::new(1920.0, 1080.0), OWNER_MIN, APP_MIN] {
        let tag = format!("{}x{}", size.x, size.y);
        // 1. Video menu: "Show Overscan Mask" sits low in a 19-item menu.
        let mut rig = rig(Locale::En, size, 1.0);
        rig.shell.borrow_mut().file_menu.video_path_loaded = true;
        rig.harness.run_steps(2);
        rig.harness
            .query_all_by_label(&label(&rig, "menu-video"))
            .next()
            .expect("Video menu")
            .click();
        rig.harness.run();
        let popup = top_layer_rect(&rig.harness, Order::Foreground).expect("Video popup");
        // A tall window shows the whole menu: no scrolling there. A short one scrolls.
        if size.y < 700.0 {
            for _ in 0..12 {
                wheel(&mut rig.harness, popup.center(), -400.0);
            }
        }
        let item = label(&rig, "menu-vid-overscan");
        match rig.harness.query_all_by_label(&item).next() {
            Some(n) => {
                let r = n.rect();
                if !popup.expand(0.5).contains_rect(r) {
                    let _ = writeln!(report, "{tag}: {item:?} {r:?} outside popup {popup:?}");
                }
                n.click();
            }
            None => {
                let _ = writeln!(report, "{tag}: {item:?} not found");
            }
        }
        rig.harness.run();
        if !rig.shell.borrow().video.show_overscan {
            let _ = writeln!(report, "{tag}: click on {item:?} did not reach the item");
        }

        // 2. Style Editor: the dialog holds still, and OK (scrolled to if needed) takes the click.
        let mut rig = rig_with(Locale::En, size);
        rig.shell.borrow_mut().execute_command("tool/style_editor");
        rig.harness.run_steps(16);
        let ok = label(&rig, "btn-ok");
        let win_a = top_layer_rect(&rig.harness, Order::Foreground);
        rig.harness.run_steps(8);
        let win_b = top_layer_rect(&rig.harness, Order::Foreground);
        if let (Some(a), Some(b)) = (win_a, win_b)
            && (a.min - b.min).length() + (a.max - b.max).length() > 0.5
        {
            let _ = writeln!(report, "{tag}: Style Editor still moves: {a:?} -> {b:?}");
        }
        if let Some(w) = win_b {
            for _ in 0..10 {
                wheel(&mut rig.harness, w.center(), -400.0);
            }
        }
        match rig.harness.query_all_by_label(&ok).last() {
            Some(n) => n.click(),
            None => {
                let _ = writeln!(report, "{tag}: Style Editor OK not found");
            }
        }
        rig.harness.run_steps(8);
        if rig.shell.borrow().dialogs.open == Some(ui_dialogs::ActiveDialog::StyleEditor) {
            let _ = writeln!(report, "{tag}: Style Editor OK did not take the click");
        }
    }
    assert!(report.is_empty(), "{report}");
}

fn rig_with(locale: Locale, size: Vec2) -> Rig {
    rig(locale, size, 1.0)
}
