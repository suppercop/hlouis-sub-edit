//! Top-level menu bar with cached locale labels and pre-shaped galleys to avoid per-frame
//! catalog lookups and text shaping.

use crate::file_menu_state::FileMenuState;
use crate::{AppShell, VideoSplit};
use egui::{Galley, Image, TextStyle, TextureId, Ui, Vec2, WidgetText};
use i18n_catalog::{Catalog, Locale};
use settings::ThemeMode;
use std::path::PathBuf;
use std::sync::Arc;
use theme::{BaseTheme, ThemeSpec};
use ui_theme::FileMenuIcon;

const MENU_KEYS: [(&str, &str); 9] = [
    ("menu-file", "File"),
    ("menu-edit", "Edit"),
    ("menu-subtitle", "Subtitle"),
    ("menu-timing", "Timing"),
    ("menu-video", "Video"),
    ("menu-audio", "Audio"),
    ("menu-automation", "Automation"),
    ("menu-view", "View"),
    ("menu-help", "Help"),
];

pub(crate) struct CachedMenuLabels {
    locale: Locale,
    labels: [String; 9],
    galley_epoch: ui_theme::GalleyEpoch,
    galley_key: Option<(Locale, u64, u32, u64)>,
    galleys: [Option<Arc<Galley>>; 9],
}

impl CachedMenuLabels {
    pub(crate) fn from_catalog(catalog: &Catalog) -> Self {
        Self {
            locale: catalog.locale(),
            labels: std::array::from_fn(|i| {
                let (key, fallback) = MENU_KEYS[i];
                catalog.get(key).unwrap_or(fallback).to_owned()
            }),
            galley_epoch: ui_theme::GalleyEpoch::default(),
            galley_key: None,
            galleys: std::array::from_fn(|_| None),
        }
    }

    pub(crate) fn sync(&mut self, catalog: &Catalog) {
        if self.locale != catalog.locale() {
            self.locale = catalog.locale();
            for (i, &(key, fallback)) in MENU_KEYS.iter().enumerate() {
                catalog
                    .get(key)
                    .unwrap_or(fallback)
                    .clone_into(&mut self.labels[i]);
            }
            self.galley_key = None;
        }
    }

    fn ensure_galleys(&mut self, ui: &Ui, theme_rev: u64) {
        let epoch = self.galley_epoch.sync(ui.ctx());
        let ppp_bits = ui.ctx().pixels_per_point().to_bits();
        let key = (self.locale, theme_rev, ppp_bits, epoch);
        if self.galley_key == Some(key) {
            return;
        }
        let font_id = TextStyle::Button.resolve(ui.style());
        let color = ui.visuals().widgets.inactive.text_color();
        ui.fonts_mut(|f| {
            for (i, lbl) in self.labels.iter().enumerate() {
                self.galleys[i] = Some(f.layout_no_wrap(lbl.clone(), font_id.clone(), color));
            }
        });
        self.galley_key = Some(key);
    }

    #[inline]
    fn title(&self, idx: usize) -> WidgetText {
        if let Some(ref g) = self.galleys[idx] {
            WidgetText::from(Arc::clone(g))
        } else {
            WidgetText::from(self.labels[idx].as_str())
        }
    }
}

fn file_menu_item(
    ui: &mut Ui,
    tex_id: TextureId,
    icon: FileMenuIcon,
    label: &str,
    shortcut: &str,
    enabled: bool,
) -> egui::Response {
    let img = Image::from_texture((tex_id, Vec2::splat(14.0))).uv(FileMenuState::icon_uv(icon));
    let mut btn = egui::Button::image_and_text(img, label);
    if !shortcut.is_empty() {
        btn = btn.shortcut_text(shortcut);
    }
    ui.add_enabled(enabled, btn)
}

