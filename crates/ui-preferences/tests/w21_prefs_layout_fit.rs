//! W21: Check text ink and window bounds in the real Preferences modal before and after
//! scrolling. Covers English and Vietnamese at 100–200% scale, including the 1450×970
//! Windows QA window, minimum dialog size, and the alternate AccessKit path.

use std::fmt::Write as _;

use commands::CommandRegistry;
use egui::epaint::{ClippedShape, Shape};
use egui::{Id, Pos2, Rect, Vec2};
use i18n_catalog::{Catalog, Locale};
use settings::AppSettings;
use theme::ThemeSpec;
use ui_preferences::{
    PREFERENCES_MIN_SIZE, PreferencesDialogState, PrefsPage, show_preferences_dialog,
};
use ui_theme::{FontConfig, ThemeController};

const SCALES: [f32; 4] = [1.0, 1.25, 1.5, 2.0];
/// Physical window sizes: the W19 QA window, a smaller laptop window and a small window.
const WINDOWS: [(f32, f32); 3] = [(1450.0, 970.0), (1280.0, 800.0), (1024.0, 700.0)];

/// A window smaller than the dialog's minimum (plus the modal's 8 pt margin) cannot show the
/// minimum dialog at all, so it is outside the "down to the dialog's minimum" range.
fn window_fits_min(phys: (f32, f32), ppp: f32) -> bool {
    phys.0 / ppp >= PREFERENCES_MIN_SIZE.x + 8.0 && phys.1 / ppp >= PREFERENCES_MIN_SIZE.y + 8.0
}

#[derive(Clone, Copy, Debug)]
enum DialogSize {
    Default,
    Minimum,
}

#[derive(Clone, Copy, Debug)]
struct Case {
    page: PrefsPage,
    locale: Locale,
    ppp: f32,
    phys: (f32, f32),
    size: DialogSize,
    a11y: bool,
}

struct TextRun {
    text: String,
    rect: Rect,
    clip: Rect,
}

fn collect_text(shapes: &[ClippedShape]) -> Vec<TextRun> {
    fn visit(shape: &Shape, clip: Rect, out: &mut Vec<TextRun>) {
        match shape {
            Shape::Text(t) => {
                let text = t.galley.job.text.trim();
                // The empty space beside a short last line is usable for the next widget.
                // Inspect actual per-row ink, not the union of a multi-line label's bounds.
                for row in &t.galley.rows {
                    let rect = row
                        .visuals
                        .mesh_bounds
                        .translate(t.pos.to_vec2() + row.pos.to_vec2());
                    if rect.is_positive() {
                        out.push(TextRun {
                            text: text.to_owned(),
                            rect,
                            clip,
                        });
                    }
                }
            }
            Shape::Vec(v) => {
                for s in v {
                    visit(s, clip, out);
                }
            }
            _ => {}
        }
    }
    let mut out = Vec::new();
    for cs in shapes {
        visit(&cs.shape, cs.clip_rect, &mut out);
    }
    out
}

fn settings_for_test() -> AppSettings {
    let mut settings = AppSettings::default();
    settings.spellcheck.user_dictionary = vec!["kanji".to_owned(), "op".to_owned()];
    settings.automation.autoload_dirs = vec!["C:/scripts/extra".to_owned()];
    settings
}

