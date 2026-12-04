//! File menu state: 10-entry MRU Recent list, lazy modern icon atlas cache, video-subtitle
//! availability flag, Open Autosaved Subtitles dialog state, Unsaved-Changes prompt routing,
//! and File modal dialogs (Error loading file, `MicroDVD` FPS, Text Import Options, non-ASS Save As notice).

use crate::AppShell;
use egui::{Align2, Order, Rect, Stroke, TextureHandle, TextureId, TextureOptions, Ui, Vec2};
use recovery::{OpenAutosaveAction, OpenAutosaveDialogState, show_open_autosave_dialog};
use std::path::{Path, PathBuf};
const AEGISUB_FPS_CHOICES: [(&str, Option<f64>); 12] = [
    ("From video (VFR)", None),
    ("15", Some(15.0)),
    ("23.976", Some(24_000.0 / 1_001.0)),
    ("24", Some(24.0)),
    ("25", Some(25.0)),
    ("29.97", Some(30_000.0 / 1_001.0)),
    ("30", Some(30.0)),
    ("50", Some(50.0)),
    ("59.94", Some(60_000.0 / 1_001.0)),
    ("60", Some(60.0)),
    ("119.88", Some(120_000.0 / 1_001.0)),
    ("120", Some(120.0)),
];
use theme::Palette;
use ui_dialogs::{ActiveDialog, DialogAction, HelpTopic};
use ui_dialogs_extra::ExportDialogAction;
use ui_theme::icon_atlas::slot_uv;
use ui_theme::{FILE_MENU_ICON_COUNT, FileMenuIcon, build_file_menu_icon_atlas, rgba};

/// Owner-decided Recent menu cap (10 most recently opened subtitle files, newest first).
pub const MAX_RECENT_FILES: usize = 10;

/// Deferred File menu action waiting for the user's Save / Don't save / Cancel choice.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UnsavedPendingAction {
    NewSubtitles,
    OpenSubtitles,
    OpenCharset,
    OpenAutosaved,
    OpenFromVideo,
    OpenRecent(PathBuf),
    Exit,
}

/// File-menu-specific modal dialogs rendered by `ui-shell`.
#[derive(Debug, Clone, PartialEq)]
pub enum FileModal {
    ErrorLoading {
        title: String,
        message: String,
    },
    MicroDvdFps {
        path: PathBuf,
        encoding: Option<String>,
        is_save: bool,
        is_second: bool,
    },
    TxtImportOptions {
        path: PathBuf,
        encoding: Option<String>,
    },
    NonAssSaveNotice {
        dest: PathBuf,
        encoding: String,
        is_second: bool,
        microdvd_fps: Option<f64>,
    },
}

/// One pre-formatted row for the `File -> Recent >` submenu.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecentMenuEntry {
    pub label: String,
    pub path: PathBuf,
    pub exists: bool,
}

#[derive(Default)]
struct FileMenuIconAtlasCache {
    key: Option<(u64, usize)>,
    texture: Option<TextureHandle>,
}

impl FileMenuIconAtlasCache {
    fn ensure(&mut self, ui: &Ui, theme_rev: u64, pal: &Palette) -> TextureId {
        let ppp = ui.ctx().pixels_per_point();
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let slot_px = ((16.0 * ppp).round() as usize).clamp(16, 64);
        let key = (theme_rev, slot_px);
        if self.key != Some(key) || self.texture.is_none() {
            let img = build_file_menu_icon_atlas(slot_px, pal);
            let tex = ui
                .ctx()
                .load_texture("hlouis_file_menu_icons", img, TextureOptions::LINEAR);
            self.texture = Some(tex);
            self.key = Some(key);
        }
        self.texture
            .as_ref()
            .map_or(TextureId::default(), TextureHandle::id)
    }
}

