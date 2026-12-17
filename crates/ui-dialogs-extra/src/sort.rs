//! Aegisub Sort Lines dialog backed by [`edit_ops::SortKey`] and [`edit_ops::stable_sort`].

use edit_ops::SortKey;
use egui::Ui;
use i18n_catalog::Catalog;

/// Outcome emitted by [`show_sort_dialog`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SortDialogAction {
    None,
    Apply {
        key: SortKey,
        reverse: bool,
        selected_only: bool,
    },
    Cancel,
}

/// Persistent UI state for the Sort Lines dialog.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SortDialogState {
    pub key: SortKey,
    pub reverse: bool,
    pub selected_only: bool,
}

impl Default for SortDialogState {
    fn default() -> Self {
        Self {
            key: SortKey::Start,
            reverse: false,
            selected_only: false,
        }
    }
}

/// Renders the Sort Lines dialog into `ui`.
pub fn show_sort_dialog(
    ui: &mut Ui,
    state: &mut SortDialogState,
    selected_count: usize,
    catalog: &Catalog,
) -> SortDialogAction {
    let popup_was_open = egui::Popup::is_any_open(ui.ctx());
    let mut action = SortDialogAction::None;
    let can_sort_selected = selected_count >= 2;
    if !can_sort_selected {
        state.selected_only = false;
    }

    crate::hud::cyber_card_visuals(
        ui,
        catalog
            .get("dlg-sort-heading")
            .unwrap_or("Sort subtitle lines by:"),
        |ui| {
            ui.columns(2, |cols| {
                cols[0].radio_value(
                    &mut state.key,
                    SortKey::Start,
                    catalog.get("dlg-sort-key-start").unwrap_or("Start Time"),
                );
                cols[0].radio_value(
                    &mut state.key,
                    SortKey::End,
                    catalog.get("dlg-sort-key-end").unwrap_or("End Time"),
                );
                cols[0].radio_value(
                    &mut state.key,
                    SortKey::Style,
                    catalog.get("dlg-sort-key-style").unwrap_or("Style"),
                );
                cols[1].radio_value(
                    &mut state.key,
                    SortKey::Actor,
                    catalog.get("dlg-sort-key-actor").unwrap_or("Actor"),
                );
                cols[1].radio_value(
                    &mut state.key,
                    SortKey::Effect,
                    catalog.get("dlg-sort-key-effect").unwrap_or("Effect"),
                );
                cols[1].radio_value(
                    &mut state.key,
                    SortKey::Layer,
                    catalog.get("dlg-sort-key-layer").unwrap_or("Layer"),
                );
            });
        },
    );

    ui.add_space(4.0);
    crate::hud::cyber_card_visuals(ui, "", |ui| {
        ui.checkbox(
            &mut state.reverse,
            catalog
                .get("dlg-sort-reverse")
                .unwrap_or("Reverse order (descending)"),
        );
        ui.horizontal(|ui| {
            ui.radio_value(
                &mut state.selected_only,
                false,
                catalog.get("dlg-sort-all-lines").unwrap_or("All lines"),
            );
            let sel_str = selected_count.to_string();
            let mut sel_lbl = String::new();
            if !catalog.format_into(
                "dlg-sort-selected-only",
                &[("count", &sel_str)],
                &mut sel_lbl,
            ) {
                sel_lbl = format!("Selected lines only ({selected_count})");
            }
            ui.add_enabled_ui(can_sort_selected, |ui| {
                ui.radio_value(&mut state.selected_only, true, sel_lbl);
            });
        });
    });

    let ok_lbl = catalog.get("btn-ok").unwrap_or("OK");
    let cancel_lbl = catalog.get("btn-cancel").unwrap_or("Cancel");
    let [ok_c, canc_c] =
        ui_theme::dialog_footer_buttons(ui, [(ok_lbl, true, true), (cancel_lbl, true, false)]);
    if ok_c {
        action = SortDialogAction::Apply {
            key: state.key,
            reverse: state.reverse,
            selected_only: state.selected_only,
        };
    } else if canc_c {
        action = SortDialogAction::Cancel;
    } else {
        let non_text_focused =
            ui.ctx().memory(|m| m.focused().is_some()) && !ui.ctx().egui_wants_keyboard_input();
        if !non_text_focused
            && ui_theme::modal::consume_dialog_key(ui, popup_was_open, egui::Key::Enter)
        {
            action = SortDialogAction::Apply {
                key: state.key,
                reverse: state.reverse,
                selected_only: state.selected_only,
            };
        }
    }

    action
}
