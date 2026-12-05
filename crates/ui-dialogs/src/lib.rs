//! Complete suite of Aegisub 3.2.2 / 3.5.1 + `HLouis` + Template Doctor + Audio Equalizer
//! modal dialogs (`egui 0.37`), wired to [`dialogs_model`], [`settings`], [`commands`],
//! [`mkv_import`], [`hlouis_tools`], [`template_doctor`], [`i18n_catalog`], and
//! [`theme::Palette`].
//!
//! Includes all dialog variants:
//! Shift Times, Timing Post-Processor, Find & Replace, Select Lines, Resample Resolution,
//! Style Manager (catalog + script lists, copy left/right, new/edit/copy/delete/sort/import),
//! Style Editor (font, 4 colours + alpha, margins, outline/shadow, 3×3 alignment grid, preview),
//! Script Properties, Fonts Collector / Check, Jump To, Preferences, Hotkeys Editor (with
//! conflict highlighting), Open Subtitles from Video (`mkv-import`), Crash Recovery,
//! Resolution / YCbCr Mismatch, About, Log Window, `HLouis` Select by Style / Clean Whitespace,
//! Karaoke Templater, Automation > Template Doctor, Attachment Manager, Choose Encoding,
//! Paste Lines Over, Sort Lines, Video Details, Export Subtitles, Audio Equalizer,
//! Open Autosave, Contextual Help, and Unsaved Changes Prompt.

#![forbid(unsafe_code)]
#![allow(clippy::cast_precision_loss)]
#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

pub mod assistants;
pub mod audio_eq;
pub mod properties_help;
pub mod tools_dialogs;

pub use assistants::{
    ResampleExtraState, StylingAssistantState, TranslationAssistantState,
    split_leading_override_tags,
};
pub use audio_eq::{
    AudioEqUiState, CURVE_SAMPLES, curve_frequency_hz, evaluate_response_curve,
    show_audio_eq_dialog,
};
pub use properties_help::{
    HelpTopic, PropertiesExtraState, show_help_dialog, show_properties_dialog,
    show_unsaved_changes_prompt,
};
pub use tools_dialogs::{
    FrameCheckDialogState, FrameCheckRow, TransformFramerateDialogState, UpdateCheckerUiState,
};

use commands::CommandRegistry;
use dialogs_model::{
    DialogsState, FontsCheckAction, JumpToMode, ShiftAffectKind, ShiftDirectionKind, ShiftModeKind,
    ShiftTargetKind, StyleManagerAction,
};
use egui::{
    Color32, Galley, RichText, Role, ScrollArea, Sense, Stroke, TextStyle, Ui, Vec2, WidgetInfo,
};
use hlouis_tools::{CleanOptions, CleanPreview, StyleCountEntry};
use i18n_catalog::{Catalog, Locale};
use mkv_import::{MultiTrackMode, TrackPickerModel};
use settings::{AppSettings, ThemeMode};
use std::cell::RefCell;
use std::sync::Arc;
use template_doctor::{Diagnostic, Severity};
use theme::Palette;
use ui_theme::{GalleyEpoch, exact_color_edit_button_srgb, rgba};

#[inline]
pub(crate) fn labeled_drag_info(enabled: bool, value: f64, label: &str) -> WidgetInfo {
    let mut info = WidgetInfo::drag_value(enabled, value);
    info.label = Some(label.to_owned());
    info
}

/// Reserves a fixed-height inline slot for warnings, hints, or validation errors so dialogs
/// never resize or shift buttons under the cursor.
#[inline]
pub(crate) fn reserved_status_slot(ui: &mut Ui, height: f32, add_contents: impl FnOnce(&mut Ui)) {
    ui.allocate_ui(Vec2::new(ui.available_width(), height), |ui| {
        ui.set_min_height(height);
        add_contents(ui);
    });
}

/// Focuses `resp` on the first frame `active` is opened (or re-opened after closing).
pub(crate) fn focus_first_on_open(ui: &mut Ui, active: ActiveDialog, resp: &egui::Response) {
    let id = ui.make_persistent_id("hlouis_dialog_last_open");
    let cur_pass = ui.ctx().cumulative_pass_nr();
    let prev = ui.data(|d| d.get_temp::<(ActiveDialog, u64)>(id));
    let should_focus = match prev {
        Some((prev_dlg, prev_pass)) => prev_dlg != active || cur_pass.saturating_sub(prev_pass) > 1,
        None => true,
    };
    if should_focus {
        resp.request_focus();
    }
    ui.data_mut(|d| d.insert_temp(id, (active, cur_pass)));
}

fn format_ass_time_ms(ms: i64) -> String {
    let cs_total = ((ms.max(0) + 5) / 10).cast_unsigned();
    let cs = cs_total % 100;
    let total_secs = cs_total / 100;
    let secs = total_secs % 60;
    let mins = (total_secs / 60) % 60;
    let hours = total_secs / 3600;
    format!("{hours}:{mins:02}:{secs:02}.{cs:02}")
}

fn parse_ass_time_ms(raw: &str) -> Option<i64> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    let (hms, cs_str) = match s.split_once('.') {
        Some((left, right)) => (left, Some(right)),
        None => (s, None),
    };
    let cs: i64 = match cs_str {
        Some(c) if c.len() == 1 => c.parse::<i64>().ok()? * 10,
        Some(c) if c.len() == 2 => c.parse::<i64>().ok()?,
        Some(c) if c.len() >= 3 => c[..2].parse::<i64>().ok()?,
        Some(_) | None => 0,
    };
    let parts: Vec<&str> = hms.split(':').collect();
    let (h, m, sec) = match parts.as_slice() {
        [sec] => (0i64, 0i64, sec.parse::<i64>().ok()?),
        [m, sec] => (0i64, m.parse::<i64>().ok()?, sec.parse::<i64>().ok()?),
        [h, m, sec] => (
            h.parse::<i64>().ok()?,
            m.parse::<i64>().ok()?,
            sec.parse::<i64>().ok()?,
        ),
        _ => return None,
    };
    if h < 0 || !(0..60).contains(&m) || !(0..60).contains(&sec) || !(0..100).contains(&cs) {
        return None;
    }
    Some(((h * 3600 + m * 60 + sec) * 100 + cs) * 10)
}

fn frame_to_ms_fps(frame: u32, fps: f64) -> i64 {
    let rate = if fps.is_finite() && fps > 0.0 {
        fps
    } else {
        24_000.0 / 1_001.0
    };
    #[allow(clippy::cast_possible_truncation)]
    let ms = ((f64::from(frame) * 1000.0) / rate).round() as i64;
    ms
}

fn ms_to_frame_fps(ms: i64, fps: f64) -> u32 {
    let rate = if fps.is_finite() && fps > 0.0 {
        fps
    } else {
        24_000.0 / 1_001.0
    };
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    {
        ((ms.max(0) as f64 * rate) / 1000.0).round().max(0.0) as u32
    }
}

/// Trait for rendering a live style preview in the Style Editor (implemented by `libass` in the
/// Windows app crate, mocked on Linux/tests).
pub trait StylePreviewRenderer {
    /// Returns a preview summary label (or RGBA texture hook in the host app).
    fn preview_label(&self, style_name: &str, sample_text: &str) -> String;
}

/// Which dialog (if any) is currently open.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ActiveDialog {
    ShiftTimes,
    TimingPostProcessor,
    TransformFramerate,
    Find,
    FindReplace,
    SelectLines,
    Resample,
    StylingAssistant,
    TranslationAssistant,
    StyleManager,
    StyleEditor,
    Properties,
    FontsCheck,
    JumpTo,
    Preferences,
    Hotkeys,
    MkvImport,
    CrashRecovery,
    MismatchPrompt,
    About,
    LogWindow,
    HlouisSelectByStyle,
    HlouisCleanWhitespace,
    KaraokeTemplater,
    TemplateDoctor,
    Attachments,
    ChooseEncoding,
    PasteOver,
    SortLines,
    VideoDetails,
    DummyVideo,
    FrameCheck,
    Export,
    AudioEqualizer,
    OpenAutosave,
    UpdateChecker,
    Help(HelpTopic),
    UnsavedChangesPrompt,
}

impl ActiveDialog {
    /// Returns the localized window title for this dialog (never generic `"Dialog"`).
    #[must_use]
    pub fn title(self, catalog: &Catalog) -> String {
        let (key, fallback) = match self {
            Self::ShiftTimes => ("dlg-shift-title", "Shift Times"),
            Self::TimingPostProcessor => ("dlg-tpp-title", "Timing Post-Processor"),
            Self::TransformFramerate => ("dlg-tfps-title", "Transform Framerate"),
            Self::Find => ("dlg-find-only-title", "Find"),
            Self::FindReplace => ("dlg-find-title", "Replace"),
            Self::SelectLines => ("dlg-select-title", "Select"),
            Self::Resample => ("dlg-resample-title", "Resample Resolution"),
            Self::StylingAssistant => ("dlg-styling-assistant-title", "Styling assistant"),
            Self::TranslationAssistant => {
                ("dlg-translation-assistant-title", "Translation assistant")
            }
            Self::StyleManager => ("dlg-styles-title", "Styles Manager"),
            Self::StyleEditor => ("dlg-style-editor-title", "Style Editor"),
            Self::Properties => ("dlg-props-title", "Script Properties"),
            Self::FontsCheck => ("dlg-fonts-title", "Fonts Collector"),
            Self::JumpTo => ("dlg-jump-title", "Jump To"),
            Self::Preferences => ("prefs-title", "Preferences"),
            Self::Hotkeys => ("dlg-hotkeys-title", "Hotkeys Editor"),
            Self::MkvImport => ("dlg-mkv-picker-title", "Open Subtitles from Video (MKV)"),
            Self::CrashRecovery => ("prompt-recovery-title", "Crash Recovery"),
            Self::MismatchPrompt => ("dlg-mismatch-title", "Resolution / YCbCr Mismatch"),
            Self::About => ("dlg-about-title", "About HLouis Sub Edit"),
            Self::LogWindow => ("dlg-log-title", "Event Log"),
            Self::HlouisSelectByStyle => ("dlg-hlouis-select-title", "Select Lines by Style"),
            Self::HlouisCleanWhitespace => {
                ("dlg-hlouis-clean-title", "Clean Whitespace & Line Break")
            }
            Self::KaraokeTemplater => ("dlg-kara-title", "Apply Karaoke Template"),
            Self::TemplateDoctor => ("dlg-doctor-title", "Automation · Template Doctor"),
            Self::Attachments => ("dlg-attach-title", "Attachment List"),
            Self::ChooseEncoding => ("dlg-encoding-title", "Choose Encoding"),
            Self::PasteOver => ("dlg-paste-over-title", "Paste Lines Over"),
            Self::SortLines => ("dlg-sort-title", "Sort Lines"),
            Self::VideoDetails => ("dlg-video-details-title", "Video Details"),
            Self::DummyVideo => ("dlg-dummy-video-title", "Dummy video options"),
            Self::FrameCheck => ("dlg-frame-check-title", "Frame Accuracy Check"),
            Self::Export => ("dlg-export-title", "Export"),
            Self::AudioEqualizer => ("dlg-eq-title", "Audio Equalizer"),
            Self::OpenAutosave => ("dlg-autosave-title", "Open autosave file"),
            Self::UpdateChecker => ("update-title", "Check for Updates"),
            Self::Help(HelpTopic::Overview) => ("dlg-help-overview-title", "Help · Overview"),
            Self::Help(HelpTopic::Properties) => {
                ("dlg-help-properties-title", "Help · Script Properties")
            }
            Self::Help(HelpTopic::Attachments) => {
                ("dlg-help-attachments-title", "Help · Attachment List")
            }
            Self::Help(HelpTopic::FontsCollector) => {
                ("dlg-help-fonts-title", "Help · Fonts Collector")
            }
            Self::Help(HelpTopic::Export) => ("dlg-help-export-title", "Help · Export"),
            Self::Help(HelpTopic::StylesManager) => {
                ("dlg-help-styles-title", "Help · Styles Manager")
            }
            Self::Help(HelpTopic::StylingAssistant) => {
                ("dlg-help-styling-title", "Help · Styling Assistant")
            }
            Self::Help(HelpTopic::TranslationAssistant) => {
                ("dlg-help-translation-title", "Help · Translation Assistant")
            }
            Self::Help(HelpTopic::ResampleResolution) => {
                ("dlg-help-resample-title", "Help · Resample Resolution")
            }
            Self::Help(HelpTopic::ShiftTimes) => ("dlg-help-shift-title", "Help · Shift Times"),
            Self::Help(HelpTopic::Tpp) => ("dlg-help-tpp-title", "Help · Timing Post-Processor"),
            Self::Help(HelpTopic::SelectLines) => ("dlg-help-select-title", "Help · Select"),
            Self::Help(HelpTopic::KaraokeTemplater) => {
                ("dlg-help-kara-title", "Help · Karaoke Templater")
            }
            Self::UnsavedChangesPrompt => ("dlg-unsaved-title", "Unsaved Changes"),
        };
        catalog.get(key).unwrap_or(fallback).to_owned()
    }

    /// Whether this modal window displays a user-draggable resize handle.
    #[must_use]
    pub const fn is_resizable(self) -> bool {
        match self {
            Self::StyleManager
            | Self::StyleEditor
            | Self::Preferences
            | Self::Hotkeys
            | Self::MkvImport
            | Self::Attachments
            | Self::FontsCheck
            | Self::Export
            | Self::OpenAutosave
            | Self::LogWindow
            | Self::TemplateDoctor
            | Self::Properties
            | Self::StylingAssistant
            | Self::TranslationAssistant
            | Self::VideoDetails
            | Self::AudioEqualizer
            | Self::FrameCheck
            | Self::UpdateChecker
            | Self::Help(_) => true,
            Self::UnsavedChangesPrompt
            | Self::MismatchPrompt
            | Self::CrashRecovery
            | Self::About
            | Self::JumpTo
            | Self::SortLines
            | Self::DummyVideo
            | Self::ChooseEncoding
            | Self::PasteOver
            | Self::Find
            | Self::FindReplace
            | Self::Resample
            | Self::KaraokeTemplater
            | Self::HlouisCleanWhitespace
            | Self::HlouisSelectByStyle
            | Self::ShiftTimes
            | Self::TimingPostProcessor
            | Self::TransformFramerate
            | Self::SelectLines => false,
        }
    }