/// Shell-side state for the Aegisub 3.5.1 + owner File menu rework.
#[allow(clippy::struct_excessive_bools)]
pub struct FileMenuState {
    /// Most recently opened subtitle files, newest first, capped at [`MAX_RECENT_FILES`] (10).
    pub recent_files: Vec<PathBuf>,
    /// Whether the currently loaded video container exposes at least one subtitle stream.
    pub video_has_subtitles: bool,
    /// Whether the editable second subtitle has unsaved changes (synced by `app-core`).
    pub second_sub_dirty: bool,
    /// Whether the non-ASS Save As loss notice is suppressed ("Do not show again").
    pub suppress_non_ass_save_notice: bool,
    /// Configured autosave directory for lazy `Open Autosaved Subtitles...` listing.
    pub autosave_dir: Option<PathBuf>,
    /// State for the Aegisub-style `Open autosave file` dialog.
    pub open_autosave: OpenAutosaveDialogState,
    /// Action awaiting the `Save / Don't save / Cancel` unsaved-changes prompt.
    pub pending_unsaved_action: Option<UnsavedPendingAction>,
    /// Recent file chosen from `File -> Recent >`, drained by the host (`app-core`).
    pub pending_recent_open: Option<PathBuf>,
    /// Autosave snapshot chosen from `Open Autosaved Subtitles...`, drained by the host.
    pub pending_autosave_open: Option<PathBuf>,
    /// Active file modal dialog (Error loading file, `MicroDVD` FPS, Text Import Options, non-ASS Save notice).
    pub modal: Option<FileModal>,
    /// Selected index into [`AEGISUB_FPS_CHOICES`] for the `MicroDVD` FPS prompt (defaults to `23.976`).
    pub microdvd_fps_index: usize,
    /// Confirmed `MicroDVD` open/save parameters drained by `app-core`.
    #[allow(clippy::type_complexity)]
    pub confirmed_microdvd: Option<(PathBuf, Option<String>, Option<f64>, bool, bool)>,
    /// Text import options state (`Actor separator`, `Comment starter`, `Include blank lines`).
    pub txt_actor_separator: String,
    pub txt_comment_starter: String,
    pub txt_include_blank_lines: bool,
    /// Confirmed Text import open parameters drained by `app-core`.
    pub confirmed_txt_import: Option<(PathBuf, Option<String>, String, String, bool)>,
    /// Checkbox state for "Do not show this notice again" in `NonAssSaveNotice`.
    pub non_ass_dont_show_again: bool,
    /// Confirmed non-ASS Save As parameters drained by `app-core`.
    pub confirmed_non_ass_save: Option<(PathBuf, String, bool, Option<f64>)>,
    /// Lazily built modern vector icon atlas (never built unless File menu is opened).
    icon_atlas: FileMenuIconAtlasCache,
}

impl Default for FileMenuState {
    fn default() -> Self {
        Self {
            recent_files: Vec::new(),
            video_has_subtitles: false,
            second_sub_dirty: false,
            suppress_non_ass_save_notice: false,
            autosave_dir: None,
            open_autosave: OpenAutosaveDialogState::default(),
            pending_unsaved_action: None,
            pending_recent_open: None,
            pending_autosave_open: None,
            modal: None,
            microdvd_fps_index: 2, // 23.976
            confirmed_microdvd: None,
            txt_actor_separator: ":".to_owned(),
            txt_comment_starter: "#".to_owned(),
            txt_include_blank_lines: false,
            confirmed_txt_import: None,
            non_ass_dont_show_again: false,
            confirmed_non_ass_save: None,
            icon_atlas: FileMenuIconAtlasCache::default(),
        }
    }
}

impl FileMenuState {
    /// Records `path` as the most recently opened subtitle file (deduplicated, newest first,
    /// capped at [`MAX_RECENT_FILES`] = 10).
    pub fn record_recent(&mut self, path: PathBuf) {
        self.recent_files.retain(|p| p != &path);
        self.recent_files.insert(0, path);
        self.recent_files.truncate(MAX_RECENT_FILES);
    }

    /// Removes `path` from the Recent list (e.g. when a missing file is clicked).
    pub fn remove_recent(&mut self, path: &Path) {
        self.recent_files.retain(|p| p.as_path() != path);
    }

