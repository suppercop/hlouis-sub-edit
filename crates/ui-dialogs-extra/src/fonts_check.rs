//! Aegisub 3.5.1 Fonts Collector dialog wired through [`FontAvailability`]
//! (adapted directly to `app_core::media::FontProvider`).

use ass_core::ScriptFile;
use egui::{RichText, ScrollArea, Ui};
use fonts::{FontCheckReport, FontProvider as CoreFontProvider, FontSpec, check_fonts};
use i18n_catalog::Catalog;
use std::collections::BTreeSet;

/// Minimal font lookup trait implemented by `app_core::media::FontProvider` without circular deps.
pub trait FontAvailability {
    /// Returns `true` if `family` is installed on the system.
    fn has_font(&self, family: &str) -> bool;

    /// Returns any characters from `glyphs` not covered by `spec` (default empty for
    /// family-only providers).
    fn missing_glyphs(&self, _spec: &FontSpec, _glyphs: &BTreeSet<char>) -> Vec<char> {
        Vec::new()
    }
}

struct FamilyOnlyAdapter<'a>(&'a dyn FontAvailability);

impl CoreFontProvider for FamilyOnlyAdapter<'_> {
    fn has_font(&self, spec: &FontSpec) -> bool {
        self.0.has_font(&spec.family)
    }

    fn missing_glyphs(&self, spec: &FontSpec, glyphs: &BTreeSet<char>) -> Vec<char> {
        self.0.missing_glyphs(spec, glyphs)
    }
}

/// Collector action mode matching Aegisub 3.5.1's Fonts Collector radio group.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FontsCollectorMode {
    #[default]
    CheckOnly,
    CopyToFolder,
    CopyToScriptFolder,
    CopyToZip,
    AttachToSubtitles,
}

/// One entry in the Fonts Collector log box.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FontsLogLine {
    pub text: String,
    pub is_error: bool,
}

/// Outcome emitted by [`show_fonts_check`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FontsCheckAction {
    None,
    /// User clicked `Start!` to execute the selected collector action.
    Start,
    /// User clicked `Browse...` to pick a destination folder or zip archive.
    BrowseDestination,
    /// User clicked a missing font's first line to jump to it in the grid.
    JumpToLine(usize),
    /// User clicked `Help`.
    Help,
    Close,
}

/// Persistent UI state for the Fonts Collector dialog.
#[derive(Debug, Clone, Default)]
pub struct FontsCheckState {
    pub report: Option<FontCheckReport>,
    pub mode: FontsCollectorMode,
    pub destination: String,
    pub script_folder: Option<String>,
    pub is_untitled: bool,
    pub log_lines: Vec<FontsLogLine>,
}

impl FontsCheckState {
    /// Runs `fonts::check_fonts` against `provider`, caches the report, and updates `log_lines`.
    pub fn run_check(&mut self, script: &ScriptFile, provider: &dyn FontAvailability) {
        let adapter = FamilyOnlyAdapter(provider);
        let report = check_fonts(script, &adapter);
        self.rebuild_log_from_report(&report);
        self.report = Some(report);
    }

    fn rebuild_log_from_report(&mut self, report: &FontCheckReport) {
        self.log_lines.clear();
        let total = report.used_fonts.len();
        let missing = report.missing_fonts.len();
        let glyph_issues = report.missing_glyphs.len();

        if !report.warnings.is_empty() {
            for warn in &report.warnings {
                self.log_lines.push(FontsLogLine {
                    text: format!("Warning: {warn}"),
                    is_error: true,
                });
            }
        }

        if missing == 0 && glyph_issues == 0 && report.is_conclusive() {
            self.log_lines.push(FontsLogLine {
                text: format!(
                    "All required fonts and glyphs are available ({total} font(s) checked)."
                ),
                is_error: false,
            });
            return;
        }

        for usage in &report.missing_fonts {
            let style_flags = match (usage.spec.weight >= 700, usage.spec.italic) {
                (true, true) => "Bold Italic",
                (true, false) => "Bold",
                (false, true) => "Italic",
                (false, false) => "Regular",
            };
            self.log_lines.push(FontsLogLine {
                text: format!(
                    "Missing font: {} ({style_flags}) — used on {} line(s)",
                    usage.spec.family,
                    usage.lines.len()
                ),
                is_error: true,
            });
        }

        for mg in &report.missing_glyphs {
            let chars: String = mg.missing.iter().copied().collect();
            self.log_lines.push(FontsLogLine {
                text: format!(
                    "Missing glyphs in '{}': {} (on {} line(s))",
                    mg.spec.family,
                    chars,
                    mg.lines.len()
                ),
                is_error: true,
            });
        }
    }
}

