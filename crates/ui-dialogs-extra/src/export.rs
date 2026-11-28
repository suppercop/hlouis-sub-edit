//! Aegisub Export Subtitles dialog with Framerate Transform (CFR->CFR and VFR->CFR via
//! loaded timecodes) and Clean Script Info filters.

use ass_core::{
    AssTime, EventKind, KeyValueEntry, ScriptFile, Section, serialize_ass, srt::write_srt,
};
use egui::{RichText, Ui};
use i18n_catalog::Catalog;
use keyframes::{TimeType, Timecodes};
use std::collections::HashSet;
use std::fs;
use std::path::Path;
use styles_catalog::find_unused_styles;

/// Output subtitle format for Export.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ExportFormat {
    #[default]
    Ass,
    Srt,
}

/// Framerate transform mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FramerateTransformMode {
    /// Constant framerate to constant framerate (`input_fps -> output_fps`).
    #[default]
    CfrToCfr,
    /// Variable framerate (using loaded video timecodes) to constant `output_fps`.
    VfrToCfr,
}

/// Framerate transform filter options (`src/export_framerate.cpp`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FramerateTransformConfig {
    pub enabled: bool,
    pub mode: FramerateTransformMode,
    pub input_fps: f64,
    pub output_fps: f64,
    pub reverse: bool,
}

impl Default for FramerateTransformConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            mode: FramerateTransformMode::CfrToCfr,
            input_fps: 24_000.0 / 1_001.0,
            output_fps: 25.0,
            reverse: false,
        }
    }
}

/// Clean Script Info filter options (`src/export_cleaninfo.cpp`).
///
/// By default matches Aegisub's Clean Script Info filter: removes `[Aegisub Project Garbage]`
/// and non-essential `[Script Info]` keys while keeping unused styles and comment lines unless
/// the user explicitly checks those extra options.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools)]
pub struct CleanScriptInfoConfig {
    pub enabled: bool,
    pub strip_project_garbage: bool,
    pub strip_extra_info_keys: bool,
    pub strip_unused_styles: bool,
    pub strip_comments: bool,
}

impl Default for CleanScriptInfoConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            strip_project_garbage: true,
            strip_extra_info_keys: true,
            strip_unused_styles: false,
            strip_comments: false,
        }
    }
}

/// Combined export options.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ExportOptions {
    pub format: ExportFormat,
    pub framerate: FramerateTransformConfig,
    pub clean_info: CleanScriptInfoConfig,
}

/// Summary statistics for an export preview or completed export.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ExportSummary {
    pub output_events: usize,
    pub output_styles: usize,
    pub removed_comments: usize,
    pub removed_unused_styles: usize,
    pub stripped_garbage: bool,
}

const ESSENTIAL_INFO_KEYS: &[&str] = &[
    "Title",
    "ScriptType",
    "PlayResX",
    "PlayResY",
    "LayoutResX",
    "LayoutResY",
    "WrapStyle",
    "ScaledBorderAndShadow",
    "YCbCr Matrix",
    "Kerning",
];

/// Builds a transformed & cleaned clone of `script` (CFR->CFR only) without mutating the active document.
#[must_use]
pub fn build_exported_script(
    script: &ScriptFile,
    opts: &ExportOptions,
) -> (ScriptFile, ExportSummary) {
    build_exported_script_with_timecodes(script, opts, None)
}

