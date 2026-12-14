//! W21 GUI QA L3: the Preferences Help texts name menu paths ("Edit -> Auto-Save on Close").
//! Check each path against the real menu bar: open every top menu, find the one that really
//! contains the item, and require the help text to name that menu, in English and Vietnamese.

#![forbid(unsafe_code)]

use std::cell::RefCell;
use std::fmt::Write as _;
use std::rc::Rc;

use ass_core::ScriptFile;
use egui::{Key, Vec2};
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

/// (help text key, menu item key) for every menu path the Preferences Help texts name.
const HELP_MENU_ITEMS: [(&str, &str); 5] = [
    ("dlg-help-prefs-general-startup", "menu-view-language"),
    ("dlg-help-prefs-general-startup", "menu-file-auto-save"),
    ("dlg-help-prefs-audio-timing", "menu-aud-spatial-sound"),
    ("dlg-help-prefs-video-engine", "menu-vid-hdr-mode"),
    ("dlg-help-prefs-interface-theme", "menu-view-theme"),
];

#[test]
fn w21_prefs_help_menu_paths_match_the_real_menu_bar() {
    let mut report = String::new();
    for locale in [Locale::En, Locale::Vi] {
        let shell = Rc::new(RefCell::new(AppShell::new(ScriptFile::new_default())));
        shell.borrow_mut().set_locale(locale);
        let s_ui = Rc::clone(&shell);
        let mut inited = false;
        let mut harness = Harness::builder()
            .with_size(Vec2::new(1280.0, 800.0))
            .with_accessibility_check(false)
            .build_ui(move |ui| {
                ui.ctx()
                    .set_missing_glyph_policy(egui::MissingGlyphPolicy::Tofu);
                let mut s = s_ui.borrow_mut();
                if !inited {
                    s.theme.install_fonts(ui.ctx());
                    inited = true;
                }
                s.show(ui, None, None, &ZeroClock);
            });
        harness.run_steps(2);

        let cat = shell.borrow().catalog.clone();
        let label = |key: &str| cat.get(key).expect("localized menu label").to_owned();
        for (help_key, item_key) in HELP_MENU_ITEMS {
            let item = label(item_key);
            let closed = harness.query_all_by_label(&item).count();
            let mut owners = Vec::new();
            for menu_key in TOP_MENUS {
                let menu = label(menu_key);
                harness
                    .query_all_by_label(&menu)
                    .next()
                    .unwrap_or_else(|| panic!("{locale:?}: top menu {menu:?} not found"))
                    .click();
                harness.run();
                if harness.query_all_by_label(&item).count() > closed {
                    owners.push(menu);
                }
                harness.key_press(Key::Escape);
                harness.run();
            }
            let help = cat.get(help_key).expect("help text");
            match owners.as_slice() {
                [menu] => {
                    let path = format!("{menu} -> {item}");
                    if !help.contains(&path) {
                        let _ = writeln!(
                            report,
                            "{locale:?}: {help_key} must say {path:?} (the item is in {menu})"
                        );
                    }
                }
                other => {
                    let _ = writeln!(
                        report,
                        "{locale:?}: {item:?} found in top menus {other:?}, expected exactly one"
                    );
                }
            }
        }
    }
    assert!(report.is_empty(), "{report}");
}