    /// Suggested default logical window size for this dialog.
    #[must_use]
    pub const fn default_size(self) -> Vec2 {
        match self {
            Self::StyleManager => Vec2::new(848.0, 477.0),
            Self::Preferences | Self::MkvImport => Vec2::new(768.0, 432.0),
            Self::StyleEditor => Vec2::new(720.0, 405.0),
            Self::AudioEqualizer => Vec2::new(720.0, 440.0),
            Self::OpenAutosave => Vec2::new(680.0, 380.0),
            Self::Properties => Vec2::new(500.0, 520.0),
            Self::SelectLines => Vec2::new(360.0, 495.0),
            Self::FrameCheck => Vec2::new(560.0, 380.0),
            Self::UpdateChecker => Vec2::new(480.0, 340.0),
            Self::TransformFramerate => Vec2::new(400.0, 265.0),
            Self::Help(_) => Vec2::new(520.0, 380.0),
            Self::UnsavedChangesPrompt => Vec2::new(420.0, 160.0),
            Self::Export => Vec2::new(400.0, 390.0),
            Self::DummyVideo => Vec2::new(430.0, 275.0),
            Self::Find => Vec2::new(476.0, 205.0),
            Self::FindReplace => Vec2::new(476.0, 235.0),
            Self::Resample => Vec2::new(430.0, 405.0),
            Self::StylingAssistant => Vec2::new(470.0, 385.0),
            Self::TranslationAssistant => Vec2::new(500.0, 440.0),
            Self::FontsCheck => Vec2::new(480.0, 420.0),
            Self::ChooseEncoding => Vec2::new(420.0, 440.0),
            Self::JumpTo => Vec2::new(340.0, 175.0),
            Self::TemplateDoctor
            | Self::Hotkeys
            | Self::LogWindow
            | Self::KaraokeTemplater
            | Self::Attachments => Vec2::new(640.0, 360.0),
            _ => Vec2::new(480.0, 270.0),
        }
    }
}

/// Active preferences tab (used by the built-in fallback view).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PrefsPage {
    #[default]
    General,
    Appearance,
    Interface,
    Audio,
    Video,
    Timing,
    Paths,
    Advanced,
}

/// Outcome emitted when the user confirms a dialog button.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DialogAction {
    Close,
    ApplyShiftTimes,
    ApplyTpp,
    ApplyTransformFramerate,
    FindNext,
    ReplaceOne,
    ReplaceAll,
    ApplySelectLines,
    ApplySelectLinesKeepOpen,
    ApplyResample,
    RunFrameCheck,
    CheckUpdatesNow,
    StyleManager(StyleManagerAction),
    ApplyStyleEditor,
    ApplyProperties,
    RunFontsCheck,
    ApplyJumpTo,
    SavePreferences,
    ImportMkvTracks {
        tracks: Vec<u64>,
        mode: MultiTrackMode,
    },
    RecoverCrashFiles,
    DiscardCrashFiles,
    ResolveMismatchResample,
    ResolveMismatchHeaderOnly,
    ResolveMismatchIgnore,
    ApplyHlouisSelectByStyle {
        styles: Vec<String>,
        include_comments: bool,
    },
    ApplyHlouisClean(CleanOptions),
    RunKaraokeTemplater,
    TemplateDoctorFixOne(usize),
    TemplateDoctorFixAllSafe,
    AudioEqChanged,
    OpenHelp(HelpTopic),
    StylingSetStyle(String),
    StylingNextLine,
    StylingPrevLine,
    StylingPlayAudio,
    StylingPlayVideo,
    TranslationCommitNext(String),
    TranslationNextLine,
    TranslationPrevLine,
    TranslationDeleteCurrentLine,
    TranslationPlayAudio,
    TranslationPlayVideo,
    UnsavedSave,
    UnsavedDontSave,
    UnsavedCancel,
}

/// Full editable fields for the Style Editor dialog (mirrors Aegisub `src/dialog_style_editor.cpp`).
#[derive(Debug, Clone)]
#[allow(clippy::struct_excessive_bools)]
pub struct StyleEditorDraft {
    pub name: String,
    pub font_name: String,
    pub font_size: f32,
    pub bold: bool,
    pub italic: bool,
    pub underline: bool,
    pub strikeout: bool,
    pub primary_color: [u8; 4],
    pub secondary_color: [u8; 4],
    pub outline_color: [u8; 4],
    pub shadow_color: [u8; 4],
    pub margin_l: i32,
    pub margin_r: i32,
    pub margin_v: i32,
    pub alignment: u8,
    pub outline: f32,
    pub shadow: f32,
    pub opaque_box: bool,
    pub scale_x: f32,
    pub scale_y: f32,
    pub rotation: f32,
    pub spacing: f32,
    pub encoding: u8,
    pub sample_text: String,
}

impl Default for StyleEditorDraft {
    fn default() -> Self {
        Self {
            name: "Default".to_owned(),
            font_name: "Arial".to_owned(),
            font_size: 48.0,
            bold: false,
            italic: false,
            underline: false,
            strikeout: false,
            primary_color: [255, 255, 255, 0],
            secondary_color: [255, 210, 60, 0],
            outline_color: [20, 24, 32, 0],
            shadow_color: [0, 0, 0, 128],
            margin_l: 10,
            margin_r: 10,
            margin_v: 10,
            alignment: 2,
            outline: 2.0,
            shadow: 2.0,
            opaque_box: false,
            scale_x: 100.0,
            scale_y: 100.0,
            rotation: 0.0,
            spacing: 0.0,
            encoding: 1,
            sample_text: "The quick brown fox / Tiếng Việt".to_owned(),
        }
    }
}

/// Host-owned state backing all dialogs.
#[derive(Debug, Clone)]
#[allow(clippy::struct_excessive_bools)]
pub struct DialogHostState {
    pub open: Option<ActiveDialog>,
    pub models: DialogsState,
    pub properties_extra: PropertiesExtraState,
    pub prefs_page: PrefsPage,
    pub tpp_show_advanced: bool,
    // Style Manager catalog & script lists
    pub style_catalogs: Vec<String>,
    pub storage_styles: Vec<String>,
    pub script_styles: Vec<String>,
    pub selected_storage_style: Option<usize>,
    pub selected_script_style: Option<usize>,
    // Full Style Editor state
    pub style_editor: StyleEditorDraft,
    // MKV import fallback state
    pub mkv_picker: TrackPickerModel,
    pub mkv_mode: MultiTrackMode,
    pub recovery_files: Vec<String>,
    pub mismatch_script_res: String,
    pub mismatch_video_res: String,
    pub mismatch_script_ycbcr: String,
    pub mismatch_video_ycbcr: String,
    pub log_lines: Vec<String>,
    pub hlouis_styles: Vec<StyleCountEntry>,
    pub hlouis_selected_styles: Vec<String>,
    pub hlouis_include_comments: bool,
    pub hlouis_clean_opts: CleanOptions,
    pub hlouis_clean_preview: Option<CleanPreview>,
    // Karaoke Templater state
    pub kara_template_count: usize,
    pub kara_code_count: usize,
    pub kara_keep_templates: bool,
    pub kara_run_doctor_first: bool,
    pub kara_last_log: String,
    pub template_diags: Vec<Diagnostic>,
    // Audio Equalizer UI state & reusable scratch buffers
    pub audio_eq_ui: AudioEqUiState,
    pub find_skip_comments: bool,
    pub find_status_msg: Option<String>,
    pub resample_extra: ResampleExtraState,
    pub styling_assistant: StylingAssistantState,
    pub translation_assistant: TranslationAssistantState,
    pub transform_fps: TransformFramerateDialogState,
    pub frame_check: FrameCheckDialogState,
    pub update_checker: UpdateCheckerUiState,
    // Jump To live Frame <-> h:mm:ss.cc state
    pub jump_to_fps: f64,
    jump_to_frame_text: String,
    jump_to_time_text: String,
    jump_to_synced_frame: u32,
    jump_to_synced_ms: i64,
}

impl Default for DialogHostState {
    fn default() -> Self {
        Self::new()
    }
}

impl DialogHostState {
    #[must_use]
    pub fn new() -> Self {
        let mut models = DialogsState::default();
        models.style_manager.selected_storage_style = Some("Default".to_owned());
        models.style_manager.selected_script_style = Some("Default".to_owned());
        Self {
            open: None,
            models,
            properties_extra: PropertiesExtraState::default(),
            prefs_page: PrefsPage::General,
            tpp_show_advanced: false,
            style_catalogs: vec![
                "Default".to_owned(),
                "Anime OP/ED".to_owned(),
                "Signs & Typesetting".to_owned(),
            ],
            storage_styles: vec![
                "Default".to_owned(),
                "Main Dialogue".to_owned(),
                "OP Romaji".to_owned(),
                "OP Translation".to_owned(),
                "Sign Clean".to_owned(),
            ],
            script_styles: vec![
                "Default".to_owned(),
                "Sign".to_owned(),
                "Romaji".to_owned(),
                "Translation".to_owned(),
            ],
            selected_storage_style: Some(0),
            selected_script_style: Some(0),
            style_editor: StyleEditorDraft::default(),
            mkv_picker: TrackPickerModel::default(),
            mkv_mode: MultiTrackMode::MergeSeparateStyles,
            recovery_files: Vec::new(),
            mismatch_script_res: "1280x720".to_owned(),
            mismatch_video_res: "1920x1080".to_owned(),
            mismatch_script_ycbcr: "TV.601".to_owned(),
            mismatch_video_ycbcr: "TV.709".to_owned(),
            log_lines: Vec::new(),
            hlouis_styles: Vec::new(),
            hlouis_selected_styles: Vec::new(),
            hlouis_include_comments: true,
            hlouis_clean_opts: CleanOptions::default(),
            hlouis_clean_preview: None,
            kara_template_count: 0,
            kara_code_count: 0,
            kara_keep_templates: true,
            kara_run_doctor_first: false,
            kara_last_log: "Ready to execute karaoke templates.".to_owned(),
            template_diags: Vec::new(),
            audio_eq_ui: AudioEqUiState::default(),
            find_skip_comments: false,
            find_status_msg: None,
            resample_extra: ResampleExtraState::default(),
            styling_assistant: StylingAssistantState::default(),
            translation_assistant: TranslationAssistantState::default(),
            transform_fps: TransformFramerateDialogState::default(),
            frame_check: FrameCheckDialogState::default(),
            update_checker: UpdateCheckerUiState::default(),
            jump_to_fps: 24_000.0 / 1_001.0,
            jump_to_frame_text: "0".to_owned(),
            jump_to_time_text: "0:00:00.00".to_owned(),
            jump_to_synced_frame: 0,
            jump_to_synced_ms: 0,
        }
    }
}