/// Builds a transformed & cleaned clone of `script`, supporting both `CfrToCfr` and `VfrToCfr`
/// when `timecodes` are supplied.
#[must_use]
#[allow(clippy::too_many_lines)]
pub fn build_exported_script_with_timecodes(
    script: &ScriptFile,
    opts: &ExportOptions,
    timecodes: Option<&Timecodes>,
) -> (ScriptFile, ExportSummary) {
    let mut out = script.clone();
    let mut summary = ExportSummary::default();

    // 1. Clean Script Info filter
    if opts.clean_info.enabled {
        if opts.clean_info.strip_project_garbage {
            let before = out.sections.len();
            out.sections
                .retain(|s| !matches!(s, Section::AegisubGarbage(_)));
            summary.stripped_garbage = out.sections.len() < before;
        }
        if opts.clean_info.strip_extra_info_keys
            && let Some(info) = out.script_info_mut()
        {
            info.entries.retain(|entry| match entry {
                KeyValueEntry::KeyValue { key, .. } => ESSENTIAL_INFO_KEYS
                    .iter()
                    .any(|k| k.eq_ignore_ascii_case(key)),
                KeyValueEntry::Blank => true,
                KeyValueEntry::Comment(_) | KeyValueEntry::Raw(_) => false,
            });
        }
        if opts.clean_info.strip_comments
            && let Some(ev_sec) = out.events_section_mut()
        {
            let before = ev_sec.event_count();
            ev_sec.entries.retain(|entry| match entry {
                ass_core::EventEntry::Event(ev) => ev.kind() != EventKind::Comment,
                _ => true,
            });
            summary.removed_comments = before.saturating_sub(ev_sec.event_count());
        }
        if opts.clean_info.strip_unused_styles {
            let unused: HashSet<String> = find_unused_styles(&out).into_iter().collect();
            if !unused.is_empty()
                && let Some(st_sec) = out.styles_section_mut()
            {
                let before = st_sec.style_count();
                st_sec.entries.retain(|entry| match entry {
                    ass_core::StyleEntry::Style(st) => !unused.contains(st.name()),
                    _ => true,
                });
                summary.removed_unused_styles = before.saturating_sub(st_sec.style_count());
            }
        }
    }

    // 2. Framerate Transform filter
    if opts.framerate.enabled && opts.framerate.output_fps > 0.0 {
        match opts.framerate.mode {
            FramerateTransformMode::VfrToCfr => {
                if let (Some(tc), Some(ev_sec)) = (timecodes, out.events_section_mut()) {
                    for entry in &mut ev_sec.entries {
                        if let ass_core::EventEntry::Event(ev) = entry {
                            let start_f = tc.time_cs_to_frame(ev.start().as_cs(), TimeType::Start);
                            let end_f = tc.time_cs_to_frame(ev.end().as_cs(), TimeType::End);
                            #[allow(clippy::cast_sign_loss)]
                            let new_start = ((f64::from(start_f) / opts.framerate.output_fps)
                                * 100.0)
                                .round()
                                .clamp(0.0, f64::from(u32::MAX))
                                as u32;
                            #[allow(clippy::cast_sign_loss)]
                            let new_end = ((f64::from(end_f.saturating_add(1))
                                / opts.framerate.output_fps)
                                * 100.0)
                                .round()
                                .clamp(0.0, f64::from(u32::MAX))
                                as u32;
                            ev.set_start(AssTime::from_cs(new_start));
                            ev.set_end(AssTime::from_cs(new_end.max(new_start)));
                        }
                    }
                }
            }
            FramerateTransformMode::CfrToCfr => {
                if opts.framerate.input_fps > 0.0
                    && let Some(ev_sec) = out.events_section_mut()
                {
                    let ratio = if opts.framerate.reverse {
                        opts.framerate.output_fps / opts.framerate.input_fps
                    } else {
                        opts.framerate.input_fps / opts.framerate.output_fps
                    };
                    for entry in &mut ev_sec.entries {
                        if let ass_core::EventEntry::Event(ev) = entry {
                            #[allow(clippy::cast_sign_loss)]
                            let new_start = (f64::from(ev.start().as_cs()) * ratio)
                                .round()
                                .clamp(0.0, f64::from(u32::MAX))
                                as u32;
                            #[allow(clippy::cast_sign_loss)]
                            let new_end = (f64::from(ev.end().as_cs()) * ratio)
                                .round()
                                .clamp(0.0, f64::from(u32::MAX))
                                as u32;
                            ev.set_start(AssTime::from_cs(new_start));
                            ev.set_end(AssTime::from_cs(new_end.max(new_start)));
                        }
                    }
                }
            }
        }
    }

    summary.output_events = out.events().count();
    summary.output_styles = out.styles().count();
    (out, summary)
}