    /// Builds up to [`MAX_RECENT_FILES`] Recent submenu entries with display labels and existence
    /// flags (newest first).
    #[must_use]
    pub fn build_recent_entries(&self) -> Vec<RecentMenuEntry> {
        let mut out = Vec::with_capacity(self.recent_files.len().min(MAX_RECENT_FILES));
        for (idx, path) in self.recent_files.iter().take(MAX_RECENT_FILES).enumerate() {
            let name = path
                .file_name()
                .and_then(|s| s.to_str())
                .map_or_else(|| path.to_string_lossy().into_owned(), str::to_owned);
            let num = idx + 1;
            out.push(RecentMenuEntry {
                label: format!("{num}. {name}"),
                path: path.clone(),
                exists: path.exists(),
            });
        }
        out
    }

    /// Lazily ensures the File menu icon atlas is uploaded for the active theme & DPI.
    pub(crate) fn ensure_icon_atlas(
        &mut self,
        ui: &Ui,
        theme_rev: u64,
        pal: &Palette,
    ) -> TextureId {
        self.icon_atlas.ensure(ui, theme_rev, pal)
    }

    /// Returns the atlas UV rect for `icon`.
    #[inline]
    #[must_use]
    pub(crate) fn icon_uv(icon: FileMenuIcon) -> Rect {
        slot_uv(icon as usize, FILE_MENU_ICON_COUNT)
    }
}

impl AppShell {
    /// Returns `true` when a video is currently attached to the shell.
    #[must_use]
    pub const fn has_loaded_video(&self) -> bool {
        self.loaded_video_frames > 0
    }

    /// Returns `true` when `File -> Save Subtitles` should be enabled.
    ///
    /// Greyed out for an Untitled document with no edits and for a saved document with no changes;
    /// enabled as soon as either the main document or the editable second subtitle has changes.
    #[must_use]
    pub fn can_save_subtitles(&self) -> bool {
        self.doc.is_dirty() || self.file_menu.second_sub_dirty
    }

    /// Returns `true` when `File -> Open Subtitles from Video` should be enabled.
    ///
    /// Enabled ONLY when a video is loaded AND it contains at least one subtitle stream.
    #[must_use]
    pub const fn can_open_subtitles_from_video(&self) -> bool {
        self.loaded_video_frames > 0 && self.file_menu.video_has_subtitles
    }

    /// Records `path` into the 10-entry MRU Recent menu (newest first).
    pub fn record_recent_file(&mut self, path: PathBuf) {
        self.file_menu.record_recent(path);
    }

    /// Loads all Aegisub 3.5.1 Script Properties fields (all 8 Script metadata fields, `PlayRes`,
    /// `LayoutRes`, YCbCr Matrix, Wrap Style, `ScaledBorderAndShadow`, and loaded video info) and
    /// opens the Properties dialog.
    pub(crate) fn open_properties_dialog(&mut self) {
        self.dialogs
            .properties_extra
            .load_from_script(&mut self.dialogs.models.properties, self.doc.script());
        let video_loaded = self.has_loaded_video();
        self.dialogs.properties_extra.video_loaded = video_loaded;
        if video_loaded {
            #[allow(clippy::cast_sign_loss)]
            let vw = if self.video_details.width > 0 {
                self.video_details.width
            } else {
                self.video.display.video_w.max(0.0).round() as u32
            };
            #[allow(clippy::cast_sign_loss)]
            let vh = if self.video_details.height > 0 {
                self.video_details.height
            } else {
                self.video.display.video_h.max(0.0).round() as u32
            };
            self.dialogs.properties_extra.video_width = vw;
            self.dialogs.properties_extra.video_height = vh;
            self.video_details
                .ycbcr_matrix
                .as_str()
                .clone_into(&mut self.dialogs.properties_extra.video_ycbcr_matrix);
            // Keep allocation reuse across dialog opens.
        } else {
            self.dialogs.properties_extra.video_width = 0;
            self.dialogs.properties_extra.video_height = 0;
            self.dialogs.properties_extra.video_ycbcr_matrix.clear();
        }
        self.dialogs.open = Some(ActiveDialog::Properties);
    }

