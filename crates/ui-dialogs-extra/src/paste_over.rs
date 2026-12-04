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

fn show_paste_over_fields(ui: &mut Ui, mask: &mut PasteOverMask, catalog: &Catalog) {
    ui.columns(2, |cols| {
        cols[0].checkbox(
            &mut mask.kind,
            catalog
                .get("dlg-paste-over-kind")
                .unwrap_or("Comment / Dialogue"),
        );
        cols[0].checkbox(
            &mut mask.layer,
            catalog.get("dlg-paste-over-layer").unwrap_or("Layer"),
        );
        cols[0].checkbox(
            &mut mask.start,
            catalog.get("dlg-paste-over-start").unwrap_or("Start Time"),
        );
        cols[0].checkbox(
            &mut mask.end,
            catalog.get("dlg-paste-over-end").unwrap_or("End Time"),
        );
        cols[0].checkbox(
            &mut mask.style,
            catalog.get("dlg-paste-over-style").unwrap_or("Style"),
        );
        cols[0].checkbox(
            &mut mask.name,
            catalog.get("dlg-paste-over-actor").unwrap_or("Actor"),
        );

        cols[1].checkbox(
            &mut mask.margin_l,
            catalog
                .get("dlg-paste-over-margin-l")
                .unwrap_or("Margin Left"),
        );
        cols[1].checkbox(
            &mut mask.margin_r,
            catalog
                .get("dlg-paste-over-margin-r")
                .unwrap_or("Margin Right"),
        );
        cols[1].checkbox(
            &mut mask.margin_v,
            catalog
                .get("dlg-paste-over-margin-v")
                .unwrap_or("Margin Vertical"),
        );
        cols[1].checkbox(
            &mut mask.effect,
            catalog.get("dlg-paste-over-effect").unwrap_or("Effect"),
        );
        cols[1].checkbox(
            &mut mask.text,
            catalog.get("dlg-paste-over-text").unwrap_or("Text"),
        );
    });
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

    ui.label(
        RichText::new(
            catalog
                .get("dlg-paste-over-heading")
                .unwrap_or("Select fields to overwrite from clipboard:"),
        )
        .strong(),
    );
    let clip_str = clipboard_line_count.to_string();
    let sel_str = selected_line_count.to_string();
    let mut summary = String::new();
    if !catalog.format_into(
        "dlg-paste-over-summary",
        &[("clipboard", &clip_str), ("selected", &sel_str)],
        &mut summary,
    ) {
        summary = format!(
            "Clipboard: {clipboard_line_count} line(s) | Target selection: {selected_line_count} line(s)"
        );
    }
    ui.small(summary);
    ui.separator();

    show_paste_over_fields(ui, &mut state.mask, catalog);

    ui.separator();
    ui.horizontal(|ui| {
        if ui
            .button(catalog.get("dlg-paste-over-btn-all").unwrap_or("All"))
            .clicked()
        {
            state.mask = PasteOverMask::all();
        }
        if ui
            .button(catalog.get("dlg-paste-over-btn-none").unwrap_or("None"))
            .clicked()
        {
            state.mask = PasteOverMask::none();
        }
        if ui
            .button(catalog.get("dlg-paste-over-btn-times").unwrap_or("Times"))
            .clicked()
        {
            state.mask = PasteOverMask::times_only();
        }
        if ui
            .button(catalog.get("dlg-paste-over-btn-text").unwrap_or("Text"))
            .clicked()
        {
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