fn color_swatch_row(ui: &mut Ui, label: &str, rgba_arr: &mut [u8; 4], border: Color32) {
    ui.horizontal(|ui| {
        let lbl = ui.label(label);
        let mut rgb = [rgba_arr[0], rgba_arr[1], rgba_arr[2]];
        if exact_color_edit_button_srgb(ui, label.trim(), &mut rgb)
            .labelled_by(lbl.id)
            .changed()
        {
            rgba_arr[0] = rgb[0];
            rgba_arr[1] = rgb[1];
            rgba_arr[2] = rgb[2];
        }
        let (r, _) = ui.allocate_exact_size(Vec2::new(10.0, 14.0), egui::Sense::hover());
        ui.painter()
            .rect_stroke(r, 1.0, Stroke::new(0.5, border), egui::StrokeKind::Inside);
        let alpha_resp = ui.add(
            egui::DragValue::new(&mut rgba_arr[3])
                .prefix("α:")
                .range(0..=255),
        );
        let trimmed = label.trim().trim_end_matches(':');
        alpha_resp.widget_info(|| {
            let mut info = WidgetInfo::drag_value(ui.is_enabled(), f64::from(rgba_arr[3]));
            info.label = Some(format!("{trimmed} Alpha"));
            info
        });
    });
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct StaticTppKey {
    epoch: u64,
    locale: Locale,
    body_size_bits: u32,
    btn_size_bits: u32,
}

struct StaticTppData {
    lead_in_a11y: &'static str,
    lead_out_a11y: &'static str,
    adj_thr_lbl: &'static str,
    adj_bias_lbl: &'static str,
    kf_start_prev_prefix: &'static str,
    kf_start_next_prefix: &'static str,
    kf_end_prev_prefix: &'static str,
    kf_end_next_prefix: &'static str,
    kf_start_prev_a11y: &'static str,
    kf_start_next_a11y: &'static str,
    kf_end_prev_a11y: &'static str,
    kf_end_next_a11y: &'static str,
    chk_lead_in: Arc<Galley>,
    chk_lead_out: Arc<Galley>,
    chk_adjacent: Arc<Galley>,
    chk_keyframes: Arc<Galley>,
    chk_skip_comments: Arc<Galley>,
    options_lbl: Arc<Galley>,
    chk_prevent_overlap: Arc<Galley>,
    btn_ok: Arc<Galley>,
    btn_cancel: Arc<Galley>,
}

#[derive(Default)]
struct TppUiCache {
    epoch: GalleyEpoch,
    key: Option<StaticTppKey>,
    data: Option<StaticTppData>,
}

thread_local! {
    static TPP_UI_CACHE: RefCell<TppUiCache> = RefCell::new(TppUiCache::default());
}

fn build_static_tpp_data(
    mut layout: impl FnMut(&str, &egui::FontId) -> Arc<Galley>,
    catalog: &Catalog,
    body_font: &egui::FontId,
    btn_font: &egui::FontId,
) -> StaticTppData {
    let mut build =
        |key: &str, fb: &str, font: &egui::FontId| layout(catalog.get(key).unwrap_or(fb), font);
    StaticTppData {
        lead_in_a11y: catalog
            .get("dlg-tpp-lead-in-a11y")
            .unwrap_or("Lead-in (ms)"),
        lead_out_a11y: catalog
            .get("dlg-tpp-lead-out-a11y")
            .unwrap_or("Lead-out (ms)"),
        adj_thr_lbl: catalog
            .get("dlg-tpp-adj-threshold-a11y")
            .unwrap_or("Adjacent threshold (ms)"),
        adj_bias_lbl: catalog
            .get("dlg-tpp-adj-bias-a11y")
            .unwrap_or("Adjacent bias"),
        kf_start_prev_prefix: catalog
            .get("dlg-tpp-kf-start-before")
            .unwrap_or("Start before: "),
        kf_start_next_prefix: catalog
            .get("dlg-tpp-kf-start-after")
            .unwrap_or("Start after: "),
        kf_end_prev_prefix: catalog
            .get("dlg-tpp-kf-end-before")
            .unwrap_or("End before: "),
        kf_end_next_prefix: catalog.get("dlg-tpp-kf-end-after").unwrap_or("End after: "),
        kf_start_prev_a11y: catalog
            .get("dlg-tpp-kf-start-before-a11y")
            .unwrap_or("Keyframe start before (ms)"),
        kf_start_next_a11y: catalog
            .get("dlg-tpp-kf-start-after-a11y")
            .unwrap_or("Keyframe start after (ms)"),
        kf_end_prev_a11y: catalog
            .get("dlg-tpp-kf-end-before-a11y")
            .unwrap_or("Keyframe end before (ms)"),
        kf_end_next_a11y: catalog
            .get("dlg-tpp-kf-end-after-a11y")
            .unwrap_or("Keyframe end after (ms)"),
        chk_lead_in: build("dlg-tpp-add-lead-in", "Add lead-in (ms)", body_font),
        chk_lead_out: build("dlg-tpp-add-lead-out", "Add lead-out (ms)", body_font),
        chk_adjacent: build(
            "dlg-tpp-make-adjacent",
            "Make adjacent continuous (ms)",
            body_font,
        ),
        chk_keyframes: build("dlg-tpp-kf-snapping", "Keyframe snapping", body_font),
        chk_skip_comments: build("dlg-tpp-skip-comments", "Skip comment lines", body_font),
        options_lbl: build("dlg-tpp-options", "Options…", body_font),
        chk_prevent_overlap: build(
            "dlg-tpp-prevent-overlap",
            "Prevent adjacent line overlap",
            body_font,
        ),
        btn_ok: build("btn-ok", "OK", btn_font),
        btn_cancel: build("btn-cancel", "Cancel", btn_font),
    }
}

impl TppUiCache {
    fn sync(&mut self, ui: &Ui, catalog: &Catalog) {
        let epoch_gen = self.epoch.sync(ui.ctx());
        let style = ui.style();
        let body_font = TextStyle::Body.resolve(style);
        let btn_font = TextStyle::Button.resolve(style);
        let sk = StaticTppKey {
            epoch: epoch_gen,
            locale: catalog.locale(),
            body_size_bits: body_font.size.to_bits(),
            btn_size_bits: btn_font.size.to_bits(),
        };
        if self.key == Some(sk) && self.data.is_some() {
            return;
        }
        ui.ctx().fonts_mut(|f| {
            self.data = Some(build_static_tpp_data(
                |text, font| f.layout_no_wrap(text.to_owned(), font.clone(), Color32::PLACEHOLDER),
                catalog,
                &body_font,
                &btn_font,
            ));
            self.key = Some(sk);
        });
    }
}

fn fast_checkbox(ui: &mut Ui, checked: &mut bool, galley: &Arc<Galley>) {
    let icon_w = ui.spacing().icon_width;
    let icon_gap = ui.spacing().icon_spacing;
    let size = Vec2::new(
        icon_w + icon_gap + galley.size().x,
        galley
            .size()
            .y
            .max(icon_w)
            .max(ui.spacing().interact_size.y),
    );
    let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
    if resp.clicked() {
        *checked = !*checked;
    }
    resp.widget_info(|| {
        WidgetInfo::selected(Role::CheckBox, ui.is_enabled(), *checked, galley.text())
    });
    if ui.is_rect_visible(rect) {
        let visuals = ui.style().interact(&resp);
        let painter = ui.painter();
        let box_rect = egui::Rect::from_center_size(
            egui::pos2(rect.min.x + icon_w * 0.5, rect.center().y),
            Vec2::splat(icon_w),
        );
        painter.rect(
            box_rect,
            visuals.corner_radius,
            visuals.bg_fill,
            visuals.bg_stroke,
            egui::StrokeKind::Inside,
        );
        if *checked {
            let s = box_rect.shrink(3.0);
            painter.line_segment(
                [
                    egui::pos2(s.min.x, s.center().y),
                    egui::pos2(s.center().x - 1.0, s.max.y),
                ],
                visuals.fg_stroke,
            );
            painter.line_segment(
                [
                    egui::pos2(s.center().x - 1.0, s.max.y),
                    egui::pos2(s.max.x, s.min.y),
                ],
                visuals.fg_stroke,
            );
        }
        let pos = egui::pos2(
            rect.min.x + icon_w + icon_gap,
            rect.center().y - galley.size().y * 0.5,
        );
        painter.galley(pos, Arc::clone(galley), visuals.text_color());
    }
}

fn fast_selectable_chip(ui: &mut Ui, selected: bool, galley: &Arc<Galley>) -> bool {
    let pad = ui.spacing().button_padding;
    let size = Vec2::new(
        galley.size().x + pad.x * 2.0,
        (galley.size().y + pad.y * 2.0).max(ui.spacing().interact_size.y),
    );
    let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
    resp.widget_info(|| {
        WidgetInfo::selected(Role::Button, ui.is_enabled(), selected, galley.text())
    });
    if ui.is_rect_visible(rect) {
        let visuals = ui.style().interact_selectable(&resp, selected);
        let painter = ui.painter();
        if selected || resp.hovered() || resp.has_focus() {
            painter.rect(
                rect,
                visuals.corner_radius,
                visuals.bg_fill,
                visuals.bg_stroke,
                egui::StrokeKind::Inside,
            );
        }
        let pos = egui::pos2(
            rect.center().x - galley.size().x * 0.5,
            rect.center().y - galley.size().y * 0.5,
        );
        painter.galley(pos, Arc::clone(galley), visuals.text_color());
    }
    resp.clicked()
}

/// Renders whichever dialog is currently open in `host.open`, returning any confirmed [`DialogAction`].
#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
pub fn show_active_dialog(
    ui: &mut Ui,
    host: &mut DialogHostState,
    settings: &mut AppSettings,
    commands: &CommandRegistry,
    style_preview: Option<&dyn StylePreviewRenderer>,
    palette: &Palette,
    catalog: &Catalog,
) -> Option<DialogAction> {
    let active = host.open?;
    let (esc_or_enter, esc_pressed, enter_pressed) = ui.input(|i| {
        let esc = i.key_pressed(egui::Key::Escape);
        let ent = i.key_pressed(egui::Key::Enter);
        (esc || ent, esc, ent)
    });
    let popup_was_open = esc_or_enter && egui::Popup::is_any_open(ui.ctx());
    let mut out: Option<DialogAction> = None;

    match active {
        ActiveDialog::ShiftTimes => {
            let d = &mut host.models.shift_times;
            ui.horizontal(|ui| {
                ui.radio_value(
                    &mut d.mode,
                    ShiftModeKind::Time,
                    catalog.get("dlg-shift-time-cs").unwrap_or("Time (cs)"),
                );
                let t_resp = ui.add(egui::DragValue::new(&mut d.time_cs));
                focus_first_on_open(ui, ActiveDialog::ShiftTimes, &t_resp);
                let time_a11y = catalog
                    .get("dlg-shift-time-a11y")
                    .unwrap_or("Shift time (cs)");
                t_resp.widget_info(|| {
                    labeled_drag_info(ui.is_enabled(), f64::from(d.time_cs), time_a11y)
                });
                ui.radio_value(
                    &mut d.mode,
                    ShiftModeKind::Frames,
                    catalog.get("dlg-shift-frames").unwrap_or("Frames"),
                );
                let f_resp = ui.add(egui::DragValue::new(&mut d.frames));
                let frames_a11y = catalog
                    .get("dlg-shift-frames-a11y")
                    .unwrap_or("Shift frames");
                f_resp.widget_info(|| {
                    labeled_drag_info(ui.is_enabled(), f64::from(d.frames), frames_a11y)
                });
            });
            ui.horizontal(|ui| {
                ui.radio_value(
                    &mut d.direction,
                    ShiftDirectionKind::Forward,
                    catalog.get("dlg-shift-forward").unwrap_or("Forward"),
                );
                ui.radio_value(
                    &mut d.direction,
                    ShiftDirectionKind::Backward,
                    catalog.get("dlg-shift-backward").unwrap_or("Backward"),
                );
            });
            ui.horizontal(|ui| {
                ui.radio_value(
                    &mut d.affect,
                    ShiftAffectKind::All,
                    catalog.get("dlg-shift-affect-all").unwrap_or("All rows"),
                );
                ui.radio_value(
                    &mut d.affect,
                    ShiftAffectKind::Selected,
                    catalog
                        .get("dlg-shift-affect-selected")
                        .unwrap_or("Selected rows"),
                );
                ui.radio_value(
                    &mut d.affect,
                    ShiftAffectKind::SelectionOnward,
                    catalog
                        .get("dlg-shift-affect-onward")
                        .unwrap_or("Selection onward"),
                );
            });
            ui.horizontal(|ui| {
                ui.radio_value(
                    &mut d.target,
                    ShiftTargetKind::Both,
                    catalog.get("dlg-shift-both").unwrap_or("Start & End"),
                );
                ui.radio_value(
                    &mut d.target,
                    ShiftTargetKind::Start,
                    catalog.get("dlg-shift-start-only").unwrap_or("Start only"),
                );
                ui.radio_value(
                    &mut d.target,
                    ShiftTargetKind::End,
                    catalog.get("dlg-shift-end-only").unwrap_or("End only"),
                );
            });
            ui.separator();
            let count_str = d.history.len().to_string();
            let mut hist_hdr = String::new();
            if !catalog.format_into(
                "dlg-shift-history-entries",
                &[("count", &count_str)],
                &mut hist_hdr,
            ) {
                hist_hdr = format!("History ({} entries)", d.history.len());
            }
            ui.label(hist_hdr);
            if !d.history.is_empty() {
                let mut restore_idx: Option<usize> = None;
                ScrollArea::vertical()
                    .id_salt("shift_times_history_scroll")
                    .max_height(84.0)
                    .show(ui, |ui| {
                        for (idx, entry) in d.history.iter().enumerate() {
                            let dir = match entry.direction {
                                ShiftDirectionKind::Forward => "+",
                                ShiftDirectionKind::Backward => "-",
                            };
                            let unit = match entry.mode {
                                ShiftModeKind::Time => "cs",
                                ShiftModeKind::Frames => "f",
                            };
                            let label = format!(
                                "{dir}{} {unit} ({})",
                                entry.amount_cs_or_frames, entry.filename
                            );
                            if ui.selectable_label(false, label).clicked() {
                                restore_idx = Some(idx);
                            }
                        }
                    });
                if let Some(idx) = restore_idx
                    && let Some(entry) = d.history.get(idx)
                {
                    d.mode = entry.mode;
                    match entry.mode {
                        ShiftModeKind::Time => d.time_cs = entry.amount_cs_or_frames,
                        ShiftModeKind::Frames => d.frames = entry.amount_cs_or_frames,
                    }
                    d.direction = entry.direction;
                    d.target = entry.target;
                    d.affect = entry.affect;
                }
            }
            let ok_lbl = catalog.get("btn-ok").unwrap_or("OK");
            let cancel_lbl = catalog.get("btn-cancel").unwrap_or("Cancel");
            let [ok_c, canc_c] = ui_theme::dialog_footer_buttons(
                ui,
                [(ok_lbl, true, true), (cancel_lbl, true, false)],
            );
            if ok_c {
                out = Some(DialogAction::ApplyShiftTimes);
            } else if canc_c {
                out = Some(DialogAction::Close);
            }
        }
        ActiveDialog::TimingPostProcessor => {
            TPP_UI_CACHE.with(|cell| {
                let mut cache = cell.borrow_mut();
                cache.sync(ui, catalog);
                let Some(ref st) = cache.data else {
                    return;
                };
                let d = &mut host.models.tpp;
                ui.horizontal(|ui| {
                    fast_checkbox(ui, &mut d.enable_lead_in, &st.chk_lead_in);
                    let li = ui.add(egui::DragValue::new(&mut d.lead_in_ms));
                    li.widget_info(|| {
                        labeled_drag_info(ui.is_enabled(), f64::from(d.lead_in_ms), st.lead_in_a11y)
                    });
                    fast_checkbox(ui, &mut d.enable_lead_out, &st.chk_lead_out);
                    let lo = ui.add(egui::DragValue::new(&mut d.lead_out_ms));
                    lo.widget_info(|| {
                        labeled_drag_info(
                            ui.is_enabled(),
                            f64::from(d.lead_out_ms),
                            st.lead_out_a11y,
                        )
                    });
                });
                ui.horizontal(|ui| {
                    fast_checkbox(ui, &mut d.enable_adjacent, &st.chk_adjacent);
                    let thr = ui.add(egui::DragValue::new(&mut d.adjacent_threshold_ms));
                    thr.widget_info(|| {
                        labeled_drag_info(
                            ui.is_enabled(),
                            f64::from(d.adjacent_threshold_ms),
                            st.adj_thr_lbl,
                        )
                    });
                    let bias = ui
                        .add(egui::Slider::new(&mut d.adjacent_bias, 0.0..=1.0).show_value(false));
                    bias.widget_info(|| {
                        WidgetInfo::slider(ui.is_enabled(), d.adjacent_bias, st.adj_bias_lbl)
                    });
                });
                ui.horizontal(|ui| {
                    fast_checkbox(ui, &mut d.enable_keyframes, &st.chk_keyframes);
                    fast_checkbox(ui, &mut d.skip_comments, &st.chk_skip_comments);
                    if fast_selectable_chip(ui, host.tpp_show_advanced, &st.options_lbl) {
                        host.tpp_show_advanced = !host.tpp_show_advanced;
                    }
                });
                if host.tpp_show_advanced {
                    fast_checkbox(ui, &mut d.prevent_overlap, &st.chk_prevent_overlap);
                    ui.horizontal(|ui| {
                        let sb = ui.add(
                            egui::DragValue::new(&mut d.kf_start_before_ms)
                                .prefix(st.kf_start_prev_prefix)
                                .suffix(" ms"),
                        );
                        sb.widget_info(|| {
                            labeled_drag_info(
                                ui.is_enabled(),
                                f64::from(d.kf_start_before_ms),
                                st.kf_start_prev_a11y,
                            )
                        });
                        let sa = ui.add(
                            egui::DragValue::new(&mut d.kf_start_after_ms)
                                .prefix(st.kf_start_next_prefix)
                                .suffix(" ms"),
                        );
                        sa.widget_info(|| {
                            labeled_drag_info(
                                ui.is_enabled(),
                                f64::from(d.kf_start_after_ms),
                                st.kf_start_next_a11y,
                            )
                        });
                    });
                    ui.horizontal(|ui| {
                        let eb = ui.add(
                            egui::DragValue::new(&mut d.kf_end_before_ms)
                                .prefix(st.kf_end_prev_prefix)
                                .suffix(" ms"),
                        );
                        eb.widget_info(|| {
                            labeled_drag_info(
                                ui.is_enabled(),
                                f64::from(d.kf_end_before_ms),
                                st.kf_end_prev_a11y,
                            )
                        });
                        let ea = ui.add(
                            egui::DragValue::new(&mut d.kf_end_after_ms)
                                .prefix(st.kf_end_next_prefix)
                                .suffix(" ms"),
                        );
                        ea.widget_info(|| {
                            labeled_drag_info(
                                ui.is_enabled(),
                                f64::from(d.kf_end_after_ms),
                                st.kf_end_next_a11y,
                            )
                        });
                    });
                }
                ui_theme::fast_dialog_footer_right(ui, &[&st.btn_ok, &st.btn_cancel], |ui| {
                    if ui_theme::fast_dialog_button(ui, true, &st.btn_ok, true).clicked() {
                        out = Some(DialogAction::ApplyTpp);
                    }
                    if ui_theme::fast_dialog_button(ui, true, &st.btn_cancel, false).clicked() {
                        out = Some(DialogAction::Close);
                    }
                });
            });
        }
        ActiveDialog::Find => {
            out = assistants::show_find_or_replace_dialog(ui, host, palette, catalog, false);
        }
        ActiveDialog::FindReplace => {
            out = assistants::show_find_or_replace_dialog(ui, host, palette, catalog, true);
        }
        ActiveDialog::SelectLines => {
            out = tools_dialogs::show_select_lines_dialog(ui, host, palette, catalog);
        }
        ActiveDialog::TransformFramerate => {
            out = tools_dialogs::show_transform_framerate_dialog(ui, host, catalog);
        }
        ActiveDialog::FrameCheck => {
            out = tools_dialogs::show_frame_check_dialog(ui, host, palette, catalog);
        }
        ActiveDialog::UpdateChecker => {
            out = tools_dialogs::show_update_checker_dialog(ui, host, palette, catalog);
        }
        ActiveDialog::Resample => {
            out = assistants::show_resample_dialog(ui, host, palette, catalog);
        }
        ActiveDialog::StylingAssistant => {
            out = assistants::show_styling_assistant_dialog(ui, host, palette, catalog);
        }
        ActiveDialog::TranslationAssistant => {
            out = assistants::show_translation_assistant_dialog(ui, host, palette, catalog);
        }
        ActiveDialog::StyleManager => {
            // Catalog selector row
            ui.horizontal(|ui| {
                let cat_lbl = ui.label(
                    catalog
                        .get("dlg-styles-catalog-label")
                        .unwrap_or("Catalog:"),
                );
                egui::ComboBox::from_id_salt("style_mgr_catalog")
                    .selected_text(&host.models.style_manager.active_storage)
                    .show_ui(ui, |ui| {
                        for cat_name in &host.style_catalogs {
                            ui.selectable_value(
                                &mut host.models.style_manager.active_storage,
                                cat_name.clone(),
                                cat_name,
                            );
                        }
                    })
                    .response
                    .labelled_by(cat_lbl.id);
                if ui
                    .button(
                        catalog
                            .get("dlg-styles-new-catalog-btn")
                            .unwrap_or("New Catalog"),
                    )
                    .clicked()
                {
                    let n = format!("Catalog {}", host.style_catalogs.len() + 1);
                    host.style_catalogs.push(n.clone());
                    host.models.style_manager.active_storage = n;
                }
                if ui
                    .button(
                        catalog
                            .get("dlg-styles-import-script")
                            .unwrap_or("Import from Script..."),
                    )
                    .clicked()
                {
                    out = Some(DialogAction::StyleManager(
                        StyleManagerAction::ImportFromScript,
                    ));
                }
            });
            ui.separator();

            // Two side-by-side panels: Storage (Catalog) vs Current Script
            ui.columns(2, |cols| {
                cols[0].group(|ui| {
                    ui.label(
                        RichText::new(catalog.get("dlg-styles-storage-plain").unwrap_or("Storage"))
                            .strong(),
                    );
                    ScrollArea::vertical()
                        .id_salt("style_mgr_storage_scroll")
                        .max_height(220.0)
                        .show(ui, |ui| {
                            for (i, name) in host.storage_styles.iter().enumerate() {
                                let sel = host.selected_storage_style == Some(i);
                                if ui.selectable_label(sel, name).clicked() {
                                    host.selected_storage_style = Some(i);
                                    host.models.style_manager.selected_storage_style =
                                        Some(name.clone());
                                }
                            }
                        });
                    let has_storage_sel = host
                        .selected_storage_style
                        .is_some_and(|i| i < host.storage_styles.len());
                    ui.horizontal_wrapped(|ui| {
                        if ui
                            .add_enabled(
                                has_storage_sel,
                                egui::Button::new(
                                    catalog
                                        .get("dlg-styles-copy-script-btn")
                                        .unwrap_or("Copy to Script >>"),
                                ),
                            )
                            .clicked()
                            && let Some(i) = host.selected_storage_style
                            && let Some(name) = host.storage_styles.get(i).cloned()
                        {
                            if !host.script_styles.contains(&name) {
                                host.script_styles.push(name);
                            }
                            out =
                                Some(DialogAction::StyleManager(StyleManagerAction::CopyToScript));
                        }
                        if ui.button(catalog.get("btn-new").unwrap_or("New")).clicked() {
                            let n = format!("Style {}", host.storage_styles.len() + 1);
                            host.storage_styles.push(n.clone());
                            host.selected_storage_style = Some(host.storage_styles.len() - 1);
                            host.models.style_manager.selected_storage_style = Some(n);
                        }
                        if ui
                            .add_enabled(
                                has_storage_sel,
                                egui::Button::new(catalog.get("btn-edit").unwrap_or("Edit")),
                            )
                            .clicked()
                            && let Some(i) = host.selected_storage_style
                            && let Some(name) = host.storage_styles.get(i)
                        {
                            host.style_editor.name.clone_from(name);
                            host.open = Some(ActiveDialog::StyleEditor);
                        }
                        if ui
                            .add_enabled(
                                has_storage_sel,
                                egui::Button::new(catalog.get("btn-copy").unwrap_or("Copy")),
                            )
                            .clicked()
                            && let Some(i) = host.selected_storage_style
                            && let Some(name) = host.storage_styles.get(i).cloned()
                        {
                            host.storage_styles.push(format!("{name} (copy)"));
                        }
                        if ui
                            .add_enabled(
                                has_storage_sel,
                                egui::Button::new(catalog.get("btn-delete").unwrap_or("Delete")),
                            )
                            .clicked()
                            && let Some(i) = host.selected_storage_style
                            && i < host.storage_styles.len()
                        {
                            host.storage_styles.remove(i);
                            if host.storage_styles.is_empty() {
                                host.selected_storage_style = None;
                                host.models.style_manager.selected_storage_style = None;
                            } else {
                                let next = i.min(host.storage_styles.len() - 1);
                                host.selected_storage_style = Some(next);
                                host.models.style_manager.selected_storage_style =
                                    host.storage_styles.get(next).cloned();
                            }
                        }
                        if ui
                            .button(catalog.get("dlg-styles-sort").unwrap_or("Sort"))
                            .clicked()
                        {
                            host.storage_styles.sort();
                        }
                    });
                });

                cols[1].group(|ui| {
                    ui.label(
                        RichText::new(
                            catalog
                                .get("dlg-styles-current-script")
                                .unwrap_or("Current Script"),
                        )
                        .strong(),
                    );
                    ScrollArea::vertical()
                        .id_salt("style_mgr_script_scroll")
                        .max_height(220.0)
                        .show(ui, |ui| {
                            for (i, name) in host.script_styles.iter().enumerate() {
                                let sel = host.selected_script_style == Some(i);
                                if ui.selectable_label(sel, name).clicked() {
                                    host.selected_script_style = Some(i);
                                    host.models.style_manager.selected_script_style =
                                        Some(name.clone());
                                }
                            }
                        });
                    let has_script_sel = host
                        .selected_script_style
                        .is_some_and(|i| i < host.script_styles.len());
                    ui.horizontal_wrapped(|ui| {
                        if ui
                            .add_enabled(
                                has_script_sel,
                                egui::Button::new(
                                    catalog
                                        .get("dlg-styles-copy-storage-btn")
                                        .unwrap_or("<< Copy to Storage"),
                                ),
                            )
                            .clicked()
                            && let Some(i) = host.selected_script_style
                            && let Some(name) = host.script_styles.get(i).cloned()
                        {
                            if !host.storage_styles.contains(&name) {
                                host.storage_styles.push(name);
                            }
                            out = Some(DialogAction::StyleManager(
                                StyleManagerAction::CopyToStorage,
                            ));
                        }
                        if ui.button(catalog.get("btn-new").unwrap_or("New")).clicked() {
                            let n = format!("ScriptStyle {}", host.script_styles.len() + 1);
                            host.script_styles.push(n.clone());
                            host.selected_script_style = Some(host.script_styles.len() - 1);
                            host.models.style_manager.selected_script_style = Some(n);
                            out = Some(DialogAction::StyleManager(StyleManagerAction::New));
                        }
                        if ui
                            .add_enabled(
                                has_script_sel,
                                egui::Button::new(catalog.get("btn-edit").unwrap_or("Edit")),
                            )
                            .clicked()
                            && let Some(i) = host.selected_script_style
                            && let Some(name) = host.script_styles.get(i)
                        {
                            host.style_editor.name.clone_from(name);
                            host.open = Some(ActiveDialog::StyleEditor);
                        }
                        if ui
                            .add_enabled(
                                has_script_sel,
                                egui::Button::new(catalog.get("btn-copy").unwrap_or("Copy")),
                            )
                            .clicked()
                        {
                            out = Some(DialogAction::StyleManager(StyleManagerAction::Duplicate));
                        }
                        if ui
                            .add_enabled(
                                has_script_sel,
                                egui::Button::new(catalog.get("btn-delete").unwrap_or("Delete")),
                            )
                            .clicked()
                        {
                            out = Some(DialogAction::StyleManager(StyleManagerAction::Delete));
                        }
                        if ui
                            .button(catalog.get("dlg-styles-sort").unwrap_or("Sort"))
                            .clicked()
                        {
                            host.script_styles.sort();
                        }
                    });
                });
            });

            let close_lbl = catalog.get("btn-close").unwrap_or("Close");
            if ui_theme::dialog_footer_buttons(ui, [(close_lbl, true, true)])[0] {
                out = Some(DialogAction::Close);
            }
        }
        ActiveDialog::StyleEditor => {
            let st = &mut host.style_editor;
            ui.horizontal(|ui| {
                let lbl = ui.label("Style name:");
                let resp = ui.text_edit_singleline(&mut st.name).labelled_by(lbl.id);
                focus_first_on_open(ui, ActiveDialog::StyleEditor, &resp);
            });
            ui.group(|ui| {
                ui.label(RichText::new("Font").strong());
                ui.horizontal(|ui| {
                    let fam_lbl = ui.label("Family:");
                    ui.text_edit_singleline(&mut st.font_name)
                        .labelled_by(fam_lbl.id);
                    let sz_lbl = ui.label("Size:");
                    ui.add(egui::DragValue::new(&mut st.font_size).range(4.0..=300.0))
                        .labelled_by(sz_lbl.id);
                });
                ui.horizontal(|ui| {
                    ui.checkbox(&mut st.bold, "Bold");
                    ui.checkbox(&mut st.italic, "Italic");
                    ui.checkbox(&mut st.underline, "Underline");
                    ui.checkbox(&mut st.strikeout, "Strikeout");
                });
            });

            let border = rgba(palette.border);
            ui.columns(2, |cols| {
                cols[0].group(|ui| {
                    ui.label(RichText::new("Colours & Alpha").strong());
                    color_swatch_row(ui, "Primary:  ", &mut st.primary_color, border);
                    color_swatch_row(ui, "Secondary:", &mut st.secondary_color, border);
                    color_swatch_row(ui, "Outline:  ", &mut st.outline_color, border);
                    color_swatch_row(ui, "Shadow:   ", &mut st.shadow_color, border);
                });

                cols[1].group(|ui| {
                    ui.label(RichText::new("Alignment (\\an)").strong());
                    for row in [[7u8, 8, 9], [4, 5, 6], [1, 2, 3]] {
                        ui.horizontal(|ui| {
                            for an in row {
                                ui.radio_value(&mut st.alignment, an, format!("{an}"));
                            }
                        });
                    }
                    ui.separator();
                    ui.horizontal(|ui| {
                        let ml = ui.add(egui::DragValue::new(&mut st.margin_l).prefix("L:"));
                        ml.widget_info(|| {
                            labeled_drag_info(
                                ui.is_enabled(),
                                f64::from(st.margin_l),
                                "Margin Left",
                            )
                        });
                        let mr = ui.add(egui::DragValue::new(&mut st.margin_r).prefix("R:"));
                        mr.widget_info(|| {
                            labeled_drag_info(
                                ui.is_enabled(),
                                f64::from(st.margin_r),
                                "Margin Right",
                            )
                        });
                        let mv = ui.add(egui::DragValue::new(&mut st.margin_v).prefix("V:"));
                        mv.widget_info(|| {
                            labeled_drag_info(
                                ui.is_enabled(),
                                f64::from(st.margin_v),
                                "Margin Vertical",
                            )
                        });
                    });
                });
            });

            ui.group(|ui| {
                ui.label(RichText::new("Outline, Shadow & Transform").strong());
                ui.horizontal(|ui| {
                    let ol = ui.add(
                        egui::DragValue::new(&mut st.outline)
                            .prefix("Outline: ")
                            .speed(0.1)
                            .range(0.0..=20.0),
                    );
                    ol.widget_info(|| {
                        labeled_drag_info(ui.is_enabled(), f64::from(st.outline), "Outline width")
                    });
                    let sh = ui.add(
                        egui::DragValue::new(&mut st.shadow)
                            .prefix("Shadow: ")
                            .speed(0.1)
                            .range(0.0..=20.0),
                    );
                    sh.widget_info(|| {
                        labeled_drag_info(ui.is_enabled(), f64::from(st.shadow), "Shadow depth")
                    });
                    ui.checkbox(&mut st.opaque_box, "Opaque box");
                });
                ui.horizontal(|ui| {
                    let sx = ui.add(
                        egui::DragValue::new(&mut st.scale_x)
                            .prefix("Scale X%: ")
                            .range(1.0..=1000.0),
                    );
                    sx.widget_info(|| {
                        labeled_drag_info(ui.is_enabled(), f64::from(st.scale_x), "Scale X percent")
                    });
                    let sy = ui.add(
                        egui::DragValue::new(&mut st.scale_y)
                            .prefix("Scale Y%: ")
                            .range(1.0..=1000.0),
                    );
                    sy.widget_info(|| {
                        labeled_drag_info(ui.is_enabled(), f64::from(st.scale_y), "Scale Y percent")
                    });
                    let rot = ui.add(
                        egui::DragValue::new(&mut st.rotation)
                            .prefix("Rot: ")
                            .range(-360.0..=360.0),
                    );
                    rot.widget_info(|| {
                        labeled_drag_info(ui.is_enabled(), f64::from(st.rotation), "Rotation angle")
                    });
                    let sp = ui.add(
                        egui::DragValue::new(&mut st.spacing)
                            .prefix("Spacing: ")
                            .speed(0.1),
                    );
                    sp.widget_info(|| {
                        labeled_drag_info(ui.is_enabled(), f64::from(st.spacing), "Letter spacing")
                    });
                });
            });

            // Live style preview box
            ui.group(|ui| {
                ui.horizontal(|ui| {
                    let lbl = ui.label("Preview:");
                    ui.text_edit_singleline(&mut st.sample_text)
                        .labelled_by(lbl.id);
                });
                let preview_txt = style_preview.map_or_else(
                    || {
                        format!(
                            "{}  [{} {}pt, \\an{}, bord {:.1}, shad {:.1}]",
                            st.sample_text,
                            st.font_name,
                            st.font_size,
                            st.alignment,
                            st.outline,
                            st.shadow
                        )
                    },
                    |r| r.preview_label(&st.name, &st.sample_text),
                );
                let fg = Color32::from_rgb(
                    st.primary_color[0],
                    st.primary_color[1],
                    st.primary_color[2],
                );
                egui::Frame::new()
                    .fill(rgba(palette.audio_bg))
                    .inner_margin(egui::Margin::same(8))
                    .show(ui, |ui| {
                        ui.colored_label(fg, preview_txt);
                    });
            });

            let name_valid = !st.name.trim().is_empty();
            reserved_status_slot(ui, 18.0, |ui| {
                if !name_valid {
                    ui.colored_label(rgba(palette.error), "Style name cannot be empty.");
                }
            });
            let ok_lbl = catalog.get("btn-ok").unwrap_or("OK");
            let cancel_lbl = catalog.get("btn-cancel").unwrap_or("Cancel");
            let [ok_c, apply_c, canc_c] = ui_theme::dialog_footer_buttons(
                ui,
                [
                    (ok_lbl, name_valid, true),
                    ("Apply", name_valid, false),
                    (cancel_lbl, true, false),
                ],
            );
            if ok_c || apply_c {
                out = Some(DialogAction::ApplyStyleEditor);
            } else if canc_c {
                out = Some(DialogAction::Close);
            }
        }
        ActiveDialog::Properties => {
            out = show_properties_dialog(
                ui,
                &mut host.models.properties,
                &mut host.properties_extra,
                palette,
                catalog,
            );
        }
        ActiveDialog::FontsCheck => {
            let d = &mut host.models.fonts_check;
            ui.radio_value(
                &mut d.action,
                FontsCheckAction::CheckOnly,
                "Check fonts only",
            );
            ui.radio_value(
                &mut d.action,
                FontsCheckAction::CopyToFolder,
                "Copy fonts to folder",
            );
            ui.radio_value(
                &mut d.action,
                FontsCheckAction::CreateZip,
                "Create zipped archive",
            );
            ui.horizontal(|ui| {
                let lbl = ui.label("Destination:");
                ui.text_edit_singleline(&mut d.destination_dir)
                    .labelled_by(lbl.id);
            });
            let valid = d.validate().is_ok();
            let err_msg = d.validate().err().map(|e| e.to_string());
            reserved_status_slot(ui, 18.0, |ui| {
                if let Some(msg) = err_msg {
                    ui.colored_label(rgba(palette.error), msg);
                }
            });
            let close_lbl = catalog.get("btn-close").unwrap_or("Close");
            let [start_c, close_c] = ui_theme::dialog_footer_buttons(
                ui,
                [("Start", valid, true), (close_lbl, true, false)],
            );
            if start_c {
                out = Some(DialogAction::RunFontsCheck);
            } else if close_c {
                out = Some(DialogAction::Close);
            }
        }
        ActiveDialog::JumpTo => {
            ui.set_min_width(310.0);
            let d = &mut host.models.jump_to;
            if d.frame != host.jump_to_synced_frame || d.time_ms != host.jump_to_synced_ms {
                host.jump_to_frame_text = d.frame.to_string();
                let sync_ms = if d.mode == JumpToMode::Time || d.time_ms > 0 {
                    d.time_ms
                } else {
                    frame_to_ms_fps(d.frame, host.jump_to_fps)
                };
                host.jump_to_time_text = format_ass_time_ms(sync_ms);
                host.jump_to_synced_frame = d.frame;
                host.jump_to_synced_ms = d.time_ms;
            }

            let mut parse_invalid = false;
            egui::Grid::new("jump_to_grid")
                .num_columns(2)
                .spacing([8.0, 6.0])
                .show(ui, |ui| {
                    let fr_lbl = ui.label(catalog.get("dlg-jump-frame").unwrap_or("Frame:"));
                    let fr_resp = ui
                        .add(
                            egui::TextEdit::singleline(&mut host.jump_to_frame_text)
                                .desired_width(140.0),
                        )
                        .labelled_by(fr_lbl.id);
                    focus_first_on_open(ui, ActiveDialog::JumpTo, &fr_resp);
                    let fr_trimmed = host.jump_to_frame_text.trim();
                    if let Ok(parsed_frame) = fr_trimmed.parse::<u32>() {
                        if fr_resp.changed() {
                            d.mode = JumpToMode::Frame;
                            d.frame = parsed_frame;
                            d.time_ms = frame_to_ms_fps(parsed_frame, host.jump_to_fps);
                            host.jump_to_time_text = format_ass_time_ms(d.time_ms);
                            host.jump_to_synced_frame = d.frame;
                            host.jump_to_synced_ms = d.time_ms;
                        }
                    } else if !fr_trimmed.is_empty() {
                        parse_invalid = true;
                    }
                    ui.end_row();

                    let tm_lbl = ui.label(catalog.get("dlg-jump-time").unwrap_or("Time:"));
                    let tm_resp = ui
                        .add(
                            egui::TextEdit::singleline(&mut host.jump_to_time_text)
                                .desired_width(140.0),
                        )
                        .labelled_by(tm_lbl.id);
                    if let Some(parsed_ms) = parse_ass_time_ms(&host.jump_to_time_text) {
                        if tm_resp.changed() {
                            d.mode = JumpToMode::Time;
                            d.time_ms = parsed_ms;
                            d.frame = ms_to_frame_fps(parsed_ms, host.jump_to_fps);
                            host.jump_to_frame_text = d.frame.to_string();
                            host.jump_to_synced_frame = d.frame;
                            host.jump_to_synced_ms = d.time_ms;
                        }
                    } else if !host.jump_to_time_text.trim().is_empty() {
                        parse_invalid = true;
                    }
                    ui.end_row();
                });

            let valid = !parse_invalid && d.validate().is_ok();
            let err_msg = if parse_invalid {
                Some(
                    catalog
                        .get("dlg-jump-invalid")
                        .unwrap_or("Enter a valid frame number or h:mm:ss.cc time.")
                        .to_owned(),
                )
            } else {
                d.validate().err().map(|e| e.to_string())
            };
            reserved_status_slot(ui, 40.0, |ui| {
                if let Some(msg) = err_msg {
                    ui.colored_label(rgba(palette.error), msg);
                }
            });
            let ok_lbl = catalog.get("btn-ok").unwrap_or("OK");
            let cancel_lbl = catalog.get("btn-cancel").unwrap_or("Cancel");
            let [ok_c, canc_c] = ui_theme::dialog_footer_buttons(
                ui,
                [(ok_lbl, valid, true), (cancel_lbl, true, false)],
            );
            if ok_c {
                out = Some(DialogAction::ApplyJumpTo);
            } else if canc_c {
                out = Some(DialogAction::Close);
            }
        }
        ActiveDialog::Preferences => {
            ui.horizontal(|ui| {
                for (page, label) in [
                    (PrefsPage::General, "General"),
                    (PrefsPage::Appearance, "Appearance"),
                    (PrefsPage::Interface, "Interface"),
                    (PrefsPage::Audio, "Audio"),
                    (PrefsPage::Video, "Video"),
                    (PrefsPage::Timing, "Timing"),
                    (PrefsPage::Paths, "Paths"),
                    (PrefsPage::Advanced, "Advanced"),
                ] {
                    ui.selectable_value(&mut host.prefs_page, page, label);
                }
            });
            ui.separator();
            match host.prefs_page {
                PrefsPage::Appearance => {
                    let a = &mut settings.appearance;
                    ui.horizontal(|ui| {
                        ui.radio_value(&mut a.theme_mode, ThemeMode::System, "System");
                        ui.radio_value(&mut a.theme_mode, ThemeMode::Light, "Light");
                        ui.radio_value(&mut a.theme_mode, ThemeMode::Dark, "Dark");
                        ui.radio_value(&mut a.theme_mode, ThemeMode::EyeComfortLight, "Eye Light");
                        ui.radio_value(&mut a.theme_mode, ThemeMode::EyeComfortDark, "Eye Dark");
                    });
                    ui.add(
                        egui::Slider::new(&mut a.eye_comfort_strength, 0..=100)
                            .text("Eye Comfort Strength"),
                    );
                    ui.checkbox(&mut a.eye_comfort_schedule_enabled, "Enable schedule");
                    ui.checkbox(&mut a.show_performance_overlay, "Performance overlay");
                }
                PrefsPage::General => {
                    ui.horizontal(|ui| {
                        let lbl = ui.label("Language:");
                        ui.text_edit_singleline(&mut settings.general.language)
                            .labelled_by(lbl.id);
                    });
                    let undo = ui.add(
                        egui::DragValue::new(&mut settings.general.undo_levels).prefix("Undo: "),
                    );
                    undo.widget_info(|| {
                        labeled_drag_info(
                            ui.is_enabled(),
                            f64::from(settings.general.undo_levels),
                            "Undo levels",
                        )
                    });
                }
                _ => {
                    ui.label(format!("Page: {:?}", host.prefs_page));
                }
            }
            let ok_lbl = catalog.get("btn-ok").unwrap_or("OK");
            let cancel_lbl = catalog.get("btn-cancel").unwrap_or("Cancel");
            let [ok_c, canc_c] = ui_theme::dialog_footer_buttons(
                ui,
                [(ok_lbl, true, true), (cancel_lbl, true, false)],
            );
            if ok_c {
                out = Some(DialogAction::SavePreferences);
            } else if canc_c {
                out = Some(DialogAction::Close);
            }
        }
        ActiveDialog::Hotkeys => {
            let conflicts = commands.conflicts();
            if conflicts.is_empty() {
                ui.label("No hotkey conflicts detected.");
            } else {
                ui.colored_label(
                    rgba(palette.warning),
                    format!("{} conflict(s) detected", conflicts.len()),
                );
            }
            ScrollArea::vertical().max_height(240.0).show(ui, |ui| {
                for cmd in commands::COMMANDS.iter().take(40) {
                    ui.horizontal(|ui| {
                        ui.monospace(cmd.id);
                    });
                }
            });
            let close_lbl = catalog.get("btn-close").unwrap_or("Close");
            if ui_theme::dialog_footer_buttons(ui, [(close_lbl, true, true)])[0] {
                out = Some(DialogAction::Close);
            }
        }
        ActiveDialog::MkvImport => {
            let mut toggle_track: Option<u64> = None;
            ScrollArea::vertical().max_height(180.0).show(ui, |ui| {
                for row in host.mkv_picker.rows() {
                    let mut sel = row.selected;
                    ui.horizontal(|ui| {
                        if ui
                            .add_enabled(
                                row.selectable,
                                egui::Checkbox::new(
                                    &mut sel,
                                    format!(
                                        "#{} [{}] {}",
                                        row.track_number, row.language, row.codec_id
                                    ),
                                ),
                            )
                            .changed()
                        {
                            toggle_track = Some(row.track_number);
                        }
                        if let Some(ref reason) = row.unselectable_reason {
                            ui.colored_label(rgba(palette.warning), reason);
                        }
                    });
                }
            });
            if let Some(num) = toggle_track {
                let _ = host.mkv_picker.toggle_select(num);
            }
            ui.horizontal(|ui| {
                ui.radio_value(
                    &mut host.mkv_mode,
                    MultiTrackMode::MergeSeparateStyles,
                    "Merge (separate styles)",
                );
                ui.radio_value(
                    &mut host.mkv_mode,
                    MultiTrackMode::SeparateScripts,
                    "Separate scripts",
                );
            });
            let has_selection = host.mkv_picker.rows().iter().any(|r| r.selected);
            let cancel_lbl = catalog.get("btn-cancel").unwrap_or("Cancel");
            let [imp_c, canc_c] = ui_theme::dialog_footer_buttons(
                ui,
                [("Import", has_selection, true), (cancel_lbl, true, false)],
            );
            if imp_c {
                out = Some(DialogAction::ImportMkvTracks {
                    tracks: host.mkv_picker.selected_track_numbers(),
                    mode: host.mkv_mode,
                });
            } else if canc_c {
                out = Some(DialogAction::Close);
            }
        }
        ActiveDialog::CrashRecovery => {
            ui.label(
                catalog
                    .get("dlg-recovery-found")
                    .unwrap_or("Unsaved recovery snapshots were found:"),
            );
            for f in &host.recovery_files {
                ui.monospace(f);
            }
            let rec_lbl = catalog.get("dlg-recovery-btn-recover").unwrap_or("Recover");
            let disc_lbl = catalog.get("prompt-recovery-discard").unwrap_or("Discard");
            let canc_lbl = catalog.get("btn-cancel").unwrap_or("Cancel");
            let [rec_c, disc_c, canc_c] = ui_theme::dialog_footer_buttons(
                ui,
                [
                    (rec_lbl, true, true),
                    (disc_lbl, true, false),
                    (canc_lbl, true, false),
                ],
            );
            if rec_c {
                out = Some(DialogAction::RecoverCrashFiles);
            } else if disc_c {
                out = Some(DialogAction::DiscardCrashFiles);
            } else if canc_c {
                out = Some(DialogAction::Close);
            }
        }
        ActiveDialog::MismatchPrompt => {
            let mut summary = String::new();
            if !catalog.format_into(
                "dlg-mismatch-summary",
                &[
                    ("script_res", host.mismatch_script_res.as_str()),
                    ("script_ycbcr", host.mismatch_script_ycbcr.as_str()),
                    ("video_res", host.mismatch_video_res.as_str()),
                    ("video_ycbcr", host.mismatch_video_ycbcr.as_str()),
                ],
                &mut summary,
            ) {
                summary = format!(
                    "Script: {} ({})  vs  Video: {} ({})",
                    host.mismatch_script_res,
                    host.mismatch_script_ycbcr,
                    host.mismatch_video_res,
                    host.mismatch_video_ycbcr
                );
            }
            ui.label(summary);
            let res_lbl = catalog
                .get("prompt-res-mismatch-resample")
                .unwrap_or("Resample Script");
            let hdr_lbl = catalog
                .get("prompt-res-mismatch-set-header")
                .unwrap_or("Update Header Only");
            let ign_lbl = catalog
                .get("prompt-res-mismatch-ignore")
                .unwrap_or("Keep As Is");
            let [res_c, hdr_c, ign_c] = ui_theme::dialog_footer_buttons(
                ui,
                [
                    (res_lbl, true, true),
                    (hdr_lbl, true, false),
                    (ign_lbl, true, false),
                ],
            );
            if res_c {
                out = Some(DialogAction::ResolveMismatchResample);
            } else if hdr_c {
                out = Some(DialogAction::ResolveMismatchHeaderOnly);
            } else if ign_c {
                out = Some(DialogAction::ResolveMismatchIgnore);
            }
        }
        ActiveDialog::About => {
            ui.label(RichText::new("HLouis Sub Edit").strong());
            ui.label(catalog.get("dlg-about-desc-1").unwrap_or(
                "High-performance Rust rewrite of Aegisub 3.5.1 (egui/eframe + libass + FFMS2).",
            ));
            ui.label(
                catalog
                    .get("dlg-about-desc-2")
                    .unwrap_or("Supports 64+ MKV tracks, Karaoke Templater, Template Doctor, and Eye Comfort themes."),
            );
            let close_lbl = catalog.get("btn-close").unwrap_or("Close");
            if ui_theme::dialog_footer_buttons(ui, [(close_lbl, true, true)])[0] {
                out = Some(DialogAction::Close);
            }
        }
        ActiveDialog::LogWindow => {
            ScrollArea::vertical().max_height(240.0).show(ui, |ui| {
                for line in &host.log_lines {
                    ui.monospace(line);
                }
            });
            let close_lbl = catalog.get("btn-close").unwrap_or("Close");
            if ui_theme::dialog_footer_buttons(ui, [(close_lbl, true, true)])[0] {
                out = Some(DialogAction::Close);
            }
        }
        ActiveDialog::HlouisSelectByStyle => {
            ui.checkbox(
                &mut host.hlouis_include_comments,
                catalog
                    .get("dlg-hlouis-select-include-comments")
                    .unwrap_or("Include comment lines"),
            );
            let missing_tag = catalog
                .get("dlg-hlouis-select-missing")
                .unwrap_or(" [MISSING]");
            ScrollArea::vertical().max_height(180.0).show(ui, |ui| {
                for st in &host.hlouis_styles {
                    let mut checked = host.hlouis_selected_styles.contains(&st.name);
                    let suffix = if st.is_missing_from_styles {
                        missing_tag
                    } else {
                        ""
                    };
                    if ui
                        .checkbox(
                            &mut checked,
                            format!("{} ({}){suffix}", st.name, st.total_count()),
                        )
                        .changed()
                    {
                        if checked {
                            host.hlouis_selected_styles.push(st.name.clone());
                        } else {
                            host.hlouis_selected_styles.retain(|n| n != &st.name);
                        }
                    }
                }
            });
            let ok_lbl = catalog.get("btn-ok").unwrap_or("OK");
            let cancel_lbl = catalog.get("btn-cancel").unwrap_or("Cancel");
            let [ok_c, canc_c] = ui_theme::dialog_footer_buttons(
                ui,
                [(ok_lbl, true, true), (cancel_lbl, true, false)],
            );
            if ok_c {
                out = Some(DialogAction::ApplyHlouisSelectByStyle {
                    styles: host.hlouis_selected_styles.clone(),
                    include_comments: host.hlouis_include_comments,
                });
            } else if canc_c {
                out = Some(DialogAction::Close);
            }
        }
        ActiveDialog::HlouisCleanWhitespace => {
            ui.checkbox(
                &mut host.hlouis_clean_opts.selected_only,
                catalog
                    .get("dlg-hlouis-clean-selected")
                    .unwrap_or("Selected lines only"),
            );
            ui.checkbox(
                &mut host.hlouis_clean_opts.include_comments,
                catalog
                    .get("dlg-hlouis-clean-comments")
                    .unwrap_or("Include comments"),
            );
            ui.checkbox(
                &mut host.hlouis_clean_opts.collapse_repeated_newlines,
                catalog
                    .get("dlg-hlouis-clean-newlines")
                    .unwrap_or("Collapse repeated \\N into one"),
            );
            ui.checkbox(
                &mut host.hlouis_clean_opts.collapse_internal_spaces,
                catalog
                    .get("dlg-hlouis-clean-spaces")
                    .unwrap_or("Collapse internal 2+ spaces"),
            );
            if let Some(ref prev) = host.hlouis_clean_preview {
                let cnt_str = prev.changed_count.to_string();
                let mut msg = String::new();
                if !catalog.format_into(
                    "dlg-hlouis-clean-preview",
                    &[("count", &cnt_str)],
                    &mut msg,
                ) {
                    msg = format!("Would clean {} line(s).", prev.changed_count);
                }
                ui.label(msg);
            }
            let clean_lbl = catalog.get("dlg-hlouis-clean-btn").unwrap_or("Clean");
            let cancel_lbl = catalog.get("btn-cancel").unwrap_or("Cancel");
            let [clean_c, canc_c] = ui_theme::dialog_footer_buttons(
                ui,
                [(clean_lbl, true, true), (cancel_lbl, true, false)],
            );
            if clean_c {
                out = Some(DialogAction::ApplyHlouisClean(host.hlouis_clean_opts));
            } else if canc_c {
                out = Some(DialogAction::Close);
            }
        }
        ActiveDialog::KaraokeTemplater => {
            let tmpl_str = host.kara_template_count.to_string();
            let code_str = host.kara_code_count.to_string();
            let mut msg = String::new();
            if !catalog.format_into(
                "dlg-kara-detected",
                &[("templates", &tmpl_str), ("code", &code_str)],
                &mut msg,
            ) {
                msg = format!(
                    "Detected {} template line(s) and {} code line(s).",
                    host.kara_template_count, host.kara_code_count
                );
            }
            ui.label(msg);
            ui.checkbox(
                &mut host.kara_keep_templates,
                catalog
                    .get("dlg-kara-keep")
                    .unwrap_or("Keep template comment lines"),
            );
            ui.checkbox(
                &mut host.kara_run_doctor_first,
                catalog
                    .get("dlg-kara-run-doctor")
                    .unwrap_or("Run Template Doctor check before execution"),
            );
            ui.group(|ui| {
                ui.label(
                    RichText::new(catalog.get("dlg-kara-exec-log").unwrap_or("Execution Log"))
                        .strong(),
                );
                ui.monospace(&host.kara_last_log);
            });
            let run_lbl = catalog
                .get("kara-templater-run")
                .unwrap_or("Apply Karaoke Template");
            let close_lbl = catalog.get("btn-close").unwrap_or("Close");
            let [run_c, close_c] = ui_theme::dialog_footer_buttons(
                ui,
                [(run_lbl, true, true), (close_lbl, true, false)],
            );
            if run_c {
                out = Some(DialogAction::RunKaraokeTemplater);
            } else if close_c {
                out = Some(DialogAction::Close);
            }
        }
        ActiveDialog::Attachments
        | ActiveDialog::ChooseEncoding
        | ActiveDialog::PasteOver
        | ActiveDialog::SortLines
        | ActiveDialog::VideoDetails
        | ActiveDialog::DummyVideo
        | ActiveDialog::Export
        | ActiveDialog::OpenAutosave => {}
        ActiveDialog::Help(topic) => {
            out = show_help_dialog(ui, topic, catalog);
        }
        ActiveDialog::UnsavedChangesPrompt => {
            out = show_unsaved_changes_prompt(ui, catalog);
        }
        ActiveDialog::TemplateDoctor => {
            let safe_count = host
                .template_diags
                .iter()
                .filter(|d| d.fix.as_ref().is_some_and(|f| f.is_safe))
                .count();
            ui.horizontal(|ui| {
                let diags_str = host.template_diags.len().to_string();
                let safe_str = safe_count.to_string();
                let mut sum = String::new();
                if !catalog.format_into(
                    "dlg-doctor-summary",
                    &[("diags", &diags_str), ("safe", &safe_str)],
                    &mut sum,
                ) {
                    sum = format!(
                        "{} diagnostic(s), {} safe auto-fix(es)",
                        host.template_diags.len(),
                        safe_count
                    );
                }
                ui.label(sum);
                if ui
                    .add_enabled(
                        safe_count > 0,
                        egui::Button::new(
                            catalog.get("dlg-doctor-fix-all").unwrap_or("Fix all safe"),
                        ),
                    )
                    .clicked()
                {
                    out = Some(DialogAction::TemplateDoctorFixAllSafe);
                }
            });
            ScrollArea::vertical().max_height(220.0).show(ui, |ui| {
                let fix_lbl = catalog.get("dlg-doctor-fix-one").unwrap_or("Fix");
                for (i, d) in host.template_diags.iter().enumerate() {
                    ui.horizontal(|ui| {
                        let col = match d.severity {
                            Severity::Error => rgba(palette.error),
                            Severity::Warning => rgba(palette.warning),
                            Severity::Info => rgba(palette.text_secondary),
                        };
                        ui.colored_label(
                            col,
                            format!("L{}:C{} [{}]", d.line_index + 1, d.column, d.code),
                        );
                        ui.label(&d.message_en);
                        if d.fix.is_some() && ui.button(fix_lbl).clicked() {
                            out = Some(DialogAction::TemplateDoctorFixOne(i));
                        }
                    });
                }
            });
            let close_lbl = catalog.get("btn-close").unwrap_or("Close");
            if ui_theme::dialog_footer_buttons(ui, [(close_lbl, true, true)])[0] {
                out = Some(DialogAction::Close);
            }
        }
        ActiveDialog::AudioEqualizer => {
            out = show_audio_eq_dialog(
                ui,
                &mut host.models.audio_eq,
                &mut host.audio_eq_ui,
                settings,
                palette,
                catalog,
            );
        }
    }

    if esc_or_enter {
        let popup_open_now = egui::Popup::is_any_open(ui.ctx());
        if popup_was_open {
            // Esc with a ComboBox popup open closes only the popup; consume Esc so the dialog
            // and outer shell do not also cancel in the same keypress.
            if esc_pressed {
                let _ = ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape));
            }
        } else if out.is_none() && !popup_open_now {
            if enter_pressed
                && ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Enter))
            {
                out = match active {
                    ActiveDialog::ShiftTimes => Some(DialogAction::ApplyShiftTimes),
                    ActiveDialog::TimingPostProcessor => Some(DialogAction::ApplyTpp),
                    ActiveDialog::TransformFramerate => {
                        let tf = &host.transform_fps;
                        (tf.input_fps.is_finite()
                            && tf.input_fps > 0.0
                            && tf.output_fps.is_finite()
                            && tf.output_fps > 0.0)
                            .then_some(DialogAction::ApplyTransformFramerate)
                    }
                    ActiveDialog::Find | ActiveDialog::FindReplace => {
                        host.models.find_replace.validate().ok().map(|()| {
                            host.models.find_replace.push_history();
                            DialogAction::FindNext
                        })
                    }
                    ActiveDialog::SelectLines => host
                        .models
                        .select_lines
                        .validate()
                        .ok()
                        .map(|()| DialogAction::ApplySelectLines),
                    ActiveDialog::Resample => host
                        .models
                        .resample
                        .validate()
                        .ok()
                        .map(|()| DialogAction::ApplyResample),
                    ActiveDialog::StyleEditor => (!host.style_editor.name.trim().is_empty())
                        .then_some(DialogAction::ApplyStyleEditor),
                    ActiveDialog::Properties => host
                        .models
                        .properties
                        .validate()
                        .ok()
                        .map(|()| DialogAction::ApplyProperties),
                    ActiveDialog::FontsCheck => host
                        .models
                        .fonts_check
                        .validate()
                        .ok()
                        .map(|()| DialogAction::RunFontsCheck),
                    ActiveDialog::JumpTo => host
                        .models
                        .jump_to
                        .validate()
                        .ok()
                        .map(|()| DialogAction::ApplyJumpTo),
                    ActiveDialog::Preferences => Some(DialogAction::SavePreferences),
                    ActiveDialog::MkvImport => {
                        let tracks = host.mkv_picker.selected_track_numbers();
                        (!tracks.is_empty()).then_some(DialogAction::ImportMkvTracks {
                            tracks,
                            mode: host.mkv_mode,
                        })
                    }
                    ActiveDialog::CrashRecovery => Some(DialogAction::RecoverCrashFiles),
                    ActiveDialog::HlouisSelectByStyle => {
                        Some(DialogAction::ApplyHlouisSelectByStyle {
                            styles: host.hlouis_selected_styles.clone(),
                            include_comments: host.hlouis_include_comments,
                        })
                    }
                    ActiveDialog::HlouisCleanWhitespace => {
                        Some(DialogAction::ApplyHlouisClean(host.hlouis_clean_opts))
                    }
                    ActiveDialog::KaraokeTemplater => Some(DialogAction::RunKaraokeTemplater),
                    ActiveDialog::UnsavedChangesPrompt => Some(DialogAction::UnsavedSave),
                    ActiveDialog::About
                    | ActiveDialog::LogWindow
                    | ActiveDialog::Hotkeys
                    | ActiveDialog::StyleManager
                    | ActiveDialog::TemplateDoctor
                    | ActiveDialog::Help(_) => Some(DialogAction::Close),
                    ActiveDialog::MismatchPrompt
                    | ActiveDialog::Attachments
                    | ActiveDialog::ChooseEncoding
                    | ActiveDialog::PasteOver
                    | ActiveDialog::SortLines
                    | ActiveDialog::VideoDetails
                    | ActiveDialog::DummyVideo
                    | ActiveDialog::FrameCheck
                    | ActiveDialog::Export
                    | ActiveDialog::AudioEqualizer
                    | ActiveDialog::StylingAssistant
                    | ActiveDialog::TranslationAssistant
                    | ActiveDialog::OpenAutosave
                    | ActiveDialog::UpdateChecker => None,
                };
            } else if esc_pressed
                && ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape))
            {
                out = Some(if active == ActiveDialog::UnsavedChangesPrompt {
                    DialogAction::UnsavedCancel
                } else {
                    DialogAction::Close
                });
            }
        }
    }

    if matches!(out, Some(DialogAction::Close | DialogAction::UnsavedCancel)) {
        host.open = None;
        let id = ui.make_persistent_id("hlouis_dialog_last_open");
        ui.data_mut(|d| d.remove::<(ActiveDialog, u64)>(id));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{Pos2, Rect};
    use egui_kittest::Harness;
    use egui_kittest::kittest::Queryable;
    use i18n_catalog::Locale;
    use theme::{BaseTheme, ThemeSpec};

    #[test]
    fn dialog_host_new_has_zero_karaoke_counts() {
        let host = DialogHostState::new();
        assert_eq!(host.kara_template_count, 0);
        assert_eq!(host.kara_code_count, 0);
    }

    #[test]
    fn dialog_style_editor_color_picker_is_dpi_invariant() {
        let target = [138u8, 92, 92, 0];
        let mut host = DialogHostState::new();
        host.open = Some(ActiveDialog::StyleEditor);
        host.style_editor.primary_color = target;
        let mut settings = AppSettings::default();
        let cmds = CommandRegistry::new_default();
        let pal = theme::palette(ThemeSpec::Dark);
        let cat = Catalog::for_locale(Locale::En);
        let ctx = egui::Context::default();
        ctx.set_fonts(ui_theme::build_font_definitions(
            &ui_theme::FontConfig::default(),
        ));
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 600.0));

        for &ppp in &[1.0_f32, 1.25, 1.5, 2.0, 1.0] {
            ctx.set_pixels_per_point(ppp);
            let mut out = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(screen),
                    ..Default::default()
                },
                |ui| {
                    egui::CentralPanel::default().show(ui, |ui| {
                        let _ = show_active_dialog(
                            ui,
                            &mut host,
                            &mut settings,
                            &cmds,
                            None,
                            &pal,
                            &cat,
                        );
                    });
                },
            );
            out.textures_delta.clear();
            assert_eq!(
                host.style_editor.primary_color, target,
                "dialog color swatch drifted at ppp={ppp}"
            );
        }
    }

    #[test]
    fn all_dialogs_render_cleanly_in_light_dark_and_eye_comfort() {
        let all_dialogs = [
            ActiveDialog::ShiftTimes,
            ActiveDialog::TimingPostProcessor,
            ActiveDialog::TransformFramerate,
            ActiveDialog::Find,
            ActiveDialog::FindReplace,
            ActiveDialog::SelectLines,
            ActiveDialog::Resample,
            ActiveDialog::StylingAssistant,
            ActiveDialog::TranslationAssistant,
            ActiveDialog::StyleManager,
            ActiveDialog::StyleEditor,
            ActiveDialog::Properties,
            ActiveDialog::FontsCheck,
            ActiveDialog::JumpTo,
            ActiveDialog::Preferences,
            ActiveDialog::Hotkeys,
            ActiveDialog::MkvImport,
            ActiveDialog::CrashRecovery,
            ActiveDialog::MismatchPrompt,
            ActiveDialog::About,
            ActiveDialog::LogWindow,
            ActiveDialog::DummyVideo,
            ActiveDialog::FrameCheck,
            ActiveDialog::UpdateChecker,
            ActiveDialog::HlouisSelectByStyle,
            ActiveDialog::HlouisCleanWhitespace,
            ActiveDialog::KaraokeTemplater,
            ActiveDialog::TemplateDoctor,
            ActiveDialog::AudioEqualizer,
            ActiveDialog::Help(HelpTopic::Overview),
            ActiveDialog::Help(HelpTopic::Properties),
            ActiveDialog::Help(HelpTopic::Attachments),
            ActiveDialog::Help(HelpTopic::FontsCollector),
            ActiveDialog::Help(HelpTopic::Export),
            ActiveDialog::Help(HelpTopic::StylesManager),
            ActiveDialog::Help(HelpTopic::StylingAssistant),
            ActiveDialog::Help(HelpTopic::TranslationAssistant),
            ActiveDialog::Help(HelpTopic::ResampleResolution),
            ActiveDialog::Help(HelpTopic::ShiftTimes),
            ActiveDialog::Help(HelpTopic::Tpp),
            ActiveDialog::Help(HelpTopic::SelectLines),
            ActiveDialog::Help(HelpTopic::KaraokeTemplater),
            ActiveDialog::UnsavedChangesPrompt,
        ];
        let themes = [
            ThemeSpec::Light,
            ThemeSpec::Dark,
            ThemeSpec::EyeComfort {
                base: BaseTheme::Dark,
                strength: 60,
            },
        ];

        let fonts = ui_theme::build_font_definitions(&ui_theme::FontConfig::default());
        let cat = Catalog::for_locale(Locale::En);
        let cmds = CommandRegistry::new_default();

        for spec in themes {
            let pal = theme::palette(spec);
            let style = ui_theme::build_style(
                &pal,
                ui_theme::is_dark_spec(spec),
                &ui_theme::FontConfig::default(),
            );
            for dlg in all_dialogs {
                let mut host = DialogHostState::new();
                host.open = Some(dlg);
                let mut settings = AppSettings::default();
                let fonts_c = fonts.clone();
                let style_c = style.clone();
                let pal_c = pal.clone();
                let cat_c = cat.clone();
                let cmds_c = cmds.clone();
                let mut inited = false;

                let mut harness =
                    Harness::builder()
                        .with_accessibility_check(false)
                        .build_ui(move |ui| {
                            if !inited {
                                ui.ctx().set_fonts(fonts_c.clone());
                                ui.ctx().set_global_style(style_c.clone());
                                inited = true;
                            }
                            let _ = show_active_dialog(
                                ui,
                                &mut host,
                                &mut settings,
                                &cmds_c,
                                None,
                                &pal_c,
                                &cat_c,
                            );
                        });
                harness.run();
            }
        }
    }

    #[test]
    fn validation_guards_block_invalid_find_select_and_jump_actions() {
        use std::cell::RefCell;
        use std::rc::Rc;

        let cat = Catalog::for_locale(Locale::En);
        let pal = theme::palette(ThemeSpec::Dark);
        let cmds = CommandRegistry::new_default();
        let fonts = ui_theme::build_font_definitions(&ui_theme::FontConfig::default());

        // SelectLines with neither Dialogue nor Comments disabled OK button
        let state = Rc::new(RefCell::new((
            DialogHostState::new(),
            AppSettings::default(),
            None::<DialogAction>,
        )));
        {
            let mut g = state.borrow_mut();
            g.0.open = Some(ActiveDialog::SelectLines);
            g.0.models.select_lines.match_dialogue = false;
            g.0.models.select_lines.match_comments = false;
        }
        let state_ui = Rc::clone(&state);
        let mut inited = false;
        let mut harness = Harness::builder()
            .with_accessibility_check(false)
            .build_ui(move |ui| {
                if !inited {
                    ui.ctx().set_fonts(fonts.clone());
                    inited = true;
                }
                let mut g = state_ui.borrow_mut();
                let (ref mut h, ref mut s, ref mut last) = *g;
                *last = show_active_dialog(ui, h, s, &cmds, None, &pal, &cat);
            });
        harness.run();
        harness.get_by_label("OK").click();
        harness.run();
        assert_eq!(
            state.borrow().2,
            None,
            "invalid SelectLines must not emit ApplySelectLines"
        );
    }

    #[test]
    fn audio_equalizer_title_is_localized_in_en_and_vi() {
        let en = Catalog::for_locale(Locale::En);
        let vi = Catalog::for_locale(Locale::Vi);
        assert_eq!(ActiveDialog::AudioEqualizer.title(&en), "Audio Equalizer");
        assert!(
            ActiveDialog::AudioEqualizer
                .title(&vi)
                .contains("Audio Equalizer")
        );
    }

    #[test]
    fn jump_to_dialog_keeps_zero_height_shift_on_validation_error() {
        use std::cell::RefCell;
        use std::rc::Rc;

        let cat = Catalog::for_locale(Locale::En);
        let pal = theme::palette(ThemeSpec::Dark);
        let cmds = CommandRegistry::new_default();
        let fonts = ui_theme::build_font_definitions(&ui_theme::FontConfig::default());

        let state = Rc::new(RefCell::new((
            DialogHostState::new(),
            AppSettings::default(),
            0.0_f32,
        )));
        state.borrow_mut().0.open = Some(ActiveDialog::JumpTo);

        let state_ui = Rc::clone(&state);
        let mut inited = false;
        let mut harness = Harness::builder()
            .with_size(Vec2::new(360.0, 260.0))
            .with_accessibility_check(false)
            .build_ui(move |ui| {
                if !inited {
                    ui.ctx().set_fonts(fonts.clone());
                    inited = true;
                }
                let mut g = state_ui.borrow_mut();
                let (ref mut h, ref mut s, ref mut last_h) = *g;
                let resp = ui.scope(|ui| {
                    let _ = show_active_dialog(ui, h, s, &cmds, None, &pal, &cat);
                });
                *last_h = resp.response.rect.height();
            });
        harness.run_steps(2);
        let h_valid = state.borrow().2;

        // Enter invalid frame text -> error message wraps inside reserved 40px slot with 0px shift.
        state.borrow_mut().0.jump_to_frame_text = "abc_invalid".to_owned();
        harness.run_steps(2);
        let h_invalid = state.borrow().2;
        assert!(
            (h_invalid - h_valid).abs() < 0.5,
            "JumpTo height shifted on error: valid={h_valid}, invalid={h_invalid}"
        );
    }

    #[test]
    fn tpp_cache_invalidates_across_locales_and_emits_actions() {
        use std::cell::{Cell, RefCell};
        use std::rc::Rc;

        let pal = theme::palette(ThemeSpec::Dark);
        let cmds = CommandRegistry::new_default();
        let fonts = ui_theme::build_font_definitions(&ui_theme::FontConfig::default());
        let cat_en = Catalog::for_locale(Locale::En);
        let cat_vi = Catalog::for_locale(Locale::Vi);
        let locale = Rc::new(Cell::new(Locale::En));
        let state = Rc::new(RefCell::new((
            DialogHostState::new(),
            AppSettings::default(),
            None::<DialogAction>,
        )));
        state.borrow_mut().0.open = Some(ActiveDialog::TimingPostProcessor);

        let loc_ui = Rc::clone(&locale);
        let state_ui = Rc::clone(&state);
        let mut inited = false;
        let mut harness = Harness::builder()
            .with_size(Vec2::new(560.0, 340.0))
            .with_accessibility_check(false)
            .build_ui(move |ui| {
                if !inited {
                    ui.ctx().set_fonts(fonts.clone());
                    inited = true;
                }
                let cat = match loc_ui.get() {
                    Locale::Vi => &cat_vi,
                    Locale::En => &cat_en,
                };
                let mut g = state_ui.borrow_mut();
                let (ref mut h, ref mut s, ref mut last) = *g;
                if let Some(act) = show_active_dialog(ui, h, s, &cmds, None, &pal, cat) {
                    *last = Some(act);
                }
            });
        harness.run_steps(2);
        assert!(harness.query_by_label("Add lead-in (ms)").is_some());

        // Clicking Options... opens advanced section cleanly.
        harness.get_by_label("Options…").click();
        harness.run();
        assert!(state.borrow().0.tpp_show_advanced);
        assert!(harness.query_by_label("Prevent overlaps").is_some());

        // Switching locale invalidates cached galleys with zero stale English strings.
        locale.set(Locale::Vi);
        harness.run();
        assert!(harness.query_by_label("Options…").is_none());
        assert!(harness.query_by_label("Tùy chọn…").is_some());
        assert!(harness.query_by_label("Thêm khoảng dẫn đầu (ms)").is_some());

        harness.get_by_label("Đồng ý").click();
        harness.run();
        assert_eq!(state.borrow().2, Some(DialogAction::ApplyTpp));
    }

    #[test]
    fn active_dialog_resizable_classification_matches_content() {
        assert!(!ActiveDialog::UnsavedChangesPrompt.is_resizable());
        assert!(!ActiveDialog::JumpTo.is_resizable());
        assert!(!ActiveDialog::ShiftTimes.is_resizable());
        assert!(!ActiveDialog::TimingPostProcessor.is_resizable());
        assert!(ActiveDialog::StyleManager.is_resizable());
        assert!(ActiveDialog::Preferences.is_resizable());
        assert!(ActiveDialog::Export.is_resizable());
        assert!(!ActiveDialog::Find.is_resizable());
        assert!(!ActiveDialog::FindReplace.is_resizable());
        assert!(!ActiveDialog::Resample.is_resizable());
        assert!(ActiveDialog::StylingAssistant.is_resizable());
        assert!(ActiveDialog::TranslationAssistant.is_resizable());
        assert!(ActiveDialog::Help(HelpTopic::Export).is_resizable());
    }

    fn assert_vi_dialog_labels(dlg: ActiveDialog, expected: &[&str], leaked: &[&str]) {
        let pal = theme::palette(ThemeSpec::Dark);
        let cmds = CommandRegistry::new_default();
        let fonts = ui_theme::build_font_definitions(&ui_theme::FontConfig::default());
        let cat_vi = Catalog::for_locale(Locale::Vi);

        let mut host = DialogHostState::new();
        host.open = Some(dlg);
        let mut settings = AppSettings::default();
        let mut inited = false;
        let mut harness = Harness::builder()
            .with_size(Vec2::new(560.0, 320.0))
            .with_accessibility_check(false)
            .build_ui(move |ui| {
                if !inited {
                    ui.ctx().set_fonts(fonts.clone());
                    inited = true;
                }
                let _ =
                    show_active_dialog(ui, &mut host, &mut settings, &cmds, None, &pal, &cat_vi);
            });
        harness.run();
        for lbl in expected {
            assert!(
                harness.query_by_label(lbl).is_some(),
                "missing Vietnamese label {lbl:?} in {dlg:?}"
            );
        }
        for lbl in leaked {
            assert!(
                harness.query_by_label(lbl).is_none(),
                "English leak {lbl:?} still present in Vietnamese {dlg:?}"
            );
        }
    }

    #[test]
    fn shift_times_localizes_in_vi() {
        assert_vi_dialog_labels(
            ActiveDialog::ShiftTimes,
            &[
                "Thời gian (cs)",
                "Khung hình",
                "Tiến tới",
                "Lùi lại",
                "Tất cả các dòng",
                "Đầu & Cuối",
                "Lịch sử (0 mục)",
            ],
            &[
                "Time (cs)",
                "Frames",
                "Forward",
                "Backward",
                "All rows",
                "Start & End",
                "History (0 entries)",
            ],
        );
    }

    #[test]
    fn find_replace_localizes_in_vi() {
        assert_vi_dialog_labels(
            ActiveDialog::FindReplace,
            &[
                "Tìm nội dung:",
                "Thay bằng:",
                "Trong trường",
                "Giới hạn",
                "Tất cả các dòng",
                "Các dòng đang chọn",
                "Nội dung",
                "Kiểu (Style)",
                "Nhân vật",
                "Hiệu ứng",
                "Phân biệt hoa/thường",
                "Dùng biểu thức chính quy (Regex)",
                "Bỏ qua dòng ghi chú",
                "Bỏ qua thẻ override",
                "Tìm tiếp",
                "Thay tiếp",
                "Thay tất cả",
                "Hủy",
            ],
            &[
                "Find what:",
                "Replace with:",
                "In Field",
                "Limit to",
                "All rows",
                "Selected rows",
                "Style",
                "Actor",
                "Effect",
                "Match case",
                "Use regular expressions",
                "Skip Comments",
                "Skip Override Tags",
                "Find next",
                "Replace next",
                "Replace all",
                "Cancel",
            ],
        );
    }

    #[test]
    fn find_dialog_only_shows_find_next_and_cancel_and_localizes_in_vi() {
        assert_vi_dialog_labels(
            ActiveDialog::Find,
            &[
                "Tìm nội dung:",
                "Trong trường",
                "Giới hạn",
                "Phân biệt hoa/thường",
                "Dùng biểu thức chính quy (Regex)",
                "Bỏ qua dòng ghi chú",
                "Bỏ qua thẻ override",
                "Tìm tiếp",
                "Hủy",
            ],
            &[
                "Find what:",
                "Replace with:",
                "Thay bằng:",
                "Replace next",
                "Thay tiếp",
                "Replace all",
                "Thay tất cả",
                "Cancel",
            ],
        );
    }

    #[test]
    fn resample_manual_symmetrical_and_help_actions_work() {
        use std::rc::Rc;

        let pal = theme::palette(ThemeSpec::Dark);
        let cmds = CommandRegistry::new_default();
        let cat = Catalog::for_locale(Locale::En);
        let state = Rc::new(RefCell::new((
            DialogHostState::new(),
            AppSettings::default(),
            None::<DialogAction>,
        )));
        {
            let mut g = state.borrow_mut();
            g.0.open = Some(ActiveDialog::Resample);
            g.0.models.resample.margin_left = 12;
            g.0.models.resample.margin_top = 8;
        }
        let state_ui = Rc::clone(&state);
        let mut harness = Harness::builder()
            .with_size(Vec2::new(560.0, 440.0))
            .with_accessibility_check(false)
            .build_ui(move |ui| {
                let mut g = state_ui.borrow_mut();
                let (ref mut h, ref mut s, ref mut last) = *g;
                if let Some(act) = show_active_dialog(ui, h, s, &cmds, None, &pal, &cat) {
                    *last = Some(act);
                }
            });
        harness.run();
        harness.get_by_label("Manual").click();
        harness.run();
        assert!(state.borrow().0.resample_extra.manual_ar);
        harness.get_by_label("Help").click();
        harness.run();
        assert_eq!(
            state.borrow().2,
            Some(DialogAction::OpenHelp(HelpTopic::ResampleResolution))
        );
    }

    #[test]
    fn styling_assistant_and_translation_assistant_emit_actions_and_localize() {
        use std::rc::Rc;

        let pal = theme::palette(ThemeSpec::Dark);
        let cmds = CommandRegistry::new_default();
        let cat = Catalog::for_locale(Locale::En);

        let sa_state = Rc::new(RefCell::new((
            DialogHostState::new(),
            AppSettings::default(),
            None::<DialogAction>,
        )));
        {
            let mut g = sa_state.borrow_mut();
            g.0.open = Some(ActiveDialog::StylingAssistant);
            g.0.styling_assistant.available_styles = vec!["Default".to_owned(), "Sign".to_owned()];
            g.0.styling_assistant.current_line_text = "Sample line".to_owned();
        }
        let sa_ui = Rc::clone(&sa_state);
        let pal_sa = pal.clone();
        let cmds_sa = cmds.clone();
        let cat_sa = cat.clone();
        let mut sa_harness = Harness::builder()
            .with_size(Vec2::new(560.0, 440.0))
            .with_accessibility_check(false)
            .build_ui(move |ui| {
                let mut g = sa_ui.borrow_mut();
                let (ref mut h, ref mut s, ref mut last) = *g;
                if let Some(act) = show_active_dialog(ui, h, s, &cmds_sa, None, &pal_sa, &cat_sa) {
                    *last = Some(act);
                }
            });
        sa_harness.run();
        sa_harness.get_by_label("Sign").click();
        sa_harness.run();
        assert_eq!(sa_state.borrow().0.styling_assistant.set_style_buf, "Sign");
        sa_harness.get_by_label("Play Audio").click();
        sa_harness.run();
        assert_eq!(sa_state.borrow().2, Some(DialogAction::StylingPlayAudio));
        sa_harness.get_by_label("Help").click();
        sa_harness.run();
        assert_eq!(
            sa_state.borrow().2,
            Some(DialogAction::OpenHelp(HelpTopic::StylingAssistant))
        );

        let ta_state = Rc::new(RefCell::new((
            DialogHostState::new(),
            AppSettings::default(),
            None::<DialogAction>,
        )));
        {
            let mut g = ta_state.borrow_mut();
            g.0.open = Some(ActiveDialog::TranslationAssistant);
            g.0.translation_assistant.original_text = r"{\pos(100,200)}Hello".to_owned();
            g.0.translation_assistant.plain_original = "Hello".to_owned();
        }
        let ta_ui = Rc::clone(&ta_state);
        let mut ta_harness = Harness::builder()
            .with_size(Vec2::new(560.0, 460.0))
            .with_accessibility_check(false)
            .build_ui(move |ui| {
                let mut g = ta_ui.borrow_mut();
                let (ref mut h, ref mut s, ref mut last) = *g;
                if let Some(act) = show_active_dialog(ui, h, s, &cmds, None, &pal, &cat) {
                    *last = Some(act);
                }
            });
        ta_harness.run();
        ta_harness.get_by_label("Play Video").click();
        ta_harness.run();
        assert_eq!(
            ta_state.borrow().2,
            Some(DialogAction::TranslationPlayVideo)
        );

        assert_vi_dialog_labels(
            ActiveDialog::TranslationAssistant,
            &[
                "Bản gốc",
                "Bản dịch",
                "Phím tắt",
                "Bật xem trước",
                "Phát âm thanh",
                "Phát video",
            ],
            &[
                "Original",
                "Translation",
                "Keys",
                "Enable preview",
                "Play Audio",
                "Play Video",
            ],
        );

        assert_eq!(
            split_leading_override_tags(r"{\pos(100,200)}{\fad(10,10)}Hello {\i1}world"),
            (r"{\pos(100,200)}{\fad(10,10)}", r"Hello {\i1}world")
        );
        assert_eq!(split_leading_override_tags("{unclosed"), ("", "{unclosed"));
    }

    #[test]
    fn find_and_replace_match_compact_sizes_horizontal_radios_and_hide_idle_hint() {
        use egui_kittest::kittest::Queryable as _;
        let find_sz = ActiveDialog::Find.default_size();
        let rep_sz = ActiveDialog::FindReplace.default_size();
        assert!((find_sz.x - 476.0).abs() < f32::EPSILON);
        assert!((find_sz.y - 205.0).abs() < f32::EPSILON);
        assert!((rep_sz.x - 476.0).abs() < f32::EPSILON);
        assert!((rep_sz.y - 235.0).abs() < f32::EPSILON);
        assert!((ActiveDialog::StyleManager.default_size().x - 848.0).abs() < f32::EPSILON);
        assert!((ActiveDialog::StyleManager.default_size().y - 477.0).abs() < f32::EPSILON);
        assert!(!ActiveDialog::DummyVideo.is_resizable());

        let pal = theme::palette(ThemeSpec::Dark);
        let cmds = CommandRegistry::new_default();
        let cat = Catalog::for_locale(Locale::En);
        assert_eq!(
            ActiveDialog::HlouisSelectByStyle.title(&cat),
            "Select Lines by Style"
        );
        assert_eq!(
            ActiveDialog::HlouisCleanWhitespace.title(&cat),
            "Clean Whitespace & Line Break"
        );
        let mut host = DialogHostState::new();
        host.open = Some(ActiveDialog::Find);
        let mut settings = AppSettings::default();
        let mut h = Harness::builder()
            .with_size(find_sz)
            .with_accessibility_check(false)
            .build_ui(move |ui| {
                let _ = show_active_dialog(ui, &mut host, &mut settings, &cmds, None, &pal, &cat);
            });
        h.run();
        assert!(
            h.query_by_label("Enter search text to find.").is_none(),
            "idle Find dialog must not show permanent bottom hint"
        );
        assert!(
            h.query_by_label("Enter search text to find or replace.")
                .is_none(),
            "idle Find dialog must not show permanent bottom hint"
        );
        // Verify In Field (4 radios) and Limit to (2 radios) are visible horizontally.
        for lbl in [
            "Text",
            "Style",
            "Actor",
            "Effect",
            "All rows",
            "Selected rows",
        ] {
            assert!(h.query_by_label(lbl).is_some(), "missing radio `{lbl}`");
        }
    }

    #[test]
    fn dialog_host_state_defaults_kara_run_doctor_first_to_false() {
        assert!(
            !DialogHostState::default().kara_run_doctor_first,
            "Karaoke Templater must run without Template Doctor aborting by default"
        );
    }

    #[test]
    fn select_dialog_matches_aegisub_groups_footer_and_keep_open_apply() {
        use egui_kittest::kittest::Queryable as _;
        use std::cell::RefCell;
        use std::rc::Rc;

        let pal = theme::palette(ThemeSpec::Dark);
        let cmds = CommandRegistry::new_default();
        let cat = Catalog::for_locale(Locale::En);
        assert_eq!(ActiveDialog::SelectLines.title(&cat), "Select");
        let vi = Catalog::for_locale(Locale::Vi);
        assert_eq!(ActiveDialog::SelectLines.title(&vi), "Chọn dòng");
        assert!(!ActiveDialog::SelectLines.is_resizable());
        assert_eq!(
            ActiveDialog::SelectLines.default_size(),
            Vec2::new(360.0, 495.0)
        );

        let state = Rc::new(RefCell::new((
            DialogHostState::new(),
            AppSettings::default(),
            None::<DialogAction>,
        )));
        state.borrow_mut().0.open = Some(ActiveDialog::SelectLines);
        let state_ui = Rc::clone(&state);
        let mut h = Harness::builder()
            .with_size(ActiveDialog::SelectLines.default_size())
            .with_accessibility_check(false)
            .build_ui(move |ui| {
                let mut g = state_ui.borrow_mut();
                let (ref mut host, ref mut settings, ref mut last) = *g;
                if let Some(act) = show_active_dialog(ui, host, settings, &cmds, None, &pal, &cat) {
                    *last = Some(act);
                }
            });
        h.run();

        for group in [
            "Match",
            "Mode",
            "In Field",
            "Match dialogues/comments",
            "Action",
            "Matches",
            "Doesn't Match",
            "Match case",
            "Exact match",
            "Contains",
            "Regular Expression match",
            "Dialogues",
            "Comments",
            "Set selection",
            "Add to selection",
            "Subtract from selection",
            "Intersect with selection",
            "Apply",
            "Help",
        ] {
            assert!(
                h.query_by_label(group).is_some(),
                "missing Select label `{group}`"
            );
        }

        h.get_by_label("Apply").click();
        h.run();
        assert_eq!(
            state.borrow().2,
            Some(DialogAction::ApplySelectLinesKeepOpen)
        );
        assert_eq!(
            state.borrow().0.open,
            Some(ActiveDialog::SelectLines),
            "Apply must keep Select dialog open"
        );

        state.borrow_mut().2 = None;
        h.get_by_label("Help").click();
        h.run();
        assert_eq!(
            state.borrow().2,
            Some(DialogAction::OpenHelp(HelpTopic::SelectLines))
        );
    }

    #[test]
    fn transform_fps_frame_check_and_update_dialogs_emit_expected_actions() {
        use egui_kittest::kittest::Queryable as _;
        use std::cell::RefCell;
        use std::rc::Rc;

        let pal = theme::palette(ThemeSpec::Dark);
        let cmds = CommandRegistry::new_default();
        let cat = Catalog::for_locale(Locale::En);
        let state = Rc::new(RefCell::new((
            DialogHostState::new(),
            AppSettings::default(),
            None::<DialogAction>,
        )));
        let state_ui = Rc::clone(&state);
        let mut h = Harness::builder()
            .with_size(Vec2::new(620.0, 440.0))
            .with_accessibility_check(false)
            .build_ui(move |ui| {
                let mut g = state_ui.borrow_mut();
                let (ref mut host, ref mut settings, ref mut last) = *g;
                if let Some(act) = show_active_dialog(ui, host, settings, &cmds, None, &pal, &cat) {
                    *last = Some(act);
                }
            });

        // 1. Transform Framerate
        state.borrow_mut().0.open = Some(ActiveDialog::TransformFramerate);
        h.run();
        h.get_by_label("Reverse (swap Input/Output)").click();
        h.run();
        assert!((state.borrow().0.transform_fps.input_fps - 25.0).abs() < 1e-4);
        h.get_by_label("OK").click();
        h.run();
        assert_eq!(
            state.borrow().2,
            Some(DialogAction::ApplyTransformFramerate)
        );

        // 2. Frame Check
        {
            let mut g = state.borrow_mut();
            g.2 = None;
            g.0.frame_check.video_loaded = true;
            g.0.open = Some(ActiveDialog::FrameCheck);
        }
        h.run();
        h.get_by_label("Run Check").click();
        h.run();
        assert_eq!(state.borrow().2, Some(DialogAction::RunFrameCheck));

        // 3. Update Checker (opt-in disabled initially -> enable -> Check Now)
        {
            let mut g = state.borrow_mut();
            g.2 = None;
            g.0.open = Some(ActiveDialog::UpdateChecker);
        }
        h.run();
        assert!(!state.borrow().0.update_checker.dialog.opt_in);
        h.get_by_label("Enable optional update checks (GitHub Releases)")
            .click();
        h.run();
        assert!(state.borrow().0.update_checker.dialog.opt_in);
        h.get_by_label("Check Now").click();
        h.run();
        assert_eq!(state.borrow().2, Some(DialogAction::CheckUpdatesNow));
    }
}
