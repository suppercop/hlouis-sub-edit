//! Smart Aegisub `config.json` + sibling `hotkey.json` import conflict scanner and
//! sub-modal resolution dialog (`Keep HLouisSub Defaults` vs `Overwrite with Aegisub`).

use aegisub_config::{ImportedSettings, import_config_json};
use commands::CommandRegistry;
use egui::{Grid, RichText, ScrollArea, Ui, Vec2};
use i18n_catalog::Catalog;
use settings::AppSettings;
use std::fs;
use std::io::ErrorKind;
use std::path::Path;

/// One row displayed in the Aegisub import conflict table (`Category | Setting | Aegisub | HLouisSub`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AegisubConflictRow {
    pub category: String,
    pub setting: String,
    pub aegisub_value: String,
    pub hlouis_value: String,
}

/// Prepared Aegisub import payload held while the conflict resolution sub-modal is open.
#[derive(Debug, Clone)]
pub struct PendingAegisubImport {
    pub config_path_display: String,
    pub imported_settings: ImportedSettings,
    pub raw_hotkey_json: Option<String>,
    pub settings_conflict_count: usize,
    pub hotkey_conflict_count: usize,
    pub rows: Vec<AegisubConflictRow>,
}

/// Resolution choice emitted by the Aegisub conflict modal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConflictResolution {
    KeepHlouis,
    OverwriteAll,
    Cancel,
}

fn fmt_cat(catalog: &Catalog, key: &str, args: &[(&str, &str)], fallback: String) -> String {
    let mut out = String::new();
    if catalog.format_into(key, args, &mut out) {
        out
    } else {
        fallback
    }
}

fn format_import_done(
    path_display: &str,
    settings: &AppSettings,
    hotkeys_applied: usize,
    catalog: &Catalog,
) -> String {
    let lead_in = settings.audio.lead_in_ms.to_string();
    let lead_out = settings.audio.lead_out_ms.to_string();
    let base = fmt_cat(
        catalog,
        "prefs-import-done",
        &[
            ("path", path_display),
            ("lead_in", &lead_in),
            ("lead_out", &lead_out),
        ],
        format!(
            "Imported Aegisub settings from {path_display} (lead-in={lead_in}ms, lead-out={lead_out}ms)"
        ),
    );
    if hotkeys_applied > 0 {
        let hk_str = hotkeys_applied.to_string();
        let hk_note = fmt_cat(
            catalog,
            "prefs-hotkeys-imported-count",
            &[("count", &hk_str), ("path", path_display)],
            format!("Imported {hk_str} hotkey(s)"),
        );
        format!("{base} · {hk_note}")
    } else {
        base
    }
}

