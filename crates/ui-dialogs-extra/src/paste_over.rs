//! Aegisub Paste-Over dialog (`src/dialog_paste_over.cpp`) backed by [`edit_ops::PasteOverMask`].

use edit_ops::PasteOverMask;
use egui::{RichText, Ui};
use i18n_catalog::Catalog;

/// Outcome emitted by [`show_paste_over`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PasteOverAction {
    None,
    Apply(PasteOverMask),
    Cancel,
}

/// Persistent UI state for the Paste-Over dialog.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PasteOverState {
    pub mask: PasteOverMask,
}

impl Default for PasteOverState {
    fn default() -> Self {
        Self {
            mask: PasteOverMask::text_only(),
        }
    }
}

/// Renders the Paste-Over dialog into `ui`.
pub fn show_paste_over(
    ui: &mut Ui,
    state: &mut PasteOverState,
    clipboard_line_count: usize,
    selected_line_count: usize,
    catalog: &Catalog,
) -> PasteOverAction {
    let mut action = PasteOverAction::None;

    ui.label(RichText::new("Select fields to overwrite from clipboard:").strong());
    ui.small(format!(
        "Clipboard: {clipboard_line_count} line(s) | Target selection: {selected_line_count} line(s)"
    ));
    ui.separator();

    ui.columns(2, |cols| {
        cols[0].checkbox(&mut state.mask.kind, "Comment / Dialogue");
        cols[0].checkbox(&mut state.mask.layer, "Layer");
        cols[0].checkbox(&mut state.mask.start, "Start Time");
        cols[0].checkbox(&mut state.mask.end, "End Time");
        cols[0].checkbox(&mut state.mask.style, "Style");
        cols[0].checkbox(&mut state.mask.name, "Actor");

        cols[1].checkbox(&mut state.mask.margin_l, "Margin Left");
        cols[1].checkbox(&mut state.mask.margin_r, "Margin Right");
        cols[1].checkbox(&mut state.mask.margin_v, "Margin Vertical");
        cols[1].checkbox(&mut state.mask.effect, "Effect");
        cols[1].checkbox(&mut state.mask.text, "Text");
    });

    ui.separator();
    ui.horizontal(|ui| {
        if ui.button("All").clicked() {
            state.mask = PasteOverMask::all();
        }
        if ui.button("None").clicked() {
            state.mask = PasteOverMask::none();
        }
        if ui.button("Times").clicked() {
            state.mask = PasteOverMask::times_only();
        }
        if ui.button("Text").clicked() {
            state.mask = PasteOverMask::text_only();
        }
    });

    ui.separator();
    let can_apply =
        clipboard_line_count > 0 && selected_line_count > 0 && state.mask != PasteOverMask::none();
    ui.horizontal(|ui| {
        if ui
            .add_enabled(
                can_apply,
                egui::Button::new(catalog.get("btn-ok").unwrap_or("OK")),
            )
            .clicked()
        {
            action = PasteOverAction::Apply(state.mask);
        }
        if ui
            .button(catalog.get("btn-cancel").unwrap_or("Cancel"))
            .clicked()
        {
            action = PasteOverAction::Cancel;
        }
    });

    action
}