/// Renders `case` and returns every layout violation found on the settled frame.
fn violations(case: Case) -> Vec<String> {
    let cat = Catalog::for_locale(case.locale);
    let ctx = egui::Context::default();
    let mut theme_ctl = ThemeController::new(ThemeSpec::Light, FontConfig::default());
    theme_ctl.install_fonts(&ctx);
    theme_ctl.apply_style(&ctx);
    ctx.set_pixels_per_point(case.ppp);
    if case.a11y {
        ctx.enable_accesskit();
    }
    let mut state = PreferencesDialogState::default();
    state.active_page = case.page;
    let mut settings = settings_for_test();
    let mut cmds = CommandRegistry::new_default();
    let screen = Rect::from_min_size(
        Pos2::ZERO,
        Vec2::new(case.phys.0 / case.ppp, case.phys.1 / case.ppp),
    );
    let def = match case.size {
        DialogSize::Default => Vec2::new(880.0, 495.0), // ActiveDialog::Preferences.default_size()
        DialogSize::Minimum => PREFERENCES_MIN_SIZE,
    };
    let win_id = Id::unique("w21_prefs_modal");
    let mut render = |events| {
        let mut out = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen),
                events,
                ..Default::default()
            },
            |ui| {
                let pal = theme_ctl.palette().clone();
                let _ = ui_theme::show_modal_dialog_window_with_min(
                    ui.ctx(),
                    win_id,
                    "Preferences",
                    "Close",
                    def,
                    PREFERENCES_MIN_SIZE,
                    true,
                    &pal,
                    |ui| {
                        let _ = show_preferences_dialog(
                            ui,
                            &mut state,
                            &mut settings,
                            &mut theme_ctl,
                            &mut cmds,
                            &cat,
                        );
                    },
                );
            },
        );
        out.textures_delta.clear();
        out.shapes
    };
    for _ in 0..3 {
        render(Vec::new());
    }
    let first = render(Vec::new());
    let win = ctx
        .memory(|m| m.area_rect(win_id))
        .expect("modal window rect");
    let mut errs = check_geometry(case, &first, screen, win);
    // Scroll the actual page with a wheel event. A clipped or missing last control
    // must not pass simply because egui omitted its shape from the first frame.
    let pos = win.center_top() + Vec2::new(0.0, 70.0);
    render(vec![
        egui::Event::PointerMoved(pos),
        egui::Event::MouseWheel {
            unit: egui::MouseWheelUnit::Point,
            delta: Vec2::new(0.0, -5000.0),
            modifiers: egui::Modifiers::NONE,
            phase: egui::TouchPhase::Move,
            source: egui::MouseWheelSource::Unknown,
        },
    ]);
    // The pointer leaves after the wheel so a hover tooltip (e.g. the undo-steps hint) is not
    // taken for page text; every check below still runs on the scrolled page.
    let last = render(vec![egui::Event::PointerGone]);
    let win = ctx
        .memory(|m| m.area_rect(win_id))
        .expect("modal window rect");
    errs.extend(check_geometry(case, &last, screen, win));
    let last_key = last_control_key(case.page);
    let texts = collect_text(&last);
    for key in [last_key, "btn-help"] {
        let label = cat.get(key).expect("localized Preferences control");
        if !texts
            .iter()
            .any(|t| t.text == label && t.clip.expand(1.0).contains_rect(t.rect))
        {
            errs.push(format!("{key} not reachable after scrolling"));
        }
    }
    errs
}

/// Catalog key of the bottom-most control of each page.
fn last_control_key(page: PrefsPage) -> &'static str {
    match page {
        PrefsPage::General => "prefs-import-aegisub",
        PrefsPage::Audio => "prefs-audio-draw-video-pos",
        PrefsPage::Video => "prefs-video-check-res",
        PrefsPage::InterfaceColours => "prefs-iface-header-tint",
        PrefsPage::Spelling => "prefs-spell-user-dict-clear",
        PrefsPage::Advanced => "prefs-adv-styles-dir",
        PrefsPage::Hotkeys => unreachable!(),
    }
}

fn check_geometry(case: Case, shapes: &[ClippedShape], screen: Rect, win: Rect) -> Vec<String> {
    let mut errs = Vec::new();
    let tol = 1.0_f32;
    if !screen.expand(tol).contains_rect(win) {
        errs.push(format!(
            "dialog window {win:?} leaves the app window {screen:?}"
        ));
    }
    let texts = collect_text(shapes);
    assert!(texts.len() > 10, "{case:?}: expected a rendered page");
    let mut visible: Vec<(usize, Rect)> = Vec::new();
    for (i, t) in texts.iter().enumerate() {
        let vis = t.rect.intersect(t.clip);
        if !vis.is_positive() {
            continue; // scrolled out of view / culled
        }
        visible.push((i, vis));
        let clipped_x = t.rect.min.x < t.clip.min.x - tol || t.rect.max.x > t.clip.max.x + tol;
        let clipped_y = t.rect.min.y < t.clip.min.y - tol || t.rect.max.y > t.clip.max.y + tol;
        // Only a nested vertical scroll viewport (the page body) may cut text at its top/bottom.
        let nested_viewport = t.clip.min.y > win.min.y + 20.0 && t.clip.max.y < win.max.y - 20.0;
        if clipped_x || (clipped_y && !nested_viewport) {
            errs.push(format!(
                "text {:?} at {:?} is clipped by {:?}",
                t.text, t.rect, t.clip
            ));
        }
        if !win.expand(tol).contains_rect(vis) {
            errs.push(format!(
                "text {:?} at {:?} is drawn outside the dialog {win:?}",
                t.text, t.rect
            ));
        }
    }
    for a in 0..visible.len() {
        for b in (a + 1)..visible.len() {
            let ra = visible[a].1.shrink(0.75);
            let rb = visible[b].1.shrink(0.75);
            let inter = ra.intersect(rb);
            if inter.is_positive() && inter.area() > 1.0 {
                errs.push(format!(
                    "text {:?} {:?} overlaps text {:?} {:?}",
                    texts[visible[a].0].text, ra, texts[visible[b].0].text, rb
                ));
            }
        }
    }
    errs
}

