//! File menu state: 10-entry MRU Recent list, lazy modern icon atlas cache, video-subtitle
//! availability flag, Open Autosaved Subtitles dialog state, and New/Exit unsaved-changes prompt
//! routing.

use crate::AppShell;
use egui::{Rect, TextureHandle, TextureId, TextureOptions, Ui};
use recovery::{OpenAutosaveAction, OpenAutosaveDialogState, show_open_autosave_dialog};
use std::path::{Path, PathBuf};
use theme::Palette;
use ui_dialogs::{ActiveDialog, HelpTopic};
use ui_dialogs_extra::ExportDialogAction;
use ui_theme::icon_atlas::slot_uv;
use ui_theme::{FILE_MENU_ICON_COUNT, FileMenuIcon, build_file_menu_icon_atlas};

/// Owner-decided Recent menu cap (10 most recently opened subtitle files, newest first).
pub const MAX_RECENT_FILES: usize = 10;

/// Deferred File menu action waiting for the user's Save / Don't save / Cancel choice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnsavedPendingAction {
    NewSubtitles,
    Exit,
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
#[derive(Default)]
pub struct FileMenuState {
    /// Most recently opened subtitle files, newest first, capped at [`MAX_RECENT_FILES`] (10).
    pub recent_files: Vec<PathBuf>,
    /// Whether the currently loaded video container exposes at least one subtitle stream.
    pub video_has_subtitles: bool,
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
    /// Lazily built modern vector icon atlas (never built unless File menu is opened).
    icon_atlas: FileMenuIconAtlasCache,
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
    /// enabled as soon as anything changes.
    #[must_use]
    pub fn can_save_subtitles(&self) -> bool {
        self.doc.is_dirty()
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
        match cmd_id {
            "subtitle/new" => {
                if self.doc.is_dirty() && !self.settings.autosave.enabled {
                    self.file_menu.pending_unsaved_action =
                        Some(UnsavedPendingAction::NewSubtitles);
                    self.dialogs.open = Some(ActiveDialog::UnsavedChangesPrompt);
                } else {
                    self.pending_commands.push("subtitle/new".to_owned());
                }
                true
            }
            "app/exit" => {
                if self.doc.is_dirty() && !self.settings.autosave.enabled {
                    self.file_menu.pending_unsaved_action = Some(UnsavedPendingAction::Exit);
                    self.dialogs.open = Some(ActiveDialog::UnsavedChangesPrompt);
                } else {
                    self.pending_commands.push("app/exit".to_owned());
                }
                true
            }
            "subtitle/open/autosave" => {
                if let Some(dir) = self.file_menu.autosave_dir.clone() {
                    self.file_menu.open_autosave.open_for_dir(dir);
                }
                self.dialogs.open = Some(ActiveDialog::OpenAutosave);
                true
            }
            "subtitle/open/charset" | "app/new_window" => {
                self.pending_commands.push(cmd_id.to_owned());
                true
            }
            _ => false,
        }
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
                self.status_message = format!("Exported {lines} line(s) to {path_display}");
                self.dialogs.open = None;
            }
            ExportDialogAction::Help => {
                self.dialogs.open = Some(ActiveDialog::Help(HelpTopic::Properties));
            }
            ExportDialogAction::Close => self.dialogs.open = None,
        }
    }
}
