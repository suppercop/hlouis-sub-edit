//! W24-HOST RED->GREEN regression tests for `ui-dialogs-extra`:
//! `#16` (`PasteOver` & `SortLines` Enter confirmation), `#N8` (`DummyVideo` color button a11y),
//! and `#20` (`VideoDetails` long `File name:` no tail clipping).

use edit_ops::SortKey;
use egui::{Key, Vec2};
use egui_kittest::Harness;
use egui_kittest::kittest::Queryable as _;
use i18n_catalog::{Catalog, Locale};
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use ui_dialogs_extra::dummy_video::{DummyVideoDialogState, show_dummy_video_dialog};
use ui_dialogs_extra::paste_over::{PasteOverAction, PasteOverState, show_paste_over};
use ui_dialogs_extra::sort::{SortDialogAction, SortDialogState, show_sort_dialog};
use ui_dialogs_extra::video_details::{VideoDetailsInfo, show_video_details};

#[test]
fn w24_16_paste_over_accepts_enter_to_confirm() {
    let st = Rc::new(RefCell::new((
        PasteOverState::default(),
        PasteOverAction::None,
    )));
    let st_ui = Rc::clone(&st);
    let cat = Catalog::for_locale(Locale::En);
    let fonts = ui_theme::build_font_definitions(&ui_theme::FontConfig::default());
    let mut inited = false;
    let mut h = Harness::builder()
        .with_size(Vec2::new(420.0, 320.0))
        .with_accessibility_check(false)
        .build_ui(move |ui| {
            if !inited {
                ui.ctx().set_fonts(fonts.clone());
                inited = true;
            }
            let mut g = st_ui.borrow_mut();
            let (ref mut po, ref mut act) = *g;
            let res = show_paste_over(ui, po, 2, 3, &cat);
            if res != PasteOverAction::None {
                *act = res;
            }
        });
    h.run();
    assert_eq!(st.borrow().1, PasteOverAction::None);

    h.key_press(Key::Enter);
    h.run();
    assert!(
        matches!(st.borrow().1, PasteOverAction::Apply(_)),
        "Enter in PasteOver must emit Apply, got {:?}",
        st.borrow().1
    );
}

#[test]
fn w24_16_sort_lines_accepts_enter_to_confirm() {
    let st = Rc::new(RefCell::new((
        SortDialogState::default(),
        SortDialogAction::None,
    )));
    let st_ui = Rc::clone(&st);
    let cat = Catalog::for_locale(Locale::En);
    let fonts = ui_theme::build_font_definitions(&ui_theme::FontConfig::default());
    let mut inited = false;
    let mut h = Harness::builder()
        .with_size(Vec2::new(420.0, 320.0))
        .with_accessibility_check(false)
        .build_ui(move |ui| {
            if !inited {
                ui.ctx().set_fonts(fonts.clone());
                inited = true;
            }
            let mut g = st_ui.borrow_mut();
            let (ref mut sd, ref mut act) = *g;
            let res = show_sort_dialog(ui, sd, 3, &cat);
            if res != SortDialogAction::None {
                *act = res;
            }
        });
    h.run();
    assert_eq!(st.borrow().1, SortDialogAction::None);

    h.key_press(Key::Enter);
    h.run();
    assert_eq!(
        st.borrow().1,
        SortDialogAction::Apply {
            key: SortKey::Start,
            reverse: false,
            selected_only: false,
        },
        "Enter in SortLines must emit Apply"
    );
}

#[test]
fn w24_n8_dummy_video_color_button_uses_localized_a11y_label_not_raw_salt() {
    for (locale, expected) in [
        (Locale::En, "Dummy video color"),
        (Locale::Vi, "Màu video giả lập"),
    ] {
        let mut state = DummyVideoDialogState::default();
        let cat = Catalog::for_locale(locale);
        let fonts = ui_theme::build_font_definitions(&ui_theme::FontConfig::default());
        let mut inited = false;
        let mut h = Harness::builder()
            .with_size(Vec2::new(460.0, 340.0))
            .with_accessibility_check(false)
            .build_ui(move |ui| {
                if !inited {
                    ui.ctx().set_fonts(fonts.clone());
                    inited = true;
                }
                let _ = show_dummy_video_dialog(ui, &mut state, &cat);
            });
        h.run();

        assert!(
            h.query_by_label("dummy_vid_color").is_none(),
            "raw id_salt `dummy_vid_color` leaked to a11y in {locale:?}"
        );
        assert!(
            h.query_by_label(expected).is_some(),
            "missing localized Dummy Video color label `{expected}` in {locale:?}"
        );
    }
}

#[test]
fn w24_live20_video_details_long_filename_wraps_inside_dialog_without_clipping() {
    let long_name =
        "synthetic_very_long_episode_release_group_1080p_hevc_10bit_flac_dual_audio_v2.mkv";
    let info = VideoDetailsInfo {
        source_name: long_name.to_owned(),
        width: 1920,
        height: 1080,
        ..VideoDetailsInfo::default()
    };
    let cat = Catalog::for_locale(Locale::En);
    let fonts = ui_theme::build_font_definitions(&ui_theme::FontConfig::default());
    let mut inited = false;
    let closed = Rc::new(Cell::new(false));
    let closed_ui = Rc::clone(&closed);
    let mut h = Harness::builder()
        .with_size(Vec2::new(460.0, 520.0))
        .with_accessibility_check(false)
        .build_ui(move |ui| {
            if !inited {
                ui.ctx().set_fonts(fonts.clone());
                inited = true;
            }
            if show_video_details(ui, &info, &cat) {
                closed_ui.set(true);
            }
        });
    h.run();

    let fn_node = h.get_by_role_and_label(egui::accesskit::Role::MultilineTextInput, "File name:");
    let rect = fn_node.rect();
    assert!(
        rect.right() <= 460.0,
        "File name field overflowed dialog width: {rect:?}"
    );
    assert!(
        rect.height() >= 28.0,
        "long File name should wrap across >= 2 lines instead of singleline tail clip: {rect:?}"
    );
}