fn run_matrix(cases: impl IntoIterator<Item = Case>) {
    let mut report = String::new();
    let mut bad_cases = 0usize;
    let mut total = 0usize;
    for case in cases {
        total += 1;
        let errs = violations(case);
        if !errs.is_empty() {
            bad_cases += 1;
            let _ = writeln!(report, "{case:?}: {} problem(s)", errs.len());
            for e in errs.iter().take(6) {
                let _ = writeln!(report, "    {e}");
            }
        }
    }
    assert!(
        bad_cases == 0,
        "{bad_cases}/{total} Preferences layouts overflow, clip or overlap:\n{report}"
    );
}

fn matrix(pages: &[PrefsPage], a11y: bool) -> Vec<Case> {
    let mut cases = Vec::new();
    for &page in pages {
        for locale in [Locale::En, Locale::Vi] {
            for ppp in SCALES {
                for phys in WINDOWS {
                    if !window_fits_min(phys, ppp) {
                        continue;
                    }
                    for size in [DialogSize::Default, DialogSize::Minimum] {
                        cases.push(Case {
                            page,
                            locale,
                            ppp,
                            phys,
                            size,
                            a11y,
                        });
                    }
                }
            }
        }
    }
    cases
}

#[test]
fn w21_general_page_fits_without_overlap_or_clipping() {
    run_matrix(matrix(&[PrefsPage::General], false));
}

#[test]
fn w21_audio_page_fits_without_overlap_or_clipping() {
    run_matrix(matrix(&[PrefsPage::Audio], false));
}

#[test]
fn w21_video_page_fits_without_overlap_or_clipping() {
    run_matrix(matrix(&[PrefsPage::Video], false));
}

#[test]
fn w21_interface_page_fits_without_overlap_or_clipping() {
    run_matrix(matrix(&[PrefsPage::InterfaceColours], false));
}

#[test]
fn w21_spelling_page_fits_without_overlap_or_clipping() {
    run_matrix(matrix(&[PrefsPage::Spelling], false));
}

#[test]
fn w21_advanced_page_fits_without_overlap_or_clipping() {
    run_matrix(matrix(&[PrefsPage::Advanced], false));
}

/// Screen readers / UI Automation switch the fast pages to their AccessKit paths: check those too
/// on the W19 QA window at 150 % and 200 %.
#[test]
fn w21_all_pages_fit_with_accesskit_active() {
    let mut cases = Vec::new();
    for page in PrefsPage::ALL {
        for locale in [Locale::En, Locale::Vi] {
            for ppp in [1.5, 2.0] {
                for size in [DialogSize::Default, DialogSize::Minimum] {
                    cases.push(Case {
                        page,
                        locale,
                        ppp,
                        phys: WINDOWS[0],
                        size,
                        a11y: true,
                    });
                }
            }
        }
    }
    run_matrix(cases);
}