impl AppShell {
    #[allow(clippy::too_many_lines)]
    pub(crate) fn show_menu_bar(&mut self, ui: &mut Ui, theme_rev: u64) {
        self.cached_menu_labels.sync(&self.catalog);
        self.cached_menu_labels.ensure_galleys(ui, theme_rev);

        // Match Aegisub 3.5.1 menu bar horizontal spacing between top-level menu titles.
        ui.spacing_mut().item_spacing.x = 10.0;
        ui.spacing_mut().button_padding = Vec2::new(6.0, 2.0);
        egui::MenuBar::new().ui(ui, |ui| {
            let mut cmd_to_run: Option<&'static str> = None;
            let mut recent_clicked: Option<(PathBuf, bool)> = None;

            ui.menu_button(self.cached_menu_labels.title(0), |ui| {
                ui.set_min_width(250.0);
                let pal = Arc::clone(&self.cached_palette);
                let tex_id = self.file_menu.ensure_icon_atlas(ui, theme_rev, &pal);
                let can_open_from_video = self.can_open_subtitles_from_video();
                let can_save = self.can_save_subtitles();

                // 1. New Subtitles [Ctrl+N]
                let lbl_new = self.catalog.get("menu-file-new").unwrap_or("New Subtitles");
                if file_menu_item(
                    ui,
                    tex_id,
                    FileMenuIcon::NewSubtitles,
                    lbl_new,
                    "Ctrl+N",
                    true,
                )
                .clicked()
                {
                    cmd_to_run = Some("subtitle/new");
                    ui.close();
                }

                // 2. Open Subtitles... [Ctrl+O]
                let lbl_open = self
                    .catalog
                    .get("menu-file-open")
                    .unwrap_or("Open Subtitles...");
                if file_menu_item(
                    ui,
                    tex_id,
                    FileMenuIcon::OpenSubtitles,
                    lbl_open,
                    "Ctrl+O",
                    true,
                )
                .clicked()
                {
                    cmd_to_run = Some("subtitle/open");
                    ui.close();
                }

                // 3. Open Subtitles with Charset... (+ [OWN] hover tooltip en + vi)
                let lbl_charset = self
                    .catalog
                    .get("menu-file-open-charset")
                    .unwrap_or("Open Subtitles with Charset...");
                let tip_charset = self
                    .catalog
                    .get("menu-file-open-charset-tooltip")
                    .unwrap_or(
                        "Use this when text looks broken or garbled after Open Subtitles \
                         because an older file is not Unicode or was detected wrongly; \
                         pick the right encoding here.",
                    );
                if file_menu_item(
                    ui,
                    tex_id,
                    FileMenuIcon::OpenWithCharset,
                    lbl_charset,
                    "",
                    true,
                )
                .on_hover_text(tip_charset)
                .clicked()
                {
                    cmd_to_run = Some("subtitle/open/charset");
                    ui.close();
                }

                // 4. Open Subtitles from Video (enabled ONLY when video is loaded AND has >= 1 sub stream)
                let lbl_from_video = self
                    .catalog
                    .get("menu-file-open-video")
                    .unwrap_or("Open Subtitles from Video");
                if file_menu_item(
                    ui,
                    tex_id,
                    FileMenuIcon::OpenFromVideo,
                    lbl_from_video,
                    "",
                    can_open_from_video,
                )
                .clicked()
                {
                    cmd_to_run = Some("subtitle/open/video");
                    ui.close();
                }

                // 5. Open Autosaved Subtitles...
                let lbl_autosave = self
                    .catalog
                    .get("menu-file-open-autosave")
                    .unwrap_or("Open Autosaved Subtitles...");
                if file_menu_item(
                    ui,
                    tex_id,
                    FileMenuIcon::OpenAutosaved,
                    lbl_autosave,
                    "",
                    true,
                )
                .clicked()
                {
                    cmd_to_run = Some("subtitle/open/autosave");
                    ui.close();
                }

                // 6. Save Subtitles [Ctrl+S] (greyed out when clean or Untitled with no edits)
                let lbl_save = self
                    .catalog
                    .get("menu-file-save")
                    .unwrap_or("Save Subtitles");
                if file_menu_item(
                    ui,
                    tex_id,
                    FileMenuIcon::SaveSubtitles,
                    lbl_save,
                    "Ctrl+S",
                    can_save,
                )
                .clicked()
                {
                    cmd_to_run = Some("subtitle/save");
                    ui.close();
                }

                // 7. Save Subtitles as... [Ctrl+Shift+S]
                let lbl_save_as = self
                    .catalog
                    .get("menu-file-save-as")
                    .unwrap_or("Save Subtitles as...");
                if file_menu_item(
                    ui,
                    tex_id,
                    FileMenuIcon::SaveSubtitlesAs,
                    lbl_save_as,
                    "Ctrl+Shift+S",
                    true,
                )
                .clicked()
                {
                    cmd_to_run = Some("subtitle/save/as");
                    ui.close();
                }

                // 7b. Auto-Save toggle (moved out of Subtitle Edit Box row 3)
                let auto_save_lbl = self
                    .catalog
                    .get("menu-file-auto-save")
                    .unwrap_or("Auto-Save");
                let auto_save_tip = self
                    .catalog
                    .get("menu-file-auto-save-tooltip")
                    .unwrap_or(
                        "Automatically save modified files when closing and mark changes for auto-save.",
                    );
                if ui
                    .checkbox(&mut self.editbox.auto_save, auto_save_lbl)
                    .on_hover_text(auto_save_tip)
                    .changed()
                {
                    self.settings.general.save_on_close = self.editbox.auto_save;
                    ui.close();
                }

                // 8. Export Subtitles...
                let lbl_export = self
                    .catalog
                    .get("menu-file-export")
                    .unwrap_or("Export Subtitles...");
                if file_menu_item(
                    ui,
                    tex_id,
                    FileMenuIcon::ExportSubtitles,
                    lbl_export,
                    "",
                    true,
                )
                .clicked()
                {
                    cmd_to_run = Some("subtitle/export");
                    ui.close();
                }

                // 9. Recent > (10 most recently opened subtitle files, newest first)
                let lbl_recent = self.catalog.get("menu-file-recent").unwrap_or("Recent");
                ui.menu_button(lbl_recent, |ui| {
                    let entries = self.file_menu.build_recent_entries();
                    if entries.is_empty() {
                        let empty_lbl = self
                            .catalog
                            .get("menu-file-recent-empty")
                            .unwrap_or("(No recent files)");
                        ui.add_enabled(false, egui::Button::new(empty_lbl));
                    } else {
                        for entry in entries {
                            let text = if entry.exists {
                                egui::RichText::new(&entry.label)
                            } else {
                                egui::RichText::new(&entry.label)
                                    .color(ui.visuals().weak_text_color())
                            };
                            if ui
                                .button(text)
                                .on_hover_text(entry.path.to_string_lossy().as_ref())
                                .clicked()
                            {
                                recent_clicked = Some((entry.path, entry.exists));
                                ui.close();
                            }
                        }
                    }
                });

                ui.separator();

                // 10. Properties...
                let lbl_props = self
                    .catalog
                    .get("menu-file-properties")
                    .unwrap_or("Properties...");
                if file_menu_item(ui, tex_id, FileMenuIcon::Properties, lbl_props, "", true)
                    .clicked()
                {
                    cmd_to_run = Some("subtitle/properties");
                    ui.close();
                }

                // 11. Attachments...
                let lbl_att = self
                    .catalog
                    .get("menu-file-attachments")
                    .unwrap_or("Attachments...");
                if file_menu_item(ui, tex_id, FileMenuIcon::Attachments, lbl_att, "", true)
                    .clicked()
                {
                    cmd_to_run = Some("subtitle/attachment");
                    ui.close();
                }

                // 12. Fonts Collector...
                let lbl_fonts = self
                    .catalog
                    .get("menu-file-fonts-collector")
                    .unwrap_or("Fonts Collector...");
                if file_menu_item(
                    ui,
                    tex_id,
                    FileMenuIcon::FontsCollector,
                    lbl_fonts,
                    "",
                    true,
                )
                .clicked()
                {
                    cmd_to_run = Some("tool/fonts_collector");
                    ui.close();
                }

                ui.separator();

                // 13. New Window
                let lbl_new_win = self
                    .catalog
                    .get("menu-file-new-window")
                    .unwrap_or("New Window");
                if file_menu_item(ui, tex_id, FileMenuIcon::NewWindow, lbl_new_win, "", true)
                    .clicked()
                {
                    cmd_to_run = Some("app/new_window");
                    ui.close();
                }

                // 14. Exit [Ctrl+Q]
                let lbl_exit = self.catalog.get("menu-file-exit").unwrap_or("Exit");
                if file_menu_item(ui, tex_id, FileMenuIcon::Exit, lbl_exit, "Ctrl+Q", true)
                    .clicked()
                {
                    cmd_to_run = Some("app/exit");
                    ui.close();
                }
            });
            ui.menu_button(self.cached_menu_labels.title(1), |ui| {
                if ui
                    .button(self.catalog.get("menu-edit-undo").unwrap_or("Undo"))
                    .clicked()
                {
                    cmd_to_run = Some("edit/undo");
                    ui.close();
                }
                if ui
                    .button(self.catalog.get("menu-edit-redo").unwrap_or("Redo"))
                    .clicked()
                {
                    cmd_to_run = Some("edit/redo");
                    ui.close();
                }
                ui.separator();
                if ui
                    .button(
                        self.catalog
                            .get("menu-edit-paste-over")
                            .unwrap_or("Paste Lines Over..."),
                    )
                    .clicked()
                {
                    cmd_to_run = Some("edit/line/paste/over");
                    ui.close();
                }
                ui.menu_button(
                    self.catalog
                        .get("menu-edit-join-lines")
                        .unwrap_or("Join Lines"),
                    |ui| {
                        if ui
                            .button(
                                self.catalog
                                    .get("menu-edit-join-concat")
                                    .unwrap_or("Concatenate"),
                            )
                            .clicked()
                        {
                            cmd_to_run = Some("edit/line/join/concatenate");
                            ui.close();
                        }
                        if ui
                            .button(
                                self.catalog
                                    .get("menu-edit-join-keep-first")
                                    .unwrap_or("Keep First"),
                            )
                            .clicked()
                        {
                            cmd_to_run = Some("edit/line/join/keep_first");
                            ui.close();
                        }
                        if ui
                            .button(
                                self.catalog
                                    .get("menu-edit-join-karaoke")
                                    .unwrap_or("As Karaoke"),
                            )
                            .clicked()
                        {
                            cmd_to_run = Some("edit/line/join/as_karaoke");
                            ui.close();
                        }
                    },
                );
                ui.menu_button(
                    self.catalog
                        .get("menu-edit-split-line")
                        .unwrap_or("Split Line"),
                    |ui| {
                        if ui
                            .button(
                                self.catalog
                                    .get("menu-edit-split-cursor")
                                    .unwrap_or("At Cursor (Estimate Times)"),
                            )
                            .clicked()
                        {
                            cmd_to_run = Some("edit/line/split/estimate");
                            ui.close();
                        }
                        if ui
                            .button(
                                self.catalog
                                    .get("menu-edit-split-newline")
                                    .unwrap_or("By \\N Line Break"),
                            )
                            .clicked()
                        {
                            cmd_to_run = Some("edit/line/split/by_newline");
                            ui.close();
                        }
                        if ui
                            .button(
                                self.catalog
                                    .get("menu-edit-split-karaoke")
                                    .unwrap_or("By Karaoke"),
                            )
                            .clicked()
                        {
                            cmd_to_run = Some("edit/line/split/by_karaoke");
                            ui.close();
                        }
                    },
                );
                ui.separator();
                if ui
                    .button(
                        self.catalog
                            .get("menu-edit-find-replace")
                            .unwrap_or("Find and Replace..."),
                    )
                    .clicked()
                {
                    cmd_to_run = Some("edit/find_replace");
                    ui.close();
                }
                ui.separator();
                ui.checkbox(
                    &mut self.settings.spellcheck.enabled,
                    self.catalog
                        .get("menu-edit-spellcheck")
                        .unwrap_or("Spell Check"),
                );
                if ui
                    .button(
                        self.catalog
                            .get("menu-edit-normalize-tones")
                            .unwrap_or("Normalize tone marks"),
                    )
                    .clicked()
                {
                    cmd_to_run = Some("edit/normalize_tone_marks");
                    ui.close();
                }
                if ui
                    .button(
                        self.catalog
                            .get("menu-edit-normalize-tones-sel")
                            .unwrap_or("Normalize tone marks (selected lines)"),
                    )
                    .clicked()
                {
                    cmd_to_run = Some("edit/normalize_tone_marks_selection");
                    ui.close();
                }
            });
            ui.menu_button(self.cached_menu_labels.title(2), |ui| {
                if ui
                    .button(
                        self.catalog
                            .get("menu-sub-styles-manager")
                            .unwrap_or("Styles Manager..."),
                    )
                    .clicked()
                {
                    cmd_to_run = Some("tool/styles_manager");
                    ui.close();
                }
                if ui
                    .button(
                        self.catalog
                            .get("menu-sub-style-editor")
                            .unwrap_or("Style Editor..."),
                    )
                    .clicked()
                {
                    cmd_to_run = Some("tool/style_editor");
                    ui.close();
                }
                if ui
                    .button(
                        self.catalog
                            .get("menu-sub-resample")
                            .unwrap_or("Resample Resolution..."),
                    )
                    .clicked()
                {
                    cmd_to_run = Some("tool/resample");
                    ui.close();
                }
                if ui
                    .button(
                        self.catalog
                            .get("menu-sub-select-lines")
                            .unwrap_or("Select Lines..."),
                    )
                    .clicked()
                {
                    cmd_to_run = Some("tool/line/select");
                    ui.close();
                }
                if ui
                    .button(
                        self.catalog
                            .get("menu-sub-sort-lines")
                            .unwrap_or("Sort Lines..."),
                    )
                    .clicked()
                {
                    cmd_to_run = Some("subtitle/sort/dialog");
                    ui.close();
                }
                if ui
                    .button(
                        self.catalog
                            .get("menu-sub-fonts-check")
                            .unwrap_or("Fonts Check..."),
                    )
                    .clicked()
                {
                    cmd_to_run = Some("tool/fonts_collector");
                    ui.close();
                }
                ui.separator();
                ui.menu_button("HLouis", |ui| {
                    if ui
                        .button(
                            self.catalog
                                .get("menu-sub-hlouis-select-quick")
                                .unwrap_or("Select Lines by Style (Quick)"),
                        )
                        .clicked()
                    {
                        cmd_to_run = Some("hlouis/select_by_style");
                        ui.close();
                    }
                    if ui
                        .button(
                            self.catalog
                                .get("menu-sub-hlouis-select-dlg")
                                .unwrap_or("Select Lines by Style..."),
                        )
                        .clicked()
                    {
                        cmd_to_run = Some("hlouis/select_by_style_dialog");
                        ui.close();
                    }
                    if ui
                        .button(
                            self.catalog
                                .get("menu-sub-hlouis-clean")
                                .unwrap_or("Clean Whitespace & Line Breaks..."),
                        )
                        .clicked()
                    {
                        cmd_to_run = Some("hlouis/clean_whitespace");
                        ui.close();
                    }
                });
                ui.separator();
                ui.menu_button(
                    self.catalog
                        .get("menu-sub-second")
                        .unwrap_or("Second subtitle"),
                    |ui| {
                        if ui
                            .button(
                                self.catalog
                                    .get("menu-sub-second-open")
                                    .unwrap_or("Open..."),
                            )
                            .clicked()
                        {
                            cmd_to_run = Some("subtitle/second/open");
                            ui.close();
                        }
                        if ui
                            .button(
                                self.catalog
                                    .get("menu-sub-second-open-mkv")
                                    .unwrap_or("Open from Video (MKV)..."),
                            )
                            .clicked()
                        {
                            cmd_to_run = Some("subtitle/second/open_video");
                            ui.close();
                        }
                        ui.menu_button(
                            self.catalog.get("menu-sub-second-mode").unwrap_or("Mode"),
                            |ui| {
                                if ui
                                    .selectable_label(
                                        !self.second_sub_ui.editable,
                                        self.catalog
                                            .get("menu-sub-second-ref")
                                            .unwrap_or("Reference only"),
                                    )
                                    .clicked()
                                {
                                    cmd_to_run = Some("subtitle/second/mode_reference");
                                    ui.close();
                                }
                                if ui
                                    .selectable_label(
                                        self.second_sub_ui.editable,
                                        self.catalog
                                            .get("menu-sub-second-edit")
                                            .unwrap_or("Editable"),
                                    )
                                    .clicked()
                                {
                                    cmd_to_run = Some("subtitle/second/mode_editable");
                                    ui.close();
                                }
                            },
                        );
                        if ui
                            .add_enabled(
                                self.second_sub_ui.open && self.second_sub_ui.editable,
                                egui::Button::new(
                                    self.catalog
                                        .get("menu-sub-second-save")
                                        .unwrap_or("Save second subtitle"),
                                ),
                            )
                            .clicked()
                        {
                            cmd_to_run = Some("subtitle/second/save");
                            ui.close();
                        }
                        if ui
                            .add_enabled(
                                self.second_sub_ui.open,
                                egui::Button::new(self.catalog.get("btn-close").unwrap_or("Close")),
                            )
                            .clicked()
                        {
                            cmd_to_run = Some("subtitle/second/close");
                            ui.close();
                        }
                    },
                );
            });
            ui.menu_button(self.cached_menu_labels.title(3), |ui| {
                if ui
                    .button(
                        self.catalog
                            .get("menu-time-shift")
                            .unwrap_or("Shift Times..."),
                    )
                    .clicked()
                {
                    cmd_to_run = Some("time/shift");
                    ui.close();
                }
                if ui
                    .button(
                        self.catalog
                            .get("menu-time-tpp")
                            .unwrap_or("Timing Post-Processor..."),
                    )
                    .clicked()
                {
                    cmd_to_run = Some("tool/timing_processor");
                    ui.close();
                }
                ui.separator();
                if ui
                    .button(
                        self.catalog
                            .get("menu-time-jump-speech")
                            .unwrap_or("Jump to Next Speech"),
                    )
                    .clicked()
                {
                    cmd_to_run = Some("timing/jump_to_next_speech");
                    ui.close();
                }
            });
            ui.menu_button(self.cached_menu_labels.title(4), |ui| {
                if ui
                    .button(self.catalog.get("menu-vid-open").unwrap_or("Open Video..."))
                    .clicked()
                {
                    cmd_to_run = Some("video/open");
                    ui.close();
                }
                if ui
                    .button(self.catalog.get("menu-vid-close").unwrap_or("Close Video"))
                    .clicked()
                {
                    cmd_to_run = Some("video/close");
                    ui.close();
                }
                ui.separator();
                if ui
                    .button(self.catalog.get("menu-vid-jump").unwrap_or("Jump To..."))
                    .clicked()
                {
                    cmd_to_run = Some("video/jump");
                    ui.close();
                }
                if ui
                    .button(
                        self.catalog
                            .get("menu-vid-details")
                            .unwrap_or("Video Details..."),
                    )
                    .clicked()
                {
                    cmd_to_run = Some("video/details");
                    ui.close();
                }
                if ui
                    .button(
                        self.catalog
                            .get("menu-vid-ycbcr")
                            .unwrap_or("Check YCbCr Matrix..."),
                    )
                    .clicked()
                {
                    cmd_to_run = Some("video/ycbcr_check");
                    ui.close();
                }
                let detach_lbl = if self.layout_state.detached_video.detached {
                    self.catalog
                        .get("menu-vid-reattach")
                        .unwrap_or("Re-attach Video")
                } else {
                    self.catalog
                        .get("menu-vid-detach")
                        .unwrap_or("Detach Video")
                };
                if ui.button(detach_lbl).clicked() {
                    cmd_to_run = Some("video/detach");
                    ui.close();
                }
                ui.separator();
                if ui
                    .button(
                        self.catalog
                            .get("menu-vid-kf-open")
                            .unwrap_or("Open Keyframes..."),
                    )
                    .clicked()
                {
                    cmd_to_run = Some("video/keyframes/open");
                    ui.close();
                }
                if ui
                    .add_enabled(
                        !self.loaded_keyframes.is_empty(),
                        egui::Button::new(
                            self.catalog
                                .get("menu-vid-kf-save")
                                .unwrap_or("Save Keyframes..."),
                        ),
                    )
                    .clicked()
                {
                    cmd_to_run = Some("video/keyframes/save");
                    ui.close();
                }
                if ui
                    .add_enabled(
                        !self.loaded_keyframes.is_empty() || self.keyframes_path.is_some(),
                        egui::Button::new(
                            self.catalog
                                .get("menu-vid-kf-close")
                                .unwrap_or("Close Keyframes"),
                        ),
                    )
                    .clicked()
                {
                    cmd_to_run = Some("video/keyframes/close");
                    ui.close();
                }
                ui.separator();
                if ui
                    .button(
                        self.catalog
                            .get("menu-vid-tc-open")
                            .unwrap_or("Open Timecodes..."),
                    )
                    .clicked()
                {
                    cmd_to_run = Some("video/timecodes/open");
                    ui.close();
                }
                if ui
                    .button(
                        self.catalog
                            .get("menu-vid-tc-save")
                            .unwrap_or("Save Timecodes..."),
                    )
                    .clicked()
                {
                    cmd_to_run = Some("video/timecodes/save");
                    ui.close();
                }
                if ui
                    .button(
                        self.catalog
                            .get("menu-vid-tc-close")
                            .unwrap_or("Close Timecodes"),
                    )
                    .clicked()
                {
                    cmd_to_run = Some("video/timecodes/close");
                    ui.close();
                }
                ui.separator();
                if ui
                    .button(self.catalog.get("menu-vid-zoom-fit").unwrap_or("Zoom Fit"))
                    .clicked()
                {
                    self.video.zoom_mode = ui_video::ZoomMode::Fit;
                    self.video_split = VideoSplit::Auto;
                    ui.close();
                }
                let zoom_pfx = self.catalog.get("menu-vid-zoom-prefix").unwrap_or("Zoom");
                for (tenths, label) in [
                    (250u16, "25%"),
                    (375, "37.5%"),
                    (500, "50%"),
                    (750, "75%"),
                    (1000, "100%"),
                    (1500, "150%"),
                    (2000, "200%"),
                ] {
                    if ui.button(format!("{zoom_pfx} {label}")).clicked() {
                        self.video.zoom_tenths = tenths;
                        self.video.zoom_mode = ui_video::ZoomMode::Fixed;
                        self.video_split = VideoSplit::Auto;
                        ui.close();
                    }
                }
                ui.separator();
                let mut sd_enabled = self.settings.video.scene_detection;
                if ui
                    .checkbox(
                        &mut sd_enabled,
                        self.catalog
                            .get("menu-vid-scene-detect")
                            .unwrap_or("Background Scene Detection"),
                    )
                    .changed()
                {
                    cmd_to_run = Some("video/scene_detection/toggle");
                    ui.close();
                }
                if ui
                    .button(
                        self.catalog
                            .get("menu-vid-align")
                            .unwrap_or("Align Subtitle to Video"),
                    )
                    .clicked()
                {
                    cmd_to_run = Some("video/align");
                    ui.close();
                }
            });
            ui.menu_button(self.cached_menu_labels.title(5), |ui| {
                if ui
                    .button(self.catalog.get("menu-aud-open").unwrap_or("Open Audio..."))
                    .clicked()
                {
                    cmd_to_run = Some("audio/open");
                    ui.close();
                }
                if ui
                    .button(self.catalog.get("menu-aud-close").unwrap_or("Close Audio"))
                    .clicked()
                {
                    cmd_to_run = Some("audio/close");
                    ui.close();
                }
                ui.separator();
                if ui
                    .button(
                        self.catalog
                            .get("menu-aud-waveform")
                            .unwrap_or("Waveform Mode"),
                    )
                    .clicked()
                {
                    self.audio.spectrum_mode = false;
                    ui.close();
                }
                if ui
                    .button(
                        self.catalog
                            .get("menu-aud-spectrum")
                            .unwrap_or("Spectrum Mode"),
                    )
                    .clicked()
                {
                    self.audio.spectrum_mode = true;
                    ui.close();
                }
                ui.separator();
                if ui
                    .button(
                        self.catalog
                            .get("menu-aud-karaoke")
                            .unwrap_or("Toggle Karaoke Mode"),
                    )
                    .clicked()
                {
                    self.audio.karaoke_mode = !self.audio.karaoke_mode;
                    ui.close();
                }
                ui.separator();
                ui.menu_button(
                    self.catalog
                        .get("menu-playback-speed")
                        .unwrap_or("Playback Speed"),
                    |ui| {
                        if ui
                            .button(
                                self.catalog
                                    .get("menu-playback-speed-up")
                                    .unwrap_or("Speed Up"),
                            )
                            .clicked()
                        {
                            cmd_to_run = Some("playback/speed_up");
                            ui.close();
                        }
                        if ui
                            .button(
                                self.catalog
                                    .get("menu-playback-speed-down")
                                    .unwrap_or("Speed Down"),
                            )
                            .clicked()
                        {
                            cmd_to_run = Some("playback/speed_down");
                            ui.close();
                        }
                        if ui
                            .button(
                                self.catalog
                                    .get("menu-playback-speed-reset")
                                    .unwrap_or("Reset Speed (1.0x)"),
                            )
                            .clicked()
                        {
                            cmd_to_run = Some("playback/speed_reset");
                            ui.close();
                        }
                    },
                );
                if ui
                    .button(
                        self.catalog
                            .get("menu-audio-equalizer")
                            .unwrap_or("Audio Equalizer..."),
                    )
                    .clicked()
                {
                    cmd_to_run = Some("audio/equalizer");
                    ui.close();
                }
            });
            ui.menu_button(self.cached_menu_labels.title(6), |ui| {
                if ui
                    .button(
                        self.catalog
                            .get("menu-auto-kara-templater")
                            .unwrap_or("Apply Karaoke Template..."),
                    )
                    .clicked()
                {
                    cmd_to_run = Some("automation/kara_templater");
                    ui.close();
                }
                if ui
                    .button(
                        self.catalog
                            .get("menu-auto-doctor")
                            .unwrap_or("Template Doctor..."),
                    )
                    .clicked()
                {
                    cmd_to_run = Some("automation/template_doctor");
                    ui.close();
                }
            });
            let mut next_theme: Option<ThemeSpec> = None;
            let mut next_locale: Option<Locale> = None;
            ui.menu_button(self.cached_menu_labels.title(7), |ui| {
                if ui
                    .button(self.catalog.get("menu-view-full").unwrap_or("Full View"))
                    .clicked()
                {
                    cmd_to_run = Some("app/display/full");
                    ui.close();
                }
                if ui
                    .button(
                        self.catalog
                            .get("menu-view-standard")
                            .unwrap_or("Video & Subs"),
                    )
                    .clicked()
                {
                    cmd_to_run = Some("app/display/standard");
                    ui.close();
                }
                if ui
                    .button(
                        self.catalog
                            .get("menu-view-audio-subs")
                            .unwrap_or("Audio & Subs"),
                    )
                    .clicked()
                {
                    cmd_to_run = Some("app/display/audio_subs");
                    ui.close();
                }
                if ui
                    .button(self.catalog.get("menu-view-subs").unwrap_or("Subs Only"))
                    .clicked()
                {
                    cmd_to_run = Some("app/display/subs");
                    ui.close();
                }
                ui.separator();
                let cur_filter = self.grid.model.line_filter();
                let filter_menu_lbl = self
                    .catalog
                    .get("menu-view-line-filter")
                    .unwrap_or("Line Filter");
                ui.menu_button(filter_menu_lbl, |ui| {
                    let all_lbl = self
                        .catalog
                        .get("menu-view-line-filter-all")
                        .unwrap_or("All Lines");
                    if ui
                        .selectable_label(cur_filter == ui_grid::LineFilter::All, all_lbl)
                        .clicked()
                    {
                        cmd_to_run = Some("view/filter/all");
                        ui.close();
                    }
                    let dlg_lbl = self
                        .catalog
                        .get("menu-view-line-filter-dialogue")
                        .unwrap_or("Dialogue Only");
                    if ui
                        .selectable_label(cur_filter == ui_grid::LineFilter::Dialogue, dlg_lbl)
                        .clicked()
                    {
                        cmd_to_run = Some("view/filter/dialogue");
                        ui.close();
                    }
                    let kara_lbl = self
                        .catalog
                        .get("menu-view-line-filter-karaoke")
                        .unwrap_or("Karaoke Only");
                    if ui
                        .selectable_label(cur_filter == ui_grid::LineFilter::Karaoke, kara_lbl)
                        .clicked()
                    {
                        cmd_to_run = Some("view/filter/karaoke");
                        ui.close();
                    }
                });
                ui.menu_button(
                    self.catalog
                        .get("menu-view-layout-presets")
                        .unwrap_or("Layout Presets"),
                    |ui| {
                        let names: Vec<(String, bool)> = self
                            .layout_presets
                            .presets
                            .iter()
                            .map(|p| (p.name.clone(), p.builtin))
                            .collect();
                        let del_lbl = self.catalog.get("btn-delete").unwrap_or("Delete");
                        for (name, builtin) in names {
                            ui.horizontal(|ui| {
                                let active = self.layout_presets.active_preset == name;
                                if ui.selectable_label(active, &name).clicked() {
                                    let _ = self
                                        .layout_presets
                                        .apply_preset(&name, &mut self.layout_state);
                                    ui.close();
                                }
                                if !builtin && ui.small_button(del_lbl).clicked() {
                                    let _ = self.layout_presets.delete_preset(&name);
                                }
                            });
                        }
                        ui.separator();
                        ui.horizontal(|ui| {
                            ui.add(
                                egui::TextEdit::singleline(
                                    &mut self.layout_presets.new_preset_name,
                                )
                                .hint_text(
                                    self.catalog
                                        .get("menu-view-preset-hint")
                                        .unwrap_or("Preset name..."),
                                )
                                .desired_width(110.0),
                            );
                            if ui
                                .button(self.catalog.get("btn-save").unwrap_or("Save"))
                                .clicked()
                            {
                                let n = self.layout_presets.new_preset_name.clone();
                                if self.layout_presets.save_preset(&n, self.layout_state) {
                                    self.layout_presets.new_preset_name.clear();
                                }
                            }
                        });
                        if ui
                            .button(
                                self.catalog
                                    .get("menu-view-reset-layout")
                                    .unwrap_or("Reset Classic 3.2.2"),
                            )
                            .clicked()
                        {
                            cmd_to_run = Some("app/layout/reset");
                            ui.close();
                        }
                    },
                );
                ui.separator();
                ui.menu_button(
                    self.catalog.get("menu-view-theme").unwrap_or("Theme"),
                    |ui| {
                        if ui
                            .button(self.catalog.get("theme-light").unwrap_or("Light"))
                            .clicked()
                        {
                            self.settings.appearance.theme_mode = ThemeMode::Light;
                            next_theme = Some(ThemeSpec::Light);
                            ui.close();
                        }
                        if ui
                            .button(self.catalog.get("theme-dark").unwrap_or("Dark"))
                            .clicked()
                        {
                            self.settings.appearance.theme_mode = ThemeMode::Dark;
                            next_theme = Some(ThemeSpec::Dark);
                            ui.close();
                        }
                        if ui
                            .button(
                                self.catalog
                                    .get("theme-eye-light")
                                    .unwrap_or("Eye Comfort Light"),
                            )
                            .clicked()
                        {
                            self.settings.appearance.theme_mode = ThemeMode::EyeComfortLight;
                            next_theme = Some(ThemeSpec::EyeComfort {
                                base: BaseTheme::Light,
                                strength: self.settings.appearance.eye_comfort_strength,
                            });
                            ui.close();
                        }
                        if ui
                            .button(
                                self.catalog
                                    .get("theme-eye-dark")
                                    .unwrap_or("Eye Comfort Dark"),
                            )
                            .clicked()
                        {
                            self.settings.appearance.theme_mode = ThemeMode::EyeComfortDark;
                            next_theme = Some(ThemeSpec::EyeComfort {
                                base: BaseTheme::Dark,
                                strength: self.settings.appearance.eye_comfort_strength,
                            });
                            ui.close();
                        }
                        ui.separator();
                        let mut strength = self.settings.appearance.eye_comfort_strength;
                        if ui
                            .add(
                                egui::Slider::new(&mut strength, 0..=100)
                                    .text(
                                        self.catalog
                                            .get("theme-eye-comfort")
                                            .unwrap_or("Eye Comfort"),
                                    )
                                    .suffix("%"),
                            )
                            .changed()
                        {
                            self.settings.appearance.eye_comfort_strength = strength;
                            if let ThemeSpec::EyeComfort { base, .. } = self.theme.spec() {
                                next_theme = Some(ThemeSpec::EyeComfort { base, strength });
                            }
                        }
                    },
                );
                ui.menu_button(
                    self.catalog.get("menu-view-language").unwrap_or("Language"),
                    |ui| {
                        if ui.button("English").clicked() {
                            next_locale = Some(Locale::En);
                            ui.close();
                        }
                        if ui.button("Tiếng Việt").clicked() {
                            next_locale = Some(Locale::Vi);
                            ui.close();
                        }
                    },
                );
                ui.separator();
                if ui
                    .button(
                        self.catalog
                            .get("menu-view-hotkeys")
                            .unwrap_or("Hotkeys..."),
                    )
                    .clicked()
                {
                    cmd_to_run = Some("app/hotkeys");
                    ui.close();
                }
                if ui
                    .button(
                        self.catalog
                            .get("menu-view-options")
                            .unwrap_or("Preferences..."),
                    )
                    .clicked()
                {
                    cmd_to_run = Some("app/options");
                    ui.close();
                }
            });
            ui.menu_button(self.cached_menu_labels.title(8), |ui| {
                if ui
                    .button(self.catalog.get("log-title").unwrap_or("Event Log"))
                    .clicked()
                {
                    cmd_to_run = Some("app/log");
                    ui.close();
                }
                if ui
                    .button(self.catalog.get("menu-help-about").unwrap_or("About"))
                    .clicked()
                {
                    cmd_to_run = Some("app/about");
                    ui.close();
                }
            });

            if let Some(spec) = next_theme {
                self.set_theme(spec);
            }
            if let Some(loc) = next_locale {
                self.set_locale(loc);
            }
            if let Some((path, exists)) = recent_clicked {
                if exists {
                    self.file_menu.pending_recent_open = Some(path);
                    if !self.try_handle_file_menu_command("subtitle/open/recent") {
                        self.pending_commands
                            .push("subtitle/open/recent".to_owned());
                    }
                } else {
                    self.file_menu.remove_recent(&path);
                    let path_str = path.display().to_string();
                    let mut msg = String::new();
                    if !self.catalog.format_into(
                        "menu-file-recent-missing",
                        &[("path", &path_str)],
                        &mut msg,
                    ) {
                        msg = format!("File not found on disk: {path_str}");
                    }
                    self.status_message = msg;
                }
            }
            if let Some(cmd) = cmd_to_run
                && !self.try_handle_file_menu_command(cmd)
            {
                self.execute_command(cmd);
            }
        });
    }
}