/// Applies export filters and serializes to `.ass` or `.srt` text.
#[must_use]
pub fn export_script_to_string(
    script: &ScriptFile,
    opts: &ExportOptions,
) -> (String, ExportSummary) {
    export_script_to_string_with_timecodes(script, opts, None)
}

/// Applies export filters (including optional VFR timecodes) and serializes to `.ass` or `.srt`.
#[must_use]
pub fn export_script_to_string_with_timecodes(
    script: &ScriptFile,
    opts: &ExportOptions,
    timecodes: Option<&Timecodes>,
) -> (String, ExportSummary) {
    let (transformed, summary) = build_exported_script_with_timecodes(script, opts, timecodes);
    let text = match opts.format {
        ExportFormat::Ass => serialize_ass(&transformed),
        ExportFormat::Srt => write_srt(&transformed),
    };
    (text, summary)
}

/// Exports `script` to `dest` on disk using `opts`.
///
/// # Errors
/// Returns an error message if writing `dest` fails.
pub fn export_script_to_path(
    script: &ScriptFile,
    opts: &ExportOptions,
    dest: &Path,
) -> Result<ExportSummary, String> {
    export_script_to_path_with_timecodes(script, opts, None, dest)
}

/// Exports `script` to `dest` on disk using `opts` and optional `timecodes`.
///
/// # Errors
/// Returns an error message if writing `dest` fails.
pub fn export_script_to_path_with_timecodes(
    script: &ScriptFile,
    opts: &ExportOptions,
    timecodes: Option<&Timecodes>,
    dest: &Path,
) -> Result<ExportSummary, String> {
    let (text, summary) = export_script_to_string_with_timecodes(script, opts, timecodes);
    fs::write(dest, text.as_bytes())
        .map_err(|e| format!("failed to write {}: {e}", dest.display()))?;
    Ok(summary)
}

/// Outcome emitted by [`show_export_dialog`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExportDialogAction {
    None,
    Exported { path_display: String, lines: usize },
    Close,
}

/// Persistent UI state for the Export Subtitles dialog.
#[derive(Debug, Clone, Default)]
pub struct ExportDialogState {
    pub options: ExportOptions,
    pub status_message: Option<String>,
    /// When `true` (headless/tests), disables spawning native `rfd` save dialogs.
    pub headless_no_rfd: bool,
}

const FPS_PRESETS: &[(&str, f64)] = &[
    ("23.976", 24_000.0 / 1_001.0),
    ("24", 24.0),
    ("25", 25.0),
    ("29.97", 30_000.0 / 1_001.0),
    ("30", 30.0),
    ("59.94", 60_000.0 / 1_001.0),
];