/// When the app window has room, the dialog grows to show the whole page as on main: the last
/// control of every page (in particular the Interface page's two Grid tint rows) and the footer
/// must be fully visible without scrolling. Only a page taller than the screen allows may scroll.
#[test]
fn w21_pages_need_no_scrolling_when_the_screen_has_room() {
    let mut report = String::new();
    for page in PrefsPage::ALL {
        for locale in [Locale::En, Locale::Vi] {
            let cat = Catalog::for_locale(locale);
            let ctx = egui::Context::default();
            let mut theme_ctl = ThemeController::new(ThemeSpec::Light, FontConfig::default());
            theme_ctl.install_fonts(&ctx);
            theme_ctl.apply_style(&ctx);
            let mut state = PreferencesDialogState::default();
            state.active_page = page;
            let mut settings = settings_for_test();
            let mut cmds = CommandRegistry::new_default();
            let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(1920.0, 1080.0));
            let win_id = Id::unique("w21_prefs_room");
            let mut shapes = Vec::new();
            for _ in 0..5 {
                let mut out = ctx.run_ui(
                    egui::RawInput {
                        screen_rect: Some(screen),
                        ..Default::default()
                    },
                    |ui| {
                        let pal = theme_ctl.palette().clone();
                        let _ = ui_theme::show_modal_dialog_window_with_min(
                            ui.ctx(),
                            win_id,
                            "Preferences",
                            "Close",
                            Vec2::new(880.0, 495.0),
                            PREFERENCES_MIN_SIZE,
                            true,
                            &pal,
                            |ui| {
                                let _ = show_preferences_dialog(
                                    ui,
                                    &mut state,
                                    &mut settings,
                                    &mut theme_ctl,
                                    &mut cmds,
                                    &cat,
                                );
                            },
                        );
                    },
                );
                out.textures_delta.clear();
                shapes = out.shapes;
            }
            let texts = collect_text(&shapes);
            for key in [last_control_key(page), "btn-help"] {
                let label = cat.get(key).expect("localized Preferences control");
                let rows: Vec<&TextRun> = texts.iter().filter(|t| t.text == label).collect();
                if rows.is_empty()
                    || rows
                        .iter()
                        .any(|t| !t.clip.expand(1.0).contains_rect(t.rect))
                {
                    let _ = writeln!(
                        report,
                        "{page:?} {locale:?}: {key} is cut off or hidden without scrolling"
                    );
                }
            }
        }
    }
    assert!(report.is_empty(), "{report}");
}

/// Presses the primary button at `grip`, drags to `target` over several frames and releases.
fn drag_corner(frame: &mut impl FnMut(Vec<egui::Event>), grip: Pos2, target: Pos2) {
    frame(vec![egui::Event::PointerMoved(grip)]);
    frame(vec![egui::Event::PointerButton {
        pos: grip,
        button: egui::PointerButton::Primary,
        pressed: true,
        modifiers: egui::Modifiers::NONE,
    }]);
    for step in 1..=8_u8 {
        let t = f32::from(step) / 8.0;
        frame(vec![egui::Event::PointerMoved(grip + (target - grip) * t)]);
    }
    frame(vec![egui::Event::PointerButton {
        pos: target,
        button: egui::PointerButton::Primary,
        pressed: false,
        modifiers: egui::Modifiers::NONE,
    }]);
}

/// W21 GUI QA L1: dragging the dialog's bottom-right corner inward must shrink it down to
/// `PREFERENCES_MIN_SIZE` (the page reflows) instead of jumping back to the two-column width.
/// Checks every page in English and Vietnamese, with the window first opened wide.
#[test]
fn w21_dialog_shrinks_to_min_size_when_dragged() {
    let mut report = String::new();
    for page in PrefsPage::ALL {
        if page == PrefsPage::Hotkeys {
            continue;
        }
        for locale in [Locale::En, Locale::Vi] {
            let cat = Catalog::for_locale(locale);
            let ctx = egui::Context::default();
            let mut theme_ctl = ThemeController::new(ThemeSpec::Light, FontConfig::default());
            theme_ctl.install_fonts(&ctx);
            theme_ctl.apply_style(&ctx);
            let mut state = PreferencesDialogState::default();
            state.active_page = page;
            let mut settings = settings_for_test();
            let mut cmds = CommandRegistry::new_default();
            let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(1300.0, 800.0));
            let win_id = Id::unique("w21_prefs_drag");
            let mut shapes = Vec::new();
            let mut frame = |events: Vec<egui::Event>| {
                let mut out = ctx.run_ui(
                    egui::RawInput {
                        screen_rect: Some(screen),
                        events,
                        ..Default::default()
                    },
                    |ui| {
                        let pal = theme_ctl.palette().clone();
                        let _ = ui_theme::show_modal_dialog_window_with_min(
                            ui.ctx(),
                            win_id,
                            "Preferences",
                            "Close",
                            Vec2::new(880.0, 495.0),
                            PREFERENCES_MIN_SIZE,
                            true,
                            &pal,
                            |ui| {
                                let _ = show_preferences_dialog(
                                    ui,
                                    &mut state,
                                    &mut settings,
                                    &mut theme_ctl,
                                    &mut cmds,
                                    &cat,
                                );
                            },
                        );
                    },
                );
                out.textures_delta.clear();
                shapes = out.shapes;
            };
            for _ in 0..4 {
                frame(Vec::new());
            }
            let win_rect = || ctx.memory(|m| m.area_rect(win_id)).expect("modal rect");
            let start = win_rect();
            drag_corner(
                &mut frame,
                start.max - Vec2::splat(3.0),
                start.min + Vec2::new(300.0, 200.0),
            );
            for _ in 0..4 {
                frame(Vec::new());
            }
            let end = win_rect();
            // The window frame adds its margins around the minimum content size.
            if end.width() > PREFERENCES_MIN_SIZE.x + 40.0
                || end.height() > PREFERENCES_MIN_SIZE.y + 80.0
            {
                let _ = writeln!(
                    report,
                    "{page:?} {locale:?}: dragged from {:?} but stayed {:?}",
                    start.size(),
                    end.size()
                );
            }
            let case = Case {
                page,
                locale,
                ppp: 1.0,
                phys: (1300.0, 800.0),
                size: DialogSize::Minimum,
                a11y: false,
            };
            for e in check_geometry(case, &shapes, screen, end) {
                let _ = writeln!(report, "{page:?} {locale:?} after shrink: {e}");
            }
        }
    }
    assert!(report.is_empty(), "{report}");
}