    /// Synchronizes Untitled / script-folder state and opens the Fonts Collector dialog.
    pub(crate) fn open_fonts_collector_dialog(&mut self) {
        self.fonts_check.report = None;
        let is_untitled = self.doc.path().is_none();
        self.fonts_check.is_untitled = is_untitled;
        self.fonts_check.script_folder = self
            .doc
            .path()
            .and_then(|p| p.parent())
            .map(|d| d.to_string_lossy().into_owned());
        self.dialogs.open = Some(ActiveDialog::FontsCheck);
    }

    /// Handles File menu commands that manage shell-side prompts or dialogs, returning `true` if
    /// handled.
    pub(crate) fn try_handle_file_menu_command(&mut self, cmd_id: &str) -> bool {
        let any_dirty = self.doc.is_dirty() || self.file_menu.second_sub_dirty;
        match cmd_id {
            "subtitle/new" => {
                if any_dirty {
                    self.file_menu.pending_unsaved_action =
                        Some(UnsavedPendingAction::NewSubtitles);
                    self.dialogs.open = Some(ActiveDialog::UnsavedChangesPrompt);
                } else {
                    self.pending_commands.push("subtitle/new".to_owned());
                }
                true
            }
            "subtitle/open" => {
                if any_dirty {
                    self.file_menu.pending_unsaved_action =
                        Some(UnsavedPendingAction::OpenSubtitles);
                    self.dialogs.open = Some(ActiveDialog::UnsavedChangesPrompt);
                } else {
                    self.pending_commands.push("subtitle/open".to_owned());
                }
                true
            }
            "subtitle/open/charset" => {
                if any_dirty {
                    self.file_menu.pending_unsaved_action = Some(UnsavedPendingAction::OpenCharset);
                    self.dialogs.open = Some(ActiveDialog::UnsavedChangesPrompt);
                } else {
                    self.pending_commands
                        .push("subtitle/open/charset".to_owned());
                }
                true
            }
            "subtitle/open/autosave" => {
                if any_dirty {
                    self.file_menu.pending_unsaved_action =
                        Some(UnsavedPendingAction::OpenAutosaved);
                    self.dialogs.open = Some(ActiveDialog::UnsavedChangesPrompt);
                } else {
                    if let Some(dir) = self.file_menu.autosave_dir.clone() {
                        self.file_menu.open_autosave.open_for_dir(dir);
                    }
                    self.dialogs.open = Some(ActiveDialog::OpenAutosave);
                }
                true
            }
            "subtitle/open/video" => {
                if any_dirty {
                    self.file_menu.pending_unsaved_action =
                        Some(UnsavedPendingAction::OpenFromVideo);
                    self.dialogs.open = Some(ActiveDialog::UnsavedChangesPrompt);
                } else {
                    self.pending_commands.push("subtitle/open/video".to_owned());
                }
                true
            }
            "subtitle/open/recent" => {
                if any_dirty {
                    let path = self
                        .file_menu
                        .pending_recent_open
                        .take()
                        .unwrap_or_default();
                    self.file_menu.pending_unsaved_action =
                        Some(UnsavedPendingAction::OpenRecent(path));
                    self.dialogs.open = Some(ActiveDialog::UnsavedChangesPrompt);
                } else {
                    self.pending_commands
                        .push("subtitle/open/recent".to_owned());
                }
                true
            }
            "app/exit" => {
                let must_prompt = any_dirty
                    && (!self.settings.autosave.enabled
                        || !self.settings.general.save_on_close
                        || self.doc.path().is_none()
                        || self.file_menu.second_sub_dirty);
                if must_prompt {
                    self.file_menu.pending_unsaved_action = Some(UnsavedPendingAction::Exit);
                    self.dialogs.open = Some(ActiveDialog::UnsavedChangesPrompt);
                } else {
                    self.pending_commands.push("app/exit".to_owned());
                }
                true
            }
            "app/new_window" => {
                self.pending_commands.push(cmd_id.to_owned());
                true
            }
            _ => false,
        }
    }