/// Renders the Export Subtitles dialog into `ui`.
#[allow(clippy::too_many_lines)]
pub fn show_export_dialog(
    ui: &mut Ui,
    state: &mut ExportDialogState,
    script: &ScriptFile,
    timecodes: Option<&Timecodes>,
    catalog: &Catalog,
) -> ExportDialogAction {
    let mut action = ExportDialogAction::None;

    ui.horizontal(|ui| {
        ui.label(RichText::new("Format:").strong());
        ui.radio_value(&mut state.options.format, ExportFormat::Ass, "ASS (.ass)");
        ui.radio_value(&mut state.options.format, ExportFormat::Srt, "SRT (.srt)");
    });
    ui.separator();

    // 1. Clean Script Info filter (Aegisub defaults: garbage + extra headers ON; unused styles & comments OFF)
    ui.group(|ui| {
        ui.checkbox(
            &mut state.options.clean_info.enabled,
            RichText::new("Clean Script Info").strong(),
        );
        ui.add_enabled_ui(state.options.clean_info.enabled, |ui| {
            ui.checkbox(
                &mut state.options.clean_info.strip_project_garbage,
                "Remove [Aegisub Project Garbage]",
            );
            ui.checkbox(
                &mut state.options.clean_info.strip_extra_info_keys,
                "Remove non-essential [Script Info] keys",
            );
            ui.separator();
            ui.checkbox(
                &mut state.options.clean_info.strip_unused_styles,
                "Also remove unused styles",
            );
            ui.checkbox(
                &mut state.options.clean_info.strip_comments,
                "Also remove Comment lines",
            );
        });
    });

    // 2. Framerate Transform filter (CFR->CFR, plus VFR->CFR when timecodes are loaded)
    ui.group(|ui| {
        ui.checkbox(
            &mut state.options.framerate.enabled,
            RichText::new("Transform Framerate").strong(),
        );
        ui.add_enabled_ui(state.options.framerate.enabled, |ui| {
            if timecodes.is_some() {
                ui.horizontal(|ui| {
                    ui.radio_value(
                        &mut state.options.framerate.mode,
                        FramerateTransformMode::CfrToCfr,
                        "CFR -> CFR",
                    );
                    ui.radio_value(
                        &mut state.options.framerate.mode,
                        FramerateTransformMode::VfrToCfr,
                        "VFR (loaded timecodes) -> CFR",
                    );
                });
            } else {
                state.options.framerate.mode = FramerateTransformMode::CfrToCfr;
            }

            ui.horizontal(|ui| {
                if state.options.framerate.mode == FramerateTransformMode::CfrToCfr {
                    ui.label("Input FPS:");
                    ui.add(
                        egui::DragValue::new(&mut state.options.framerate.input_fps)
                            .speed(0.01)
                            .range(1.0..=240.0),
                    );
                }
                ui.label("Output FPS:");
                ui.add(
                    egui::DragValue::new(&mut state.options.framerate.output_fps)
                        .speed(0.01)
                        .range(1.0..=240.0),
                );
            });
            ui.horizontal_wrapped(|ui| {
                ui.small("Out presets:");
                for &(label, fps) in FPS_PRESETS {
                    if ui.small_button(label).clicked() {
                        state.options.framerate.output_fps = fps;
                    }
                }
            });
            if state.options.framerate.mode == FramerateTransformMode::CfrToCfr {
                ui.checkbox(&mut state.options.framerate.reverse, "Reverse transform");
            }
        });
    });

    ui.separator();
    ui.horizontal(|ui| {
        if ui.button("Export...").clicked() && !state.headless_no_rfd {
            let (filter_name, ext) = match state.options.format {
                ExportFormat::Ass => ("ASS Subtitles", "ass"),
                ExportFormat::Srt => ("SubRip Subtitles", "srt"),
            };
            if let Some(dest) = rfd::FileDialog::new()
                .set_title("Export Subtitles")
                .add_filter(filter_name, &[ext])
                .save_file()
            {
                match export_script_to_path_with_timecodes(script, &state.options, timecodes, &dest)
                {
                    Ok(summary) => {
                        let disp = dest.display().to_string();
                        state.status_message = Some(format!(
                            "Exported {} line(s) to {disp}",
                            summary.output_events
                        ));
                        action = ExportDialogAction::Exported {
                            path_display: disp,
                            lines: summary.output_events,
                        };
                    }
                    Err(err) => state.status_message = Some(err),
                }
            }
        }
        if ui
            .button(catalog.get("btn-cancel").unwrap_or("Cancel"))
            .clicked()
        {
            action = ExportDialogAction::Close;
        }
    });

    if let Some(ref msg) = state.status_message {
        ui.small(msg);
    }

    action
}