/// Reads Aegisub `config.json` (plus sibling `hotkey.json` if present) and scans for conflicts
/// against `HLouisSub`-upgraded defaults / active hotkeys.
///
/// - When **0 conflicts** exist, applies both immediately and returns `Ok(None)` with a localized
///   status message in the second tuple element (`Ok((None, status))`).
/// - When **>= 1 conflict** exists, returns `Ok((Some(pending), status))` so the Preferences UI
///   can open the conflict resolution modal.
///
/// # Errors
/// Returns a localized human-readable error if reading or parsing fails.
#[allow(clippy::too_many_lines)]
pub fn scan_and_prepare_aegisub_import(
    config_path: &Path,
    settings: &mut AppSettings,
    commands: &mut CommandRegistry,
    catalog: &Catalog,
) -> Result<(Option<PendingAegisubImport>, String), String> {
    let path_str = config_path.display().to_string();
    let raw_cfg = fs::read_to_string(config_path).map_err(|e| {
        let err_str = e.to_string();
        fmt_cat(
            catalog,
            "prefs-import-read-failed",
            &[("path", &path_str), ("err", &err_str)],
            format!("Failed to read {path_str}: {err_str}"),
        )
    })?;
    let imported = import_config_json(&raw_cfg).map_err(|e| {
        let err_str = e.to_string();
        fmt_cat(
            catalog,
            "prefs-import-invalid-json",
            &[("err", &err_str)],
            format!("Invalid Aegisub config.json: {err_str}"),
        )
    })?;

    let hk_path = config_path.with_file_name("hotkey.json");
    let raw_hotkey_json = match fs::read_to_string(&hk_path) {
        Ok(raw) => Some(raw),
        Err(err) if err.kind() == ErrorKind::NotFound => None,
        Err(err) => {
            let hk_str = hk_path.display().to_string();
            let err_str = err.to_string();
            return Err(fmt_cat(
                catalog,
                "prefs-hotkeys-read-failed",
                &[("path", &hk_str), ("err", &err_str)],
                format!("Failed to read {hk_str}: {err_str}"),
            ));
        }
    };

    let settings_conflicts = settings.scan_aegisub_settings_conflicts(&imported);
    let hotkey_conflicts = if let Some(ref raw_hk) = raw_hotkey_json {
        commands
            .scan_aegisub_hotkey_conflicts(raw_hk)
            .map_err(|e| {
                let err_str = e.to_string();
                fmt_cat(
                    catalog,
                    "prefs-hotkeys-invalid-json",
                    &[("err", &err_str)],
                    format!("Invalid Aegisub hotkey.json: {err_str}"),
                )
            })?
    } else {
        Vec::new()
    };

    if settings_conflicts.is_empty() && hotkey_conflicts.is_empty() {
        settings.import_from_aegisub(&imported);
        settings.validate_and_clamp();
        let hk_applied = if let Some(ref raw_hk) = raw_hotkey_json {
            commands.import_aegisub_hotkey_json(raw_hk).map_err(|e| {
                let err_str = e.to_string();
                fmt_cat(
                    catalog,
                    "prefs-hotkeys-invalid-json",
                    &[("err", &err_str)],
                    format!("Invalid Aegisub hotkey.json: {err_str}"),
                )
            })?
        } else {
            0
        };
        let done_msg = format_import_done(&path_str, settings, hk_applied, catalog);
        let ready_note = catalog
            .get("dlg-aegisub-conflict-none")
            .unwrap_or("No conflicts found. Ready to import.");
        return Ok((None, format!("{done_msg} ({ready_note})")));
    }

    let settings_conflict_count = settings_conflicts.len();
    let hotkey_conflict_count = hotkey_conflicts.len();
    let mut rows = Vec::with_capacity(settings_conflict_count + hotkey_conflict_count);
    for c in settings_conflicts {
        let category = c
            .category_ftl_key()
            .and_then(|k| catalog.get(k))
            .map_or_else(|| c.category.clone(), str::to_owned);
        let setting = c
            .label_ftl_key()
            .and_then(|k| catalog.get(k))
            .map_or_else(|| c.label.clone(), str::to_owned);
        let aegisub_value = settings::AegisubImportConflict::value_ftl_key(&c.aegisub_value)
            .and_then(|k| catalog.get(k))
            .map_or_else(|| c.aegisub_value.clone(), str::to_owned);
        let hlouis_value = settings::AegisubImportConflict::value_ftl_key(&c.hlouis_value)
            .and_then(|k| catalog.get(k))
            .map_or_else(|| c.hlouis_value.clone(), str::to_owned);
        rows.push(AegisubConflictRow {
            category,
            setting,
            aegisub_value,
            hlouis_value,
        });
    }
    let hk_cat = catalog.get("prefs-page-hotkeys").unwrap_or("Hotkeys");
    for (ctx_name, chord, aegisub_cmd, hlouis_cmd) in hotkey_conflicts {
        let localized_ctx = commands::HotkeyContext::from_aegisub_name(&ctx_name)
            .map_or(ctx_name.as_str(), |ctx| {
                crate::hotkeys_editor::context_label(ctx, catalog)
            });
        rows.push(AegisubConflictRow {
            category: format!("{hk_cat} ({localized_ctx})"),
            setting: chord,
            aegisub_value: aegisub_cmd,
            hlouis_value: hlouis_cmd,
        });
    }

    let pending = PendingAegisubImport {
        config_path_display: path_str,
        imported_settings: imported,
        raw_hotkey_json,
        settings_conflict_count,
        hotkey_conflict_count,
        rows,
    };
    Ok((Some(pending), String::new()))
}

/// Applies a [`PendingAegisubImport`] using either `Keep HLouis Upgrades` or `Overwrite All`.
///
/// # Errors
/// Returns a localized error if applying buffered `hotkey.json` fails.
pub fn apply_pending_aegisub_import(
    pending: &PendingAegisubImport,
    keep_hlouis: bool,
    settings: &mut AppSettings,
    commands: &mut CommandRegistry,
    catalog: &Catalog,
) -> Result<String, String> {
    if keep_hlouis {
        settings.import_from_aegisub_keep_hlouis(&pending.imported_settings);
    } else {
        settings.import_from_aegisub(&pending.imported_settings);
    }
    settings.validate_and_clamp();

    let hk_applied = if let Some(ref raw_hk) = pending.raw_hotkey_json {
        let res = if keep_hlouis {
            commands.import_aegisub_hotkey_json_skip_conflicts(raw_hk)
        } else {
            commands.import_aegisub_hotkey_json(raw_hk)
        };
        res.map_err(|e| {
            let err_str = e.to_string();
            fmt_cat(
                catalog,
                "prefs-hotkeys-invalid-json",
                &[("err", &err_str)],
                format!("Invalid Aegisub hotkey.json: {err_str}"),
            )
        })?
    } else {
        0
    };

    Ok(format_import_done(
        &pending.config_path_display,
        settings,
        hk_applied,
        catalog,
    ))
}