/// Renders the Aegisub 3.5.1 Fonts Collector dialog into `ui`.
#[allow(clippy::too_many_lines)]
pub fn show_fonts_check(
    ui: &mut Ui,
    state: &mut FontsCheckState,
    script: &ScriptFile,
    provider: Option<&dyn FontAvailability>,
    catalog: &Catalog,
) -> FontsCheckAction {
    let mut action = FontsCheckAction::None;

    if state.is_untitled && state.mode == FontsCollectorMode::CopyToScriptFolder {
        state.mode = FontsCollectorMode::CheckOnly;
    }
    if state.report.is_none()
        && state.mode == FontsCollectorMode::CheckOnly
        && let Some(prov) = provider
    {
        state.run_check(script, prov);
    }

    // 1. Action radio group
    ui.group(|ui| {
        ui.label(RichText::new(catalog.get("dlg-fonts-action-group").unwrap_or("Action")).strong());
        ui.radio_value(
            &mut state.mode,
            FontsCollectorMode::CheckOnly,
            catalog
                .get("dlg-fonts-mode-check")
                .unwrap_or("Check fonts for availability"),
        );
        ui.radio_value(
            &mut state.mode,
            FontsCollectorMode::CopyToFolder,
            catalog
                .get("dlg-fonts-mode-folder")
                .unwrap_or("Copy fonts to folder"),
        );
        ui.add_enabled(
            !state.is_untitled,
            egui::RadioButton::new(
                state.mode == FontsCollectorMode::CopyToScriptFolder,
                catalog
                    .get("dlg-fonts-mode-script-folder")
                    .unwrap_or("Copy fonts to subtitle file's folder"),
            ),
        )
        .clicked()
        .then(|| {
            if !state.is_untitled {
                state.mode = FontsCollectorMode::CopyToScriptFolder;
            }
        });
        ui.radio_value(
            &mut state.mode,
            FontsCollectorMode::CopyToZip,
            catalog
                .get("dlg-fonts-mode-zip")
                .unwrap_or("Copy fonts to zipped archive"),
        );
        ui.radio_value(
            &mut state.mode,
            FontsCollectorMode::AttachToSubtitles,
            catalog
                .get("dlg-fonts-mode-attach")
                .unwrap_or("Attach fonts to current subtitles"),
        );
    });

    // 2. Destination group
    ui.group(|ui| {
        ui.label(
            RichText::new(
                catalog
                    .get("dlg-fonts-destination-group")
                    .unwrap_or("Destination"),
            )
            .strong(),
        );
        let dest_enabled = matches!(
            state.mode,
            FontsCollectorMode::CopyToFolder | FontsCollectorMode::CopyToZip
        );
        let browse_lbl = catalog.get("btn-browse").unwrap_or("Browse...");
        ui.horizontal(|ui| {
            match state.mode {
                FontsCollectorMode::CopyToFolder | FontsCollectorMode::CopyToZip => {
                    ui.add(egui::TextEdit::singleline(&mut state.destination).desired_width(340.0));
                }
                FontsCollectorMode::CheckOnly | FontsCollectorMode::AttachToSubtitles => {
                    let mut na = "N/A".to_owned();
                    ui.add_enabled(
                        false,
                        egui::TextEdit::singleline(&mut na).desired_width(340.0),
                    );
                }
                FontsCollectorMode::CopyToScriptFolder => {
                    let mut script_dir = state
                        .script_folder
                        .as_deref()
                        .unwrap_or("?script")
                        .to_owned();
                    ui.add_enabled(
                        false,
                        egui::TextEdit::singleline(&mut script_dir).desired_width(340.0),
                    );
                }
            }
            if ui
                .add_enabled(dest_enabled, egui::Button::new(browse_lbl))
                .clicked()
            {
                action = FontsCheckAction::BrowseDestination;
            }
        });
    });

    // 3. Log group
    ui.group(|ui| {
        ui.label(RichText::new(catalog.get("dlg-fonts-log-group").unwrap_or("Log")).strong());
        ScrollArea::vertical()
            .id_salt("hlouis_missing_fonts_scroll")
            .max_height(180.0)
            .show(ui, |ui| {
                if state.log_lines.is_empty() {
                    if state.report.is_none() {
                        ui.weak(
                            catalog
                                .get("dlg-fonts-ready")
                                .unwrap_or("Click Start! to check or collect fonts."),
                        );
                    }
                } else {
                    for line in &state.log_lines {
                        if line.is_error {
                            ui.colored_label(ui.visuals().error_fg_color, line.text.as_str());
                        } else {
                            ui.label(line.text.as_str());
                        }
                    }
                }

                if let Some(ref report) = state.report
                    && !report.missing_fonts.is_empty()
                {
                    ui.add_space(4.0);
                    for usage in &report.missing_fonts {
                        if let Some(line_idx) = usage.lines.iter().next().copied()
                            && ui
                                .small_button(format!(
                                    "Go to line {} ({})",
                                    line_idx + 1,
                                    usage.spec.family
                                ))
                                .clicked()
                        {
                            action = FontsCheckAction::JumpToLine(line_idx);
                        }
                    }
                }
            });
    });

    ui.separator();
    ui.horizontal(|ui| {
        let start_lbl = catalog.get("btn-start").unwrap_or("Start!");
        if ui.button(start_lbl).clicked() {
            if let Some(prov) = provider {
                state.run_check(script, prov);
            }
            action = FontsCheckAction::Start;
        }
        if ui
            .button(catalog.get("btn-cancel").unwrap_or("Cancel"))
            .clicked()
        {
            action = FontsCheckAction::Close;
        }
        if ui
            .button(catalog.get("btn-help").unwrap_or("Help"))
            .clicked()
        {
            action = FontsCheckAction::Help;
        }
    });

    if action == FontsCheckAction::None && ui.input(|i| i.key_pressed(egui::Key::Escape)) {
        action = FontsCheckAction::Close;
    }

    action
}
