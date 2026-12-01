//! Missing-fonts-only checker dialog (`docs/PLAN.md`: "Fonts: check for missing fonts only")
//! wired through the [`FontAvailability`] trait (adapted directly to `app_core::media::FontProvider`).

use ass_core::ScriptFile;
use egui::{RichText, ScrollArea, Ui};
use fonts::{FontCheckReport, FontProvider as CoreFontProvider, FontSpec, check_fonts};
use i18n_catalog::Catalog;
use std::collections::BTreeSet;

/// Minimal font lookup trait implemented by `app_core::media::FontProvider` without circular deps.
pub trait FontAvailability {
    /// Returns `true` if `family` is installed on the system.
    fn has_font(&self, family: &str) -> bool;
}

struct FamilyOnlyAdapter<'a>(&'a dyn FontAvailability);

impl CoreFontProvider for FamilyOnlyAdapter<'_> {
    fn has_font(&self, spec: &FontSpec) -> bool {
        self.0.has_font(&spec.family)
    }

    fn missing_glyphs(&self, _spec: &FontSpec, _glyphs: &BTreeSet<char>) -> Vec<char> {
        // Scope: missing fonts only (no glyph/copy/zip collector).
        Vec::new()
    }
}

/// Outcome emitted by [`show_fonts_check`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FontsCheckAction {
    None,
    /// User clicked a missing font's first line to jump to it in the grid.
    JumpToLine(usize),
    Close,
}

/// Persistent UI state for the Missing Fonts Check dialog.
#[derive(Debug, Clone, Default)]
pub struct FontsCheckState {
    pub report: Option<FontCheckReport>,
}

impl FontsCheckState {
    /// Runs `fonts::check_fonts` against `provider` and caches the resulting report.
    pub fn run_check(&mut self, script: &ScriptFile, provider: &dyn FontAvailability) {
        let adapter = FamilyOnlyAdapter(provider);
        self.report = Some(check_fonts(script, &adapter));
    }
}

/// Renders the Missing Fonts Check dialog into `ui`.
pub fn show_fonts_check(
    ui: &mut Ui,
    state: &mut FontsCheckState,
    script: &ScriptFile,
    provider: Option<&dyn FontAvailability>,
    catalog: &Catalog,
) -> FontsCheckAction {
    let mut action = FontsCheckAction::None;

    if state.report.is_none()
        && let Some(prov) = provider
    {
        state.run_check(script, prov);
    }

    ui.horizontal(|ui| {
        ui.label(
            RichText::new(
                catalog
                    .get("dlg-fonts-check-only")
                    .unwrap_or("Check for Missing Fonts"),
            )
            .strong(),
        );
        if let Some(prov) = provider
            && ui.button("Re-check").clicked()
        {
            state.run_check(script, prov);
        }
    });
    ui.separator();

    if let Some(ref report) = state.report {
        let total = report.used_fonts.len();
        let missing = report.missing_fonts.len();
        if missing == 0 {
            ui.colored_label(
                ui.visuals().selection.stroke.color,
                format!(
                    "{} ({total} font(s) checked)",
                    catalog
                        .get("dlg-fonts-all-ok")
                        .unwrap_or("All required fonts are installed.")
                ),
            );
        } else {
            ui.colored_label(
                ui.visuals().error_fg_color,
                format!("Missing {missing} of {total} used font(s):"),
            );
            ScrollArea::vertical()
                .id_salt("hlouis_missing_fonts_scroll")
                .max_height(210.0)
                .show(ui, |ui| {
                    for usage in &report.missing_fonts {
                        let style_flags = match (usage.spec.weight >= 700, usage.spec.italic) {
                            (true, true) => "Bold Italic",
                            (true, false) => "Bold",
                            (false, true) => "Italic",
                            (false, false) => "Regular",
                        };
                        let first_line = usage.lines.iter().next().copied();
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new(format!(
                                    "{} ({style_flags}) - {} line(s)",
                                    usage.spec.family,
                                    usage.lines.len()
                                ))
                                .strong(),
                            );
                            if let Some(line_idx) = first_line
                                && ui
                                    .small_button(format!("Go to line {}", line_idx + 1))
                                    .clicked()
                            {
                                action = FontsCheckAction::JumpToLine(line_idx);
                            }
                        });
                    }
                });
        }
    } else {
        ui.weak("No font provider available.");
    }

    ui.separator();
    if ui
        .button(catalog.get("btn-close").unwrap_or("Close"))
        .clicked()
    {
        action = FontsCheckAction::Close;
    }

    action
}