/// Renders the Aegisub Import Conflict sub-modal window above the Preferences dialog.
#[allow(clippy::too_many_lines)]
pub fn show_aegisub_conflict_modal(
    ui: &Ui,
    pending: &PendingAegisubImport,
    palette: &theme::Palette,
    catalog: &Catalog,
) -> Option<ConflictResolution> {
    let title = catalog
        .get("dlg-aegisub-conflict-title")
        .unwrap_or("Aegisub Import Conflicts");
    let close_label = catalog.get("dlg-close-window").unwrap_or("Close window");

    let mut resolution: Option<ConflictResolution> = None;
    let (_, closed_x) = ui_theme::show_submodal_dialog_window(
        ui,
        ui.make_persistent_id("hlouis_aegisub_conflict_modal"),
        title,
        close_label,
        Vec2::new(660.0, 390.0),
        true,
        |ui| {
            ui.add(
                egui::Label::new(
                    catalog.get("dlg-aegisub-conflict-desc").unwrap_or(
                        "Some Aegisub settings or hotkeys conflict with HLouisSub defaults or upgrades. Choose how to apply them:",
                    ),
                )
                .wrap(),
            );
            ui.add_space(4.0);

            let s_cnt = pending.settings_conflict_count.to_string();
            let h_cnt = pending.hotkey_conflict_count.to_string();
            let s_badge = fmt_cat(
                catalog,
                "dlg-aegisub-conflict-settings-count",
                &[("count", &s_cnt)],
                format!("{s_cnt} setting conflict(s)"),
            );
            let h_badge = fmt_cat(
                catalog,
                "dlg-aegisub-conflict-hotkeys-count",
                &[("count", &h_cnt)],
                format!("{h_cnt} hotkey conflict(s)"),
            );
            ui.horizontal(|ui| {
                ui.label(RichText::new(s_badge).strong().small());
                ui.label("·");
                ui.label(RichText::new(h_badge).strong().small());
            });
            ui.add_space(4.0);

            let col_cat = catalog
                .get("dlg-aegisub-conflict-col-category")
                .unwrap_or("Category");
            let col_set = catalog
                .get("dlg-aegisub-conflict-col-setting")
                .unwrap_or("Setting / Shortcut");
            let col_aeg = catalog
                .get("dlg-aegisub-conflict-col-aegisub")
                .unwrap_or("Aegisub");
            let col_hl = catalog
                .get("dlg-aegisub-conflict-col-hlouis")
                .unwrap_or("HLouisSub");

            let well_resp = ui_theme::cyber_well_frame(palette).show(ui, |ui| {
                ScrollArea::vertical()
                    .id_salt("aegisub_conflict_table_scroll")
                    .min_scrolled_height(180.0)
                    .max_height(210.0)
                    .show(ui, |ui| {
                        Grid::new("aegisub_conflict_grid")
                            .num_columns(4)
                            .striped(true)
                            .min_col_width(90.0)
                            .spacing([12.0, 4.0])
                            .show(ui, |ui| {
                                ui.strong(col_cat);
                                ui.strong(col_set);
                                ui.strong(col_aeg);
                                ui.strong(col_hl);
                                ui.end_row();
                                for row in &pending.rows {
                                    ui.label(&row.category);
                                    ui.label(&row.setting);
                                    ui.label(&row.aegisub_value);
                                    ui.label(&row.hlouis_value);
                                    ui.end_row();
                                }
                            });
                    });
            });
            ui_theme::paint_cyber_elevation_edges(
                ui.painter(),
                ui_theme::snap_rect_px(well_resp.response.rect, ui.ctx().pixels_per_point()),
                palette,
                0,
                3.0,
            );

            let keep_lbl = catalog
                .get("dlg-aegisub-conflict-keep-hlouis")
                .unwrap_or("Keep HLouisSub Defaults (Recommended)");
            let over_lbl = catalog
                .get("dlg-aegisub-conflict-overwrite")
                .unwrap_or("Overwrite with Aegisub");
            let canc_lbl = catalog.get("btn-cancel").unwrap_or("Cancel");
            let [keep_c, over_c, canc_c] = ui_theme::dialog_footer_buttons(
                ui,
                [
                    (keep_lbl, true, true),
                    (over_lbl, true, false),
                    (canc_lbl, true, false),
                ],
            );
            if keep_c {
                resolution = Some(ConflictResolution::KeepHlouis);
            } else if over_c {
                resolution = Some(ConflictResolution::OverwriteAll);
            } else if canc_c
                || ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape))
            {
                resolution = Some(ConflictResolution::Cancel);
            }
        },
    );
    if closed_x && resolution.is_none() {
        resolution = Some(ConflictResolution::Cancel);
    }
    resolution
}