/// Keep the trace label and its combo together, including the 842x550 Windows case where
/// only the label fit beside the sandbox checkbox and the value wrapped to the far left.
#[test]
fn w21_trace_level_label_never_breaks() {
    let mut report = String::new();
    for locale in [Locale::En, Locale::Vi] {
        let cat = Catalog::for_locale(locale);
        let label = cat.get("prefs-adv-trace-level").expect("trace level label");
        let value = cat.get("prefs-adv-trace-3").expect("default trace level");
        for (ppp, size_px) in SCALES
            .map(|ppp| (ppp, Vec2::new(1450.0, 970.0)))
            .into_iter()
            .chain([(1.0, Vec2::new(842.0, 550.0))])
        {
            for size in [DialogSize::Default, DialogSize::Minimum] {
                let ctx = egui::Context::default();
                let mut theme_ctl = ThemeController::new(ThemeSpec::Light, FontConfig::default());
                theme_ctl.install_fonts(&ctx);
                theme_ctl.apply_style(&ctx);
                ctx.set_pixels_per_point(ppp);
                let mut state = PreferencesDialogState::default();
                state.active_page = PrefsPage::Advanced;
                let mut settings = settings_for_test();
                let mut cmds = CommandRegistry::new_default();
                let screen = Rect::from_min_size(Pos2::ZERO, size_px / ppp);
                let def = match size {
                    DialogSize::Default => Vec2::new(880.0, 495.0),
                    DialogSize::Minimum => PREFERENCES_MIN_SIZE,
                };
                let win_id = Id::unique("w21_trace_label");
                let mut shapes = Vec::new();
                for _ in 0..5 {
                    let mut out = ctx.run_ui(
                        egui::RawInput {
                            screen_rect: Some(screen),
                            ..Default::default()
                        },
                        |ui| {
                            let pal = theme_ctl.palette().clone();
                            let _ = ui_theme::show_modal_dialog_window_with_min(
                                ui.ctx(),
                                win_id,
                                "Preferences",
                                "Close",
                                def,
                                PREFERENCES_MIN_SIZE,
                                true,
                                &pal,
                                |ui| {
                                    let _ = show_preferences_dialog(
                                        ui,
                                        &mut state,
                                        &mut settings,
                                        &mut theme_ctl,
                                        &mut cmds,
                                        &cat,
                                    );
                                },
                            );
                        },
                    );
                    out.textures_delta.clear();
                    shapes = out.shapes;
                }
                let texts = collect_text(&shapes);
                let mut labels = texts.iter().filter(|t| t.text == label);
                let combo = texts.iter().find(|t| t.text == value).expect("trace combo");
                let lbl = labels.next().expect("trace label");
                if labels.next().is_some()
                    || lbl.rect.right() > combo.rect.left()
                    || !lbl.rect.y_range().intersects(combo.rect.y_range())
                {
                    let _ = writeln!(
                        report,
                        "{locale:?} {size_px:?} {ppp} {size:?}: trace label {:?}, value {:?}",
                        lbl.rect, combo.rect
                    );
                }
            }
        }
    }
    assert!(report.is_empty(), "{report}");
}