    /// Renders `ActiveDialog::UnsavedChangesPrompt` with the active document's path/name.
    pub(crate) fn show_unsaved_prompt_in_shell(&mut self, ui: &mut Ui) -> Option<DialogAction> {
        let mut out = None;
        let file_label = self
            .doc
            .path()
            .and_then(|p| p.file_name())
            .and_then(|s| s.to_str())
            .unwrap_or(&self.script_name);
        let msg = self
            .catalog
            .get("dlg-unsaved-body")
            .unwrap_or("Do you want to save changes to \"{ $file }\" before continuing?")
            .replace("{ $file }", file_label);
        ui.label(msg);
        ui.add_space(8.0);
        ui.separator();
        ui.horizontal(|ui| {
            if ui
                .button(self.catalog.get("btn-save").unwrap_or("Save"))
                .clicked()
            {
                out = Some(DialogAction::UnsavedSave);
            }
            if ui
                .button(self.catalog.get("btn-dont-save").unwrap_or("Don't save"))
                .clicked()
            {
                out = Some(DialogAction::UnsavedDontSave);
            }
            if ui
                .button(self.catalog.get("btn-cancel").unwrap_or("Cancel"))
                .clicked()
            {
                out = Some(DialogAction::UnsavedCancel);
            }
        });
        out
    }

    /// Renders `ActiveDialog::OpenAutosave` and processes its action.
    pub(crate) fn show_open_autosave_in_shell(&mut self, ui: &mut Ui) -> OpenAutosaveAction {
        show_open_autosave_dialog(ui, &mut self.file_menu.open_autosave, &self.catalog)
    }

    /// Handles the outcome of `ActiveDialog::OpenAutosave`.
    pub(crate) fn handle_open_autosave_action(&mut self, act: OpenAutosaveAction) {
        match act {
            OpenAutosaveAction::None => {}
            OpenAutosaveAction::Open(path) => {
                self.file_menu.pending_autosave_open = Some(path);
                self.pending_commands
                    .push("file/open_autosave_selected".to_owned());
                self.dialogs.open = None;
            }
            OpenAutosaveAction::Cancel => {
                self.dialogs.open = None;
            }
        }
    }

    /// Handles the outcome of `ActiveDialog::Export`.
    pub(crate) fn handle_export_dialog_action(&mut self, act: ExportDialogAction) {
        match act {
            ExportDialogAction::None => {}
            ExportDialogAction::Exported {
                path_display,
                lines,
            } => {
                let lines_str = lines.to_string();
                let mut msg = String::new();
                if !self.catalog.format_into(
                    "status-exported-lines",
                    &[("lines", &lines_str), ("path", &path_display)],
                    &mut msg,
                ) {
                    msg = format!("Exported {lines} line(s) to {path_display}");
                }
                self.status_message = msg;
                self.dialogs.open = None;
            }
            ExportDialogAction::Help => {
                self.dialogs.open = Some(ActiveDialog::Help(HelpTopic::Export));
            }
            ExportDialogAction::Close => self.dialogs.open = None,
        }
    }

