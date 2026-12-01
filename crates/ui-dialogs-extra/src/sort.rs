//! Aegisub Sort Lines dialog backed by [`edit_ops::SortKey`] and [`edit_ops::stable_sort`].

use edit_ops::SortKey;
use egui::{RichText, Ui};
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
    let mut action = SortDialogAction::None;
    let can_sort_selected = selected_count >= 2;
    if !can_sort_selected {
        state.selected_only = false;
    }

    ui.label(RichText::new("Sort subtitle lines by:").strong());
    ui.columns(2, |cols| {
        cols[0].radio_value(&mut state.key, SortKey::Start, "Start Time");
        cols[0].radio_value(&mut state.key, SortKey::End, "End Time");
        cols[0].radio_value(&mut state.key, SortKey::Style, "Style");
        cols[1].radio_value(&mut state.key, SortKey::Actor, "Actor");
        cols[1].radio_value(&mut state.key, SortKey::Effect, "Effect");
        cols[1].radio_value(&mut state.key, SortKey::Layer, "Layer");
    });

    ui.separator();
    ui.checkbox(&mut state.reverse, "Reverse order (descending)");
    ui.horizontal(|ui| {
        ui.radio_value(&mut state.selected_only, false, "All lines");
        ui.add_enabled_ui(can_sort_selected, |ui| {
            ui.radio_value(
                &mut state.selected_only,
                true,
                format!("Selected lines only ({selected_count})"),
            );
        });
    });

    ui.separator();
    ui.horizontal(|ui| {
        if ui.button(catalog.get("btn-ok").unwrap_or("OK")).clicked() {
            action = SortDialogAction::Apply {
                key: state.key,
                reverse: state.reverse,
                selected_only: state.selected_only,
            };
        }
        if ui
            .button(catalog.get("btn-cancel").unwrap_or("Cancel"))
            .clicked()
        {
            action = SortDialogAction::Cancel;
        }
    });

    action
}