    /// Renders any active [`FileModal`] (Error loading file, `MicroDVD` FPS, Text Import Options,
    /// or non-ASS Save As notice) as a centered modal window.
    #[allow(clippy::too_many_lines)]
    pub(crate) fn show_file_modal_in_shell(&mut self, ui: &mut Ui, pal: &Palette) {
        let Some(modal) = self.file_menu.modal.clone() else {
            return;
        };
        let title = match &modal {
            FileModal::ErrorLoading { title, .. } => title.clone(),
            FileModal::MicroDvdFps { .. } => self
                .catalog
                .get("dlg-microdvd-fps-title")
                .unwrap_or("Choose MicroDVD Framerate")
                .to_owned(),
            FileModal::TxtImportOptions { .. } => self
                .catalog
                .get("dlg-txt-import-title")
                .unwrap_or("Text Import Options")
                .to_owned(),
            FileModal::NonAssSaveNotice { .. } => self
                .catalog
                .get("dlg-non-ass-save-title")
                .unwrap_or("Save as non-ASS format")
                .to_owned(),
        };
        let def_size = match &modal {
            FileModal::ErrorLoading { .. } => Vec2::new(420.0, 150.0),
            FileModal::MicroDvdFps { .. } => Vec2::new(340.0, 140.0),
            FileModal::TxtImportOptions { .. } => Vec2::new(360.0, 180.0),
            FileModal::NonAssSaveNotice { .. } => Vec2::new(440.0, 175.0),
        };
        let screen_center = ui.ctx().content_rect().center();
        let frame = egui::Frame::window(ui.style())
            .fill(rgba(pal.dialog_bg))
            .stroke(Stroke::new(1.0, rgba(pal.border)));
        let mut still_open = true;
        let mut close_modal = false;
        let popup_was_open = egui::Popup::is_any_open(ui.ctx());

        egui::Window::new(title)
            .id(ui.make_persistent_id("hlouis_file_modal_win"))
            .open(&mut still_open)
            .order(Order::Foreground)
            .frame(frame)
            .pivot(Align2::LEFT_TOP)
            .default_pos(screen_center - def_size * 0.5)
            .default_size(def_size)
            .collapsible(false)
            .resizable(false)
            .show(ui.ctx(), |ui| match &modal {
                FileModal::ErrorLoading { message, .. } => {
                    ui.label(message);
                    ui.add_space(10.0);
                    ui.separator();
                    ui.horizontal(|ui| {
                        let ok = ui.button(self.catalog.get("btn-ok").unwrap_or("OK"));
                        if ok.clicked()
                            || ui.input_mut(|i| {
                                i.consume_key(egui::Modifiers::NONE, egui::Key::Enter)
                                    || i.consume_key(egui::Modifiers::NONE, egui::Key::Escape)
                            })
                        {
                            close_modal = true;
                        }
                    });
                }
                FileModal::MicroDvdFps {
                    path,
                    encoding,
                    is_save,
                    is_second,
                } => {
                    ui.horizontal(|ui| {
                        ui.label(
                            self.catalog
                                .get("dlg-microdvd-fps-label")
                                .unwrap_or("Framerate (FPS):"),
                        );
                        let current_label = if self.file_menu.microdvd_fps_index == 0 {
                            self.catalog
                                .get("dlg-microdvd-fps-from-video")
                                .unwrap_or("From video (VFR)")
                        } else {
                            AEGISUB_FPS_CHOICES
                                .get(self.file_menu.microdvd_fps_index)
                                .map_or("23.976", |c| c.0)
                        };
                        egui::ComboBox::from_id_salt("microdvd_fps_combo")
                            .selected_text(current_label)
                            .show_ui(ui, |ui| {
                                for (idx, choice) in AEGISUB_FPS_CHOICES.iter().enumerate() {
                                    let lbl = if idx == 0 {
                                        self.catalog
                                            .get("dlg-microdvd-fps-from-video")
                                            .unwrap_or("From video (VFR)")
                                    } else {
                                        choice.0
                                    };
                                    ui.selectable_value(
                                        &mut self.file_menu.microdvd_fps_index,
                                        idx,
                                        lbl,
                                    );
                                }
                            });
                    });
                    ui.add_space(10.0);
                    ui.separator();
                    let popup_now = egui::Popup::is_any_open(ui.ctx());
                    let enter = !popup_was_open
                        && !popup_now
                        && ui.input_mut(|i| {
                            i.consume_key(egui::Modifiers::NONE, egui::Key::Enter)
                        });
                    let esc = !popup_was_open
                        && !popup_now
                        && ui.input_mut(|i| {
                            i.consume_key(egui::Modifiers::NONE, egui::Key::Escape)
                        });
                    ui.horizontal(|ui| {
                        if ui.button(self.catalog.get("btn-ok").unwrap_or("OK")).clicked() || enter
                        {
                            let fps = AEGISUB_FPS_CHOICES
                                .get(self.file_menu.microdvd_fps_index)
                                .and_then(|c| c.1);
                            self.file_menu.confirmed_microdvd =
                                Some((path.clone(), encoding.clone(), fps, *is_save, *is_second));
                            self.pending_commands
                                .push("file/microdvd_fps_confirmed".to_owned());
                            close_modal = true;
                        }
                        if ui
                            .button(self.catalog.get("btn-cancel").unwrap_or("Cancel"))
                            .clicked()
                            || esc
                        {
                            close_modal = true;
                        }
                    });
                }
                FileModal::TxtImportOptions { path, encoding } => {
                    egui::Grid::new("txt_import_grid")
                        .num_columns(2)
                        .spacing([8.0, 6.0])
                        .show(ui, |ui| {
                            ui.label(
                                self.catalog
                                    .get("dlg-txt-import-actor-sep")
                                    .unwrap_or("Actor separator:"),
                            );
                            ui.text_edit_singleline(&mut self.file_menu.txt_actor_separator);
                            ui.end_row();
                            ui.label(
                                self.catalog
                                    .get("dlg-txt-import-comment-starter")
                                    .unwrap_or("Comment starter:"),
                            );
                            ui.text_edit_singleline(&mut self.file_menu.txt_comment_starter);
                            ui.end_row();
                        });
                    ui.checkbox(
                        &mut self.file_menu.txt_include_blank_lines,
                        self.catalog
                            .get("dlg-txt-import-include-blank")
                            .unwrap_or("Include blank lines"),
                    );
                    ui.add_space(8.0);
                    ui.separator();
                    let enter = ui.input_mut(|i| {
                        i.consume_key(egui::Modifiers::NONE, egui::Key::Enter)
                    });
                    let esc = ui.input_mut(|i| {
                        i.consume_key(egui::Modifiers::NONE, egui::Key::Escape)
                    });
                    ui.horizontal(|ui| {
                        if ui.button(self.catalog.get("btn-ok").unwrap_or("OK")).clicked() || enter
                        {
                            self.file_menu.confirmed_txt_import = Some((
                                path.clone(),
                                encoding.clone(),
                                self.file_menu.txt_actor_separator.clone(),
                                self.file_menu.txt_comment_starter.clone(),
                                self.file_menu.txt_include_blank_lines,
                            ));
                            self.pending_commands
                                .push("file/txt_import_confirmed".to_owned());
                            close_modal = true;
                        }
                        if ui
                            .button(self.catalog.get("btn-cancel").unwrap_or("Cancel"))
                            .clicked()
                            || esc
                        {
                            close_modal = true;
                        }
                    });
                }
                FileModal::NonAssSaveNotice {
                    dest,
                    encoding,
                    is_second,
                    microdvd_fps,
                } => {
                    ui.label(self.catalog.get("dlg-non-ass-save-message").unwrap_or(
                        "Saving to this format may lose ASS styling, formatting, and script metadata. Your active document will stay as ASS in memory.",
                    ));
                    ui.add_space(6.0);
                    ui.checkbox(
                        &mut self.file_menu.non_ass_dont_show_again,
                        self.catalog
                            .get("dlg-non-ass-save-dont-show")
                            .unwrap_or("Do not show this notice again"),
                    );
                    ui.add_space(8.0);
                    ui.separator();
                    let enter = ui.input_mut(|i| {
                        i.consume_key(egui::Modifiers::NONE, egui::Key::Enter)
                    });
                    let esc = ui.input_mut(|i| {
                        i.consume_key(egui::Modifiers::NONE, egui::Key::Escape)
                    });
                    ui.horizontal(|ui| {
                        if ui
                            .button(self.catalog.get("btn-save").unwrap_or("Save"))
                            .clicked()
                            || enter
                        {
                            if self.file_menu.non_ass_dont_show_again {
                                self.file_menu.suppress_non_ass_save_notice = true;
                            }
                            self.file_menu.confirmed_non_ass_save = Some((
                                dest.clone(),
                                encoding.clone(),
                                *is_second,
                                *microdvd_fps,
                            ));
                            self.pending_commands
                                .push("file/non_ass_save_confirmed".to_owned());
                            close_modal = true;
                        }
                        if ui
                            .button(self.catalog.get("btn-cancel").unwrap_or("Cancel"))
                            .clicked()
                            || esc
                        {
                            close_modal = true;
                        }
                    });
                }
            });

        if !still_open || close_modal {
            self.file_menu.modal = None;
        }
    }
}
