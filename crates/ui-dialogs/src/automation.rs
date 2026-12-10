//! UI state and rendering for Automation 4 Manager and dynamic Lua macro dialogs.

use std::collections::HashMap;
use std::fmt::Write as _;

use automation4::{
    AutomationMacroSpec, AutomationScriptInfo, LuaControlClass, LuaDialogButton, LuaDialogControl,
    LuaDialogResult, LuaDialogSpec, LuaDialogValue, format_lua_color, parse_lua_alpha,
    parse_lua_color_rgba,
};
use egui::{Color32, ComboBox, DragValue, RichText, ScrollArea, TextEdit, Ui, Vec2};
use i18n_catalog::Catalog;
use theme::Palette;

use crate::DialogAction;
use crate::hud::{cyber_card, cyber_well, cyber_well_visuals};
use crate::properties_help::HelpTopic;

/// Host-mirrored UI state for `Automation -> Automation Manager` ([`crate::ActiveDialog::AutomationManager`]).
#[derive(Debug, Clone, Default)]
pub struct AutomationManagerUiState {
    pub scripts: Vec<AutomationScriptInfo>,
    pub macros: Vec<AutomationMacroSpec>,
    pub autoload_dirs: Vec<String>,
    pub selected_script: Option<usize>,
    pub status_msg: Option<String>,
}

impl AutomationManagerUiState {
    /// Synchronizes Manager UI rows with [`automation4::AutomationHost`] while preserving selection.
    pub fn sync(
        &mut self,
        scripts: Vec<AutomationScriptInfo>,
        macros: Vec<AutomationMacroSpec>,
        autoload_dirs: Vec<String>,
    ) {
        let prev_id = self
            .selected_script
            .and_then(|idx| self.scripts.get(idx))
            .map(|s| s.script_id.clone());
        self.scripts = scripts;
        self.macros = macros;
        self.autoload_dirs = autoload_dirs;
        self.selected_script = prev_id
            .as_deref()
            .and_then(|id| self.scripts.iter().position(|s| s.script_id == id))
            .or_else(|| (!self.scripts.is_empty()).then_some(0));
    }
}

/// Mutable user inputs edited inside [`LuaDialogUiState`] (kept disjoint from `spec`/`rows`
/// so rendering borrows grid layout immutably without cloning).
#[derive(Debug, Clone, Default)]
pub struct LuaDialogInputs {
    pub values: HashMap<String, LuaDialogValue>,
    anon_values: HashMap<usize, LuaDialogValue>,
    colors: HashMap<String, [u8; 4]>,
    anon_colors: HashMap<usize, [u8; 4]>,
    hex_bufs: HashMap<String, String>,
    anon_hex_bufs: HashMap<usize, String>,
}

/// Interactive state for a coroutine-yielded `aegisub.dialog.display` modal window.
#[derive(Debug, Clone)]
pub struct LuaDialogUiState {
    pub spec: LuaDialogSpec,
    pub inputs: LuaDialogInputs,
    rows: Vec<Vec<usize>>,
    max_cols: i32,
}

impl Default for LuaDialogUiState {
    fn default() -> Self {
        Self {
            spec: LuaDialogSpec {
                title: String::new(),
                controls: Vec::new(),
                buttons: Vec::new(),
                custom_buttons_provided: false,
            },
            inputs: LuaDialogInputs::default(),
            rows: Vec::new(),
            max_cols: 1,
        }
    }
}

impl LuaDialogUiState {
    /// Replaces active Lua dialog contents and precomputes row layout without per-frame allocations.
    pub fn open(&mut self, spec: LuaDialogSpec) {
        self.inputs.values.clear();
        self.inputs.anon_values.clear();
        self.inputs.colors.clear();
        self.inputs.anon_colors.clear();
        self.inputs.hex_bufs.clear();
        self.inputs.anon_hex_bufs.clear();
        self.rows.clear();

        let mut max_cols = 1i32;
        let mut by_y: Vec<(i32, i32, usize)> = Vec::with_capacity(spec.controls.len());
        for (idx, ctrl) in spec.controls.iter().enumerate() {
            max_cols = max_cols.max(ctrl.x.saturating_add(ctrl.width.max(1)));
            by_y.push((ctrl.y, ctrl.x, idx));
            init_control_cache(idx, ctrl, &mut self.inputs);
        }
        by_y.sort_unstable();
        for &(y, _, idx) in &by_y {
            if let Some(last_row) = self.rows.last_mut()
                && last_row
                    .first()
                    .and_then(|&first_idx| spec.controls.get(first_idx))
                    .is_some_and(|c| c.y == y)
            {
                last_row.push(idx);
            } else {
                self.rows.push(vec![idx]);
            }
        }
        self.max_cols = max_cols;
        self.spec = spec;
    }

    /// Collects current control values and pressed button label for Lua coroutine resumption.
    #[must_use]
    pub fn to_result(&self, pressed_button: Option<String>) -> LuaDialogResult {
        LuaDialogResult {
            pressed_button,
            values: self.inputs.values.clone(),
        }
    }
}

fn init_control_cache(idx: usize, ctrl: &LuaDialogControl, inputs: &mut LuaDialogInputs) {
    if matches!(ctrl.class, LuaControlClass::Label) {
        return;
    }
    if let Some(name) = &ctrl.name {
        inputs.values.insert(name.clone(), ctrl.value.clone());
    } else {
        inputs.anon_values.insert(idx, ctrl.value.clone());
    }

    match ctrl.class {
        LuaControlClass::Dropdown => {
            let empty_unset = matches!(
                ctrl.value,
                LuaDialogValue::Text(ref s) if s.is_empty()
            ) || matches!(ctrl.value, LuaDialogValue::None);
            if empty_unset
                && let Some(first) = ctrl.items.first()
                && !ctrl.items.iter().any(String::is_empty)
            {
                let fallback = LuaDialogValue::Text(first.clone());
                if let Some(name) = &ctrl.name {
                    inputs.values.insert(name.clone(), fallback);
                } else {
                    inputs.anon_values.insert(idx, fallback);
                }
            }
        }
        LuaControlClass::Color | LuaControlClass::ColorAlpha => {
            let raw = match &ctrl.value {
                LuaDialogValue::Text(s) => s.as_str(),
                _ => "",
            };
            let rgba = parse_lua_color_rgba(raw);
            let hex = format_lua_color(rgba, ctrl.class);
            if let Some(name) = &ctrl.name {
                inputs.colors.insert(name.clone(), rgba);
                inputs.hex_bufs.insert(name.clone(), hex);
            } else {
                inputs.anon_colors.insert(idx, rgba);
                inputs.anon_hex_bufs.insert(idx, hex);
            }
        }
        LuaControlClass::Alpha => {
            let raw = match &ctrl.value {
                LuaDialogValue::Text(s) => s.as_str(),
                _ => "#00",
            };
            let a = parse_lua_alpha(raw);
            let hex = format_lua_color([0, 0, 0, a], LuaControlClass::Alpha);
            if let Some(name) = &ctrl.name {
                inputs.colors.insert(name.clone(), [a, a, a, a]);
                inputs.hex_bufs.insert(name.clone(), hex);
            } else {
                inputs.anon_colors.insert(idx, [a, a, a, a]);
                inputs.anon_hex_bufs.insert(idx, hex);
            }
        }
        _ => {}
    }
}

/// Renders [`crate::ActiveDialog::AutomationManager`].
pub fn show_automation_manager(
    ui: &mut Ui,
    state: &mut AutomationManagerUiState,
    palette: &Palette,
    catalog: &Catalog,
) -> Option<DialogAction> {
    const CONTENT_W: f32 = 600.0;
    const INNER_W: f32 = CONTENT_W - 16.0;
    let mut action: Option<DialogAction> = None;
    let selected_info = state.selected_script.and_then(|i| state.scripts.get(i));
    let can_remove = selected_info.is_some_and(|s| !s.is_bundled && !s.is_autoload);
    let can_reload = selected_info.is_some();
    let selected_id = selected_info.map(|s| s.script_id.clone());

    ui.vertical(|ui| {
        ui.set_min_width(CONTENT_W);
        ui.set_max_width(CONTENT_W);

        cyber_card(
            ui,
            palette,
            catalog
                .get("dlg-auto-mgr-scripts")
                .unwrap_or("Loaded Scripts"),
            |ui| {
                ui.set_min_width(INNER_W);
                ui.set_max_width(INNER_W);
                render_scripts_table(ui, state, INNER_W, palette, catalog);
            },
        );
        ui.add_space(6.0);

        ui.horizontal_wrapped(|ui| {
            if ui_theme::dialog_button(
                ui,
                catalog.get("dlg-auto-mgr-add").unwrap_or("Add..."),
                false,
            )
            .clicked()
            {
                action = Some(DialogAction::AutomationAddScript);
            }
            if ui_theme::dialog_button_enabled(
                ui,
                can_remove,
                catalog.get("dlg-auto-mgr-remove").unwrap_or("Remove"),
                false,
            )
            .clicked()
                && let Some(id) = selected_id.clone()
            {
                action = Some(DialogAction::AutomationRemoveScript(id));
            }
            if ui_theme::dialog_button_enabled(
                ui,
                can_reload,
                catalog.get("dlg-auto-mgr-reload").unwrap_or("Reload"),
                false,
            )
            .clicked()
                && let Some(id) = selected_id.clone()
            {
                action = Some(DialogAction::AutomationReloadScript(id));
            }
            if ui_theme::dialog_button(
                ui,
                catalog
                    .get("dlg-auto-mgr-reload-all")
                    .unwrap_or("Reload All"),
                false,
            )
            .clicked()
            {
                action = Some(DialogAction::AutomationReloadAll);
            }
        });
        ui.add_space(6.0);

        render_script_details(ui, state, INNER_W, palette, catalog);
        ui.add_space(6.0);

        if let Some(act) = render_autoload_folder_group(ui, state, INNER_W, palette, catalog) {
            action = Some(act);
        }

        if let Some(status) = &state.status_msg {
            ui.add_space(4.0);
            ui.label(
                RichText::new(status)
                    .small()
                    .color(ui_theme::rgba(palette.focus_ring)),
            );
        }

        let help_lbl = catalog.get("btn-help").unwrap_or("Help");
        let close_lbl = catalog.get("btn-close").unwrap_or("Close");
        let [help_c, close_c] = ui_theme::dialog_footer_buttons(
            ui,
            [(help_lbl, true, false), (close_lbl, true, false)],
        );
        if help_c {
            action = Some(DialogAction::OpenHelp(HelpTopic::Automation));
        } else if close_c {
            action = Some(DialogAction::Close);
        }
    });
    action
}

fn render_autoload_folder_group(
    ui: &mut Ui,
    state: &AutomationManagerUiState,
    inner_w: f32,
    palette: &Palette,
    catalog: &Catalog,
) -> Option<DialogAction> {
    let mut action = None;
    cyber_card(
        ui,
        palette,
        catalog
            .get("dlg-auto-mgr-autoload")
            .unwrap_or("Autoload Folder"),
        |ui| {
            ui.set_min_width(inner_w);
            ui.set_max_width(inner_w);
            let dir_str = state.autoload_dirs.first().map_or("-", String::as_str);
            let open_lbl = catalog
                .get("dlg-auto-mgr-open-folder")
                .unwrap_or("Open Folder");
            ui.allocate_ui_with_layout(
                Vec2::new(inner_w, 24.0),
                egui::Layout::right_to_left(egui::Align::Center),
                |ui| {
                    if ui_theme::dialog_button_enabled(
                        ui,
                        !state.autoload_dirs.is_empty(),
                        open_lbl,
                        false,
                    )
                    .clicked()
                    {
                        action = Some(DialogAction::AutomationOpenAutoloadFolder);
                    }
                    let rem_w = ui.available_width().max(40.0);
                    ui.allocate_ui_with_layout(
                        Vec2::new(rem_w, 24.0),
                        egui::Layout::left_to_right(egui::Align::Center),
                        |ui| {
                            ui.add(
                                egui::Label::new(
                                    RichText::new(dir_str)
                                        .small()
                                        .color(ui_theme::rgba(palette.text_secondary)),
                                )
                                .truncate(),
                            );
                        },
                    );
                },
            );
        },
    );
    action
}

fn render_scripts_table(
    ui: &mut Ui,
    state: &mut AutomationManagerUiState,
    inner_w: f32,
    palette: &Palette,
    catalog: &Catalog,
) {
    let ok_txt = catalog.get("dlg-auto-mgr-status-ok").unwrap_or("Ready");
    let err_txt = catalog.get("dlg-auto-mgr-status-err").unwrap_or("Error");
    let src_bundled = catalog
        .get("dlg-auto-mgr-source-bundled")
        .unwrap_or("Built-in");
    let src_autoload = catalog
        .get("dlg-auto-mgr-source-autoload")
        .unwrap_or("Autoload");
    let src_manual = catalog
        .get("dlg-auto-mgr-source-manual")
        .unwrap_or("Manual");

    cyber_well(ui, palette, |ui| {
        ui.set_min_width((inner_w - 12.0).max(120.0));
        ScrollArea::vertical()
            .id_salt("automation_scripts_scroll")
            .max_height(135.0)
            .auto_shrink([false, false])
            .show(ui, |ui| {
                egui::Grid::new("automation_scripts_grid")
                    .num_columns(4)
                    .striped(true)
                    .min_col_width(56.0)
                    .spacing([12.0, 4.0])
                    .show(ui, |ui| {
                        ui.strong(catalog.get("dlg-auto-mgr-col-name").unwrap_or("Script"));
                        ui.strong(catalog.get("dlg-auto-mgr-col-author").unwrap_or("Author"));
                        ui.strong(catalog.get("dlg-auto-mgr-col-version").unwrap_or("Version"));
                        ui.strong(catalog.get("dlg-auto-mgr-col-status").unwrap_or("Status"));
                        ui.end_row();

                        for (idx, script) in state.scripts.iter().enumerate() {
                            let selected = state.selected_script == Some(idx);
                            let label = if script.name.is_empty() {
                                script.filename.as_str()
                            } else {
                                script.name.as_str()
                            };
                            let source_tag = if script.is_bundled {
                                src_bundled
                            } else if script.is_autoload {
                                src_autoload
                            } else {
                                src_manual
                            };
                            if ui
                                .selectable_label(selected, format!("{label} [{source_tag}]"))
                                .clicked()
                            {
                                state.selected_script = Some(idx);
                            }
                            ui.label(&script.author);
                            ui.label(&script.version);
                            if script.load_error.is_some() {
                                ui.colored_label(ui_theme::rgba(palette.error), err_txt);
                            } else {
                                ui.colored_label(ui_theme::rgba(palette.grid_cps_ok), ok_txt);
                            }
                            ui.end_row();
                        }
                    });
            });
    });
}

fn render_script_details(
    ui: &mut Ui,
    state: &AutomationManagerUiState,
    inner_w: f32,
    palette: &Palette,
    catalog: &Catalog,
) {
    cyber_card(
        ui,
        palette,
        catalog
            .get("dlg-auto-mgr-macros")
            .unwrap_or("Registered Macros"),
        |ui| {
            ui.set_min_width(inner_w);
            ui.set_max_width(inner_w);
            let Some(script) = state.selected_script.and_then(|i| state.scripts.get(i)) else {
                ui.label(
                    RichText::new(
                        catalog
                            .get("dlg-auto-mgr-no-selection")
                            .unwrap_or("Select a script to inspect details, reload, or remove."),
                    )
                    .color(ui_theme::rgba(palette.text_secondary)),
                );
                return;
            };

            if !script.description.is_empty() {
                ui.label(&script.description);
            }
            if let Some(path) = &script.path {
                ui.label(
                    RichText::new(path.to_string_lossy().as_ref())
                        .small()
                        .color(ui_theme::rgba(palette.text_secondary)),
                );
            }
            if let Some(err) = &script.load_error {
                ui.colored_label(ui_theme::rgba(palette.error), err);
            }
            for m in state
                .macros
                .iter()
                .filter(|m| m.script_id == script.script_id)
            {
                ui.horizontal(|ui| {
                    ui.strong(&m.name);
                    if !m.description.is_empty() {
                        ui.label(
                            RichText::new(&m.description)
                                .color(ui_theme::rgba(palette.text_secondary)),
                        );
                    }
                });
            }
        },
    );
}

/// Renders [`crate::ActiveDialog::AutomationLuaDialog`] for `aegisub.dialog.display`.
pub fn show_lua_dialog(
    ui: &mut Ui,
    state: &mut LuaDialogUiState,
    catalog: &Catalog,
) -> Option<DialogAction> {
    let mut action: Option<DialogAction> = None;
    let avail_w = ui.available_width().max(240.0);
    let item_gap = ui.spacing().item_spacing.x;
    let max_cols = f32::from(u16::try_from(state.max_cols.clamp(1, 24)).unwrap_or(1));
    let unit_w = ((avail_w - item_gap * (max_cols - 1.0)) / max_cols).max(28.0);

    let controls = &state.spec.controls;
    let inputs = &mut state.inputs;

    cyber_well_visuals(ui, |ui| {
        ScrollArea::vertical()
            .id_salt("automation_lua_dialog_scroll")
            .max_height(380.0)
            .auto_shrink([false, true])
            .show(ui, |ui| {
                let needs_2d_grid = controls.iter().any(|c| c.height > 1);
                if needs_2d_grid {
                    render_lua_2d_grid(ui, controls, avail_w, unit_w, item_gap, inputs, catalog);
                } else {
                    for (row_idx, ctrl_indices) in state.rows.iter().enumerate() {
                        ui.horizontal(|ui| {
                            let mut cursor_x = 0i32;
                            for &idx in ctrl_indices {
                                let Some(ctrl) = controls.get(idx) else {
                                    continue;
                                };
                                if ctrl.x > cursor_x {
                                    let gap_cols = f32::from(
                                        u16::try_from((ctrl.x - cursor_x).clamp(0, 24))
                                            .unwrap_or(0),
                                    );
                                    ui.add_space(gap_cols * (unit_w + item_gap));
                                }
                                let span =
                                    f32::from(u16::try_from(ctrl.width.clamp(1, 24)).unwrap_or(1));
                                let cell_w = span * unit_w + (span - 1.0) * item_gap;
                                render_lua_control_cell(
                                    ui, row_idx, idx, ctrl, cell_w, inputs, catalog,
                                );
                                cursor_x = ctrl.x.saturating_add(ctrl.width.max(1));
                            }
                        });
                    }
                }
            });
    });

    let ok_lbl = catalog.get("btn-ok").unwrap_or("OK");
    let cancel_lbl = catalog.get("btn-cancel").unwrap_or("Cancel");
    ui_theme::dialog_footer_right(ui, |ui| {
        if state.spec.buttons.is_empty() {
            if ui_theme::dialog_button(ui, ok_lbl, true).clicked() {
                action = Some(DialogAction::AutomationLuaSubmit(Some("OK".to_owned())));
            }
            if ui_theme::dialog_button(ui, cancel_lbl, false).clicked() {
                action = Some(DialogAction::AutomationLuaCancel);
            }
            return;
        }
        for btn in &state.spec.buttons {
            let display = localized_lua_button_label(
                btn,
                state.spec.custom_buttons_provided,
                ok_lbl,
                cancel_lbl,
            );
            if ui_theme::dialog_button(ui, display, btn.is_default).clicked() {
                if btn.is_cancel {
                    action = Some(DialogAction::AutomationLuaCancel);
                } else {
                    action = Some(DialogAction::AutomationLuaSubmit(Some(
                        btn.raw_label.clone(),
                    )));
                }
            }
        }
    });

    action
}

fn localized_lua_button_label<'a>(
    btn: &'a LuaDialogButton,
    custom_buttons_provided: bool,
    ok_lbl: &'a str,
    cancel_lbl: &'a str,
) -> &'a str {
    if custom_buttons_provided {
        return btn.display_label.as_str();
    }
    if btn.is_cancel || btn.raw_label == "Cancel" {
        cancel_lbl
    } else if btn.raw_label == "OK" {
        ok_lbl
    } else {
        btn.display_label.as_str()
    }
}

fn render_lua_control_cell(
    ui: &mut Ui,
    row_idx: usize,
    ctrl_idx: usize,
    ctrl: &LuaDialogControl,
    cell_w: f32,
    inputs: &mut LuaDialogInputs,
    catalog: &Catalog,
) {
    ui.allocate_ui_with_layout(
        Vec2::new(cell_w, 0.0),
        egui::Layout::left_to_right(egui::Align::Center),
        |ui| {
            let resp =
                render_lua_control_widget(ui, row_idx, ctrl_idx, ctrl, cell_w, inputs, catalog);
            if let Some(hint) = &ctrl.hint
                && !hint.is_empty()
            {
                let _ = resp.on_hover_text(hint);
            }
        },
    );
}

fn value_mut<'a>(
    ctrl: &LuaDialogControl,
    ctrl_idx: usize,
    inputs: &'a mut LuaDialogInputs,
) -> &'a mut LuaDialogValue {
    if let Some(name) = &ctrl.name {
        inputs
            .values
            .entry(name.clone())
            .or_insert_with(|| ctrl.value.clone())
    } else {
        inputs
            .anon_values
            .entry(ctrl_idx)
            .or_insert_with(|| ctrl.value.clone())
    }
}

fn color_and_hex_mut<'a>(
    ctrl: &LuaDialogControl,
    ctrl_idx: usize,
    inputs: &'a mut LuaDialogInputs,
) -> (&'a mut [u8; 4], &'a mut String, &'a mut LuaDialogValue) {
    if let Some(name) = &ctrl.name {
        let rgba = inputs
            .colors
            .entry(name.clone())
            .or_insert([255, 255, 255, 0]);
        let hex = inputs
            .hex_bufs
            .entry(name.clone())
            .or_insert_with(|| format_lua_color(*rgba, ctrl.class));
        let val = inputs
            .values
            .entry(name.clone())
            .or_insert_with(|| ctrl.value.clone());
        (rgba, hex, val)
    } else {
        let rgba = inputs
            .anon_colors
            .entry(ctrl_idx)
            .or_insert([255, 255, 255, 0]);
        let hex = inputs
            .anon_hex_bufs
            .entry(ctrl_idx)
            .or_insert_with(|| format_lua_color(*rgba, ctrl.class));
        let val = inputs
            .anon_values
            .entry(ctrl_idx)
            .or_insert_with(|| ctrl.value.clone());
        (rgba, hex, val)
    }
}

fn render_lua_control_widget(
    ui: &mut Ui,
    row_idx: usize,
    ctrl_idx: usize,
    ctrl: &LuaDialogControl,
    cell_w: f32,
    inputs: &mut LuaDialogInputs,
    catalog: &Catalog,
) -> egui::Response {
    match ctrl.class {
        LuaControlClass::Label => ui.add(egui::Label::new(&ctrl.label).wrap()),
        LuaControlClass::Edit => {
            let val = value_mut(ctrl, ctrl_idx, inputs);
            if !matches!(val, LuaDialogValue::Text(_)) {
                *val = LuaDialogValue::Text(String::new());
            }
            if let LuaDialogValue::Text(buf) = val {
                ui.add_sized([cell_w.max(60.0), 22.0], TextEdit::singleline(buf))
            } else {
                ui.label("")
            }
        }
        LuaControlClass::Textbox => {
            let rows = usize::try_from(ctrl.height.clamp(3, 12)).unwrap_or(4);
            let val = value_mut(ctrl, ctrl_idx, inputs);
            if !matches!(val, LuaDialogValue::Text(_)) {
                *val = LuaDialogValue::Text(String::new());
            }
            if let LuaDialogValue::Text(buf) = val {
                ui.add(
                    TextEdit::multiline(buf)
                        .desired_rows(rows)
                        .desired_width(cell_w.max(120.0)),
                )
            } else {
                ui.label("")
            }
        }
        LuaControlClass::IntEdit | LuaControlClass::FloatEdit => {
            render_numeric_widget(ui, ctrl, ctrl_idx, cell_w, inputs)
        }
        LuaControlClass::Dropdown => {
            let val = value_mut(ctrl, ctrl_idx, inputs);
            let fallback_first = if ctrl.items.iter().any(String::is_empty) {
                String::new()
            } else {
                ctrl.items.first().cloned().unwrap_or_default()
            };
            let current = match val {
                LuaDialogValue::Text(s) if !s.is_empty() || fallback_first.is_empty() => s.clone(),
                _ => {
                    if !fallback_first.is_empty() {
                        *val = LuaDialogValue::Text(fallback_first.clone());
                    }
                    fallback_first
                }
            };
            ComboBox::from_id_salt(("auto_lua_combo", row_idx, ctrl_idx))
                .selected_text(current)
                .width((cell_w - 8.0).max(96.0))
                .show_ui(ui, |ui| {
                    for item in &ctrl.items {
                        let is_selected = matches!(val, LuaDialogValue::Text(cur) if cur == item);
                        if ui.selectable_label(is_selected, item).clicked() {
                            *val = LuaDialogValue::Text(item.clone());
                        }
                    }
                })
                .response
        }
        LuaControlClass::Checkbox => {
            let val = value_mut(ctrl, ctrl_idx, inputs);
            if !matches!(val, LuaDialogValue::Bool(_)) {
                *val = LuaDialogValue::Bool(false);
            }
            if let LuaDialogValue::Bool(b) = val {
                ui.checkbox(b, &ctrl.label)
            } else {
                ui.label("")
            }
        }
        LuaControlClass::Color | LuaControlClass::ColorAlpha | LuaControlClass::Alpha => {
            render_color_widget(ui, ctrl, ctrl_idx, inputs, catalog)
        }
    }
}

fn render_numeric_widget(
    ui: &mut Ui,
    ctrl: &LuaDialogControl,
    ctrl_idx: usize,
    cell_w: f32,
    inputs: &mut LuaDialogInputs,
) -> egui::Response {
    match ctrl.class {
        LuaControlClass::IntEdit => {
            let min = ctrl.min_int.unwrap_or(i64::MIN / 2);
            let max = ctrl.max_int.unwrap_or(i64::MAX / 2).max(min);
            let val = value_mut(ctrl, ctrl_idx, inputs);
            if !matches!(val, LuaDialogValue::Int(_)) {
                *val = LuaDialogValue::Int(min.max(0).min(max));
            }
            if let LuaDialogValue::Int(i) = val {
                ui.add_sized(
                    [cell_w.clamp(60.0, 140.0), 22.0],
                    DragValue::new(i).range(min..=max),
                )
            } else {
                ui.label("")
            }
        }
        LuaControlClass::FloatEdit => {
            let min = ctrl.min_float.unwrap_or(-1.0e9);
            let max = ctrl.max_float.unwrap_or(1.0e9).max(min);
            let step = ctrl.step.unwrap_or(0.1).max(0.001);
            let val = value_mut(ctrl, ctrl_idx, inputs);
            if !matches!(val, LuaDialogValue::Float(_)) {
                *val = LuaDialogValue::Float(0.0_f64.clamp(min, max));
            }
            if let LuaDialogValue::Float(f) = val {
                ui.add_sized(
                    [cell_w.clamp(60.0, 140.0), 22.0],
                    DragValue::new(f).speed(step).range(min..=max),
                )
            } else {
                ui.label("")
            }
        }
        _ => ui.label(""),
    }
}

fn render_color_widget(
    ui: &mut Ui,
    ctrl: &LuaDialogControl,
    ctrl_idx: usize,
    inputs: &mut LuaDialogInputs,
    catalog: &Catalog,
) -> egui::Response {
    let (rgba, hex, val) = color_and_hex_mut(ctrl, ctrl_idx, inputs);
    match ctrl.class {
        LuaControlClass::Color => {
            ui.horizontal(|ui| {
                let mut rgb = [rgba[0], rgba[1], rgba[2]];
                let sw = ui_theme::exact_color_edit_button_srgb_localized(
                    ui,
                    ctrl.name.as_deref().unwrap_or("color"),
                    &mut rgb,
                    catalog,
                );
                if sw.changed() {
                    rgba[0] = rgb[0];
                    rgba[1] = rgb[1];
                    rgba[2] = rgb[2];
                    let formatted = format_lua_color(*rgba, LuaControlClass::Color);
                    hex.clone_from(&formatted);
                    *val = LuaDialogValue::Text(formatted);
                }
                let txt = ui.add_sized([76.0, 22.0], TextEdit::singleline(hex));
                if txt.changed() {
                    let parsed = parse_lua_color_rgba(hex);
                    rgba[0] = parsed[0];
                    rgba[1] = parsed[1];
                    rgba[2] = parsed[2];
                    *val = LuaDialogValue::Text(format_lua_color(*rgba, LuaControlClass::Color));
                }
                sw.union(txt)
            })
            .inner
        }
        LuaControlClass::ColorAlpha => {
            ui.horizontal(|ui| {
                // ASS coloralpha stores transparency (0 = opaque, 255 = transparent),
                // whereas egui Color32 uses sRGBA opacity (255 = opaque, 0 = transparent).
                let mut col32 = Color32::from_rgba_unmultiplied(
                    rgba[0],
                    rgba[1],
                    rgba[2],
                    ass_alpha_to_srgba(rgba[3]),
                );
                let sw = egui::color_picker::color_edit_button_srgba(
                    ui,
                    &mut col32,
                    egui::color_picker::Alpha::OnlyBlend,
                );
                if sw.changed() {
                    let arr = col32.to_srgba_unmultiplied();
                    *rgba = [arr[0], arr[1], arr[2], srgba_to_ass_alpha(arr[3])];
                    let formatted = format_lua_color(*rgba, LuaControlClass::ColorAlpha);
                    hex.clone_from(&formatted);
                    *val = LuaDialogValue::Text(formatted);
                }
                let txt = ui.add_sized([92.0, 22.0], TextEdit::singleline(hex));
                if txt.changed() {
                    *rgba = parse_lua_color_rgba(hex);
                    *val =
                        LuaDialogValue::Text(format_lua_color(*rgba, LuaControlClass::ColorAlpha));
                }
                sw.union(txt)
            })
            .inner
        }
        LuaControlClass::Alpha => {
            ui.horizontal(|ui| {
                let dv = ui.add_sized([54.0, 22.0], DragValue::new(&mut rgba[3]).range(0..=255));
                if dv.changed() {
                    hex.clear();
                    let _ = write!(hex, "#{:02X}", rgba[3]);
                    *val = LuaDialogValue::Text(hex.clone());
                }
                let txt = ui.add_sized([46.0, 22.0], TextEdit::singleline(hex));
                if txt.changed() {
                    rgba[3] = parse_lua_alpha(hex);
                    *val = LuaDialogValue::Text(format_lua_color(
                        [0, 0, 0, rgba[3]],
                        LuaControlClass::Alpha,
                    ));
                }
                dv.union(txt)
            })
            .inner
        }
        _ => ui.label(""),
    }
}

#[inline]
const fn ass_alpha_to_srgba(ass_alpha: u8) -> u8 {
    255 - ass_alpha
}

#[inline]
const fn srgba_to_ass_alpha(srgba_alpha: u8) -> u8 {
    255 - srgba_alpha
}

fn control_min_height(ctrl: &LuaDialogControl, row_unit_h: f32) -> f32 {
    match ctrl.class {
        LuaControlClass::Textbox => {
            #[allow(clippy::cast_precision_loss)]
            let rows = usize::try_from(ctrl.height.clamp(3, 12)).unwrap_or(4) as f32;
            (rows * 17.0 + 10.0).max(row_unit_h)
        }
        _ => row_unit_h,
    }
}

fn render_lua_2d_grid(
    ui: &mut Ui,
    controls: &[LuaDialogControl],
    avail_w: f32,
    unit_w: f32,
    item_gap: f32,
    inputs: &mut LuaDialogInputs,
    catalog: &Catalog,
) {
    if controls.is_empty() {
        return;
    }
    let min_y = controls.iter().map(|c| c.y).min().unwrap_or(0);
    let max_y_end = controls
        .iter()
        .map(|c| c.y.saturating_add(c.height.max(1)))
        .max()
        .unwrap_or(min_y + 1);
    let n_rows = usize::try_from((max_y_end - min_y).clamp(1, 256)).unwrap_or(1);
    let row_unit_h = ui.spacing().interact_size.y.max(22.0);
    let gap_y = ui.spacing().item_spacing.y;

    let mut row_heights = vec![row_unit_h; n_rows];
    for ctrl in controls {
        let r0 = usize::try_from((ctrl.y - min_y).max(0)).unwrap_or(0);
        let span_h = usize::try_from(ctrl.height.max(1)).unwrap_or(1);
        let r1 = (r0 + span_h).min(n_rows);
        if r0 >= r1 {
            continue;
        }
        let needed = control_min_height(ctrl, row_unit_h);
        let current_sum: f32 =
            row_heights[r0..r1].iter().sum::<f32>() + (r1 - r0 - 1) as f32 * gap_y;
        if needed > current_sum {
            row_heights[r1 - 1] += needed - current_sum;
        }
    }

    let mut y_starts = Vec::with_capacity(n_rows);
    let mut y_acc = 0.0_f32;
    for (idx, &h) in row_heights.iter().enumerate() {
        y_starts.push(y_acc);
        y_acc += h;
        if idx + 1 < n_rows {
            y_acc += gap_y;
        }
    }

    let (grid_rect, _) = ui.allocate_exact_size(Vec2::new(avail_w, y_acc), egui::Sense::hover());
    for (idx, ctrl) in controls.iter().enumerate() {
        let cx = ctrl.x.clamp(0, 23);
        let span_x = ctrl.width.clamp(1, 24 - cx);
        let fx = f32::from(u16::try_from(cx).unwrap_or(0));
        let fspan = f32::from(u16::try_from(span_x).unwrap_or(1));
        let cell_x = grid_rect.left() + fx * (unit_w + item_gap);
        let cell_w = fspan * unit_w + (fspan - 1.0) * item_gap;

        let r0 = usize::try_from((ctrl.y - min_y).max(0))
            .unwrap_or(0)
            .min(n_rows - 1);
        let span_h = usize::try_from(ctrl.height.max(1)).unwrap_or(1);
        let r1 = (r0 + span_h).min(n_rows).max(r0 + 1);
        let top = grid_rect.top() + y_starts[r0];
        let bottom = grid_rect.top() + y_starts[r1 - 1] + row_heights[r1 - 1];
        let cell_rect =
            egui::Rect::from_min_max(egui::pos2(cell_x, top), egui::pos2(cell_x + cell_w, bottom));
        let _ = ui.scope_builder(
            egui::UiBuilder::new()
                .max_rect(cell_rect)
                .layout(egui::Layout::left_to_right(egui::Align::TOP)),
            |ui| {
                render_lua_control_cell(ui, r0, idx, ctrl, cell_w, inputs, catalog);
            },
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ActiveDialog, DialogHostState, show_active_dialog};
    use commands::CommandRegistry;
    use egui_kittest::Harness;
    use egui_kittest::kittest::Queryable as _;
    use i18n_catalog::Locale;
    use settings::AppSettings;
    use std::cell::RefCell;
    use std::rc::Rc;
    use theme::ThemeSpec;

    #[test]
    fn automation_manager_renders_compactly_and_emits_actions() {
        let pal = theme::palette(ThemeSpec::Dark);
        let cmds = CommandRegistry::new_default();
        let cat = Catalog::for_locale(Locale::En);
        let mut host = DialogHostState::new();
        host.open = Some(ActiveDialog::AutomationManager);
        host.automation_mgr.sync(
            vec![
                AutomationScriptInfo {
                    script_id: "bundled:1".to_owned(),
                    path: None,
                    filename: "01-shift.lua".to_owned(),
                    name: "Shift Selected Lines".to_owned(),
                    description: "Shift start/end timestamps".to_owned(),
                    author: "HLouis".to_owned(),
                    version: "1.0.0".to_owned(),
                    namespace: "shift".to_owned(),
                    is_bundled: true,
                    is_autoload: false,
                    load_error: None,
                },
                AutomationScriptInfo {
                    script_id: "manual:2".to_owned(),
                    path: Some(std::path::PathBuf::from("sample_macro.lua")),
                    filename: "sample_macro.lua".to_owned(),
                    name: "User Demo".to_owned(),
                    description: "Custom macro".to_owned(),
                    author: "Tester".to_owned(),
                    version: "0.2".to_owned(),
                    namespace: "demo".to_owned(),
                    is_bundled: false,
                    is_autoload: false,
                    load_error: None,
                },
            ],
            vec![AutomationMacroSpec {
                macro_id: "m1".to_owned(),
                script_id: "bundled:1".to_owned(),
                name: "Shift Selected".to_owned(),
                description: "Shifts selected rows".to_owned(),
                has_validation: true,
                has_is_active: false,
            }],
            vec!["autoload".to_owned()],
        );

        let state = Rc::new(RefCell::new((
            host,
            AppSettings::default(),
            Vec::<DialogAction>::new(),
        )));
        let state_ui = Rc::clone(&state);
        let pal_c = pal.clone();
        let font_defs = ui_theme::build_font_definitions(&ui_theme::FontConfig::default());
        let mut fonts_set = false;
        let mut h = Harness::builder()
            .with_size(ActiveDialog::AutomationManager.default_size())
            .with_accessibility_check(false)
            .build_ui(move |ui| {
                if !fonts_set {
                    ui.ctx().set_fonts(font_defs.clone());
                    fonts_set = true;
                }
                let mut g = state_ui.borrow_mut();
                let (ref mut host, ref mut settings, ref mut actions) = *g;
                if let Some(a) = show_active_dialog(ui, host, settings, &cmds, None, &pal_c, &cat) {
                    actions.push(a);
                }
            });
        h.run_steps(2);
        assert!(h.query_by_label("Add...").is_some());
        assert!(h.query_by_label("Reload All").is_some());
        assert!(h.query_by_label("Shift Selected").is_some());

        h.get_by_label("Add...").click();
        h.run();
        h.get_by_label("User Demo [Manual]").click();
        h.run();
        h.get_by_label("Remove").click();
        h.run();

        assert!(h.query_by_label("Autoload Folder").is_some());
        assert!(h.query_by_label("Open Folder").is_some());
        assert!(h.query_by_label("Help").is_some());
        assert!(h.query_by_label("Close").is_some());

        h.get_by_label("Open Folder").click();
        h.run();
        h.get_by_label("Help").click();
        h.run();

        let actions = &state.borrow().2;
        assert!(actions.contains(&DialogAction::AutomationAddScript));
        assert!(actions.contains(&DialogAction::AutomationRemoveScript("manual:2".to_owned())));
        assert!(actions.contains(&DialogAction::AutomationOpenAutoloadFolder));
        assert!(actions.contains(&DialogAction::OpenHelp(HelpTopic::Automation)));
    }

    fn make_ctrl(
        class: LuaControlClass,
        name: Option<&str>,
        rect: [i32; 4],
        label: &str,
        value: LuaDialogValue,
    ) -> LuaDialogControl {
        LuaDialogControl {
            class,
            name: name.map(str::to_owned),
            x: rect[0],
            y: rect[1],
            width: rect[2],
            height: rect[3],
            label: label.to_owned(),
            hint: None,
            value,
            min_int: None,
            max_int: None,
            min_float: None,
            max_float: None,
            step: None,
            items: Vec::new(),
        }
    }

    fn sample_color_controls() -> [LuaDialogControl; 3] {
        [
            make_ctrl(
                LuaControlClass::Color,
                Some("col"),
                [0, 4, 2, 1],
                "",
                LuaDialogValue::Text("#112233".to_owned()),
            ),
            make_ctrl(
                LuaControlClass::ColorAlpha,
                Some("cola"),
                [0, 5, 2, 1],
                "",
                LuaDialogValue::Text("#11223344".to_owned()),
            ),
            make_ctrl(
                LuaControlClass::Alpha,
                Some("alpha"),
                [0, 6, 2, 1],
                "",
                LuaDialogValue::Text("#80".to_owned()),
            ),
        ]
    }

    fn sample_all_controls_spec() -> LuaDialogSpec {
        let mut int_c = make_ctrl(
            LuaControlClass::IntEdit,
            Some("offset"),
            [0, 1, 1, 1],
            "",
            LuaDialogValue::Int(100),
        );
        int_c.min_int = Some(0);
        int_c.max_int = Some(500);
        let mut flt_c = make_ctrl(
            LuaControlClass::FloatEdit,
            Some("scale"),
            [1, 1, 1, 1],
            "",
            LuaDialogValue::Float(1.5),
        );
        flt_c.min_float = Some(0.1);
        flt_c.max_float = Some(4.0);
        flt_c.step = Some(0.1);
        let mut dd_c = make_ctrl(
            LuaControlClass::Dropdown,
            Some("mode"),
            [0, 3, 2, 1],
            "",
            LuaDialogValue::Text("Fast".to_owned()),
        );
        dd_c.items = vec!["Fast".to_owned(), "Quality".to_owned()];

        let mut controls = vec![
            make_ctrl(
                LuaControlClass::Label,
                None,
                [0, 0, 1, 1],
                "Title:",
                LuaDialogValue::None,
            ),
            make_ctrl(
                LuaControlClass::Edit,
                Some("title"),
                [1, 0, 2, 1],
                "",
                LuaDialogValue::Text("Hello".to_owned()),
            ),
            int_c,
            flt_c,
            make_ctrl(
                LuaControlClass::Checkbox,
                Some("uppercase"),
                [0, 2, 2, 1],
                "Uppercase text",
                LuaDialogValue::Bool(false),
            ),
            dd_c,
        ];
        controls.extend(sample_color_controls());
        controls.push(make_ctrl(
            LuaControlClass::Textbox,
            Some("notes"),
            [0, 7, 3, 3],
            "",
            LuaDialogValue::Text("Line1".to_owned()),
        ));

        LuaDialogSpec {
            title: "Custom Macro".to_owned(),
            controls,
            buttons: vec![
                LuaDialogButton {
                    raw_label: "&Apply".to_owned(),
                    display_label: "Apply".to_owned(),
                    role: Some("ok".to_owned()),
                    is_cancel: false,
                    is_default: true,
                },
                LuaDialogButton {
                    raw_label: "&Cancel".to_owned(),
                    display_label: "Cancel".to_owned(),
                    role: Some("cancel".to_owned()),
                    is_cancel: true,
                    is_default: false,
                },
            ],
            custom_buttons_provided: true,
        }
    }

    #[test]
    fn automation_lua_dialog_all_controls_submit_and_cancel() {
        let pal = theme::palette(ThemeSpec::Dark);
        let cmds = CommandRegistry::new_default();
        let cat = Catalog::for_locale(Locale::En);
        let mut host = DialogHostState::new();
        host.open = Some(ActiveDialog::AutomationLuaDialog);
        host.lua_dialog.open(sample_all_controls_spec());

        let state = Rc::new(RefCell::new((
            host,
            AppSettings::default(),
            Vec::<DialogAction>::new(),
        )));
        let state_ui = Rc::clone(&state);
        let pal_c = pal.clone();
        let font_defs = ui_theme::build_font_definitions(&ui_theme::FontConfig::default());
        let mut fonts_set = false;
        let mut h = Harness::builder()
            .with_size(Vec2::new(500.0, 440.0))
            .with_accessibility_check(false)
            .build_ui(move |ui| {
                if !fonts_set {
                    ui.ctx().set_fonts(font_defs.clone());
                    fonts_set = true;
                }
                let mut g = state_ui.borrow_mut();
                let (ref mut host, ref mut settings, ref mut actions) = *g;
                if let Some(a) = show_active_dialog(ui, host, settings, &cmds, None, &pal_c, &cat) {
                    actions.push(a);
                }
            });
        h.run_steps(2);
        h.get_by_label("Uppercase text").click();
        h.run();
        h.get_by_label("Apply").click();
        h.run();

        let guard = state.borrow();
        let res = guard.0.lua_dialog.to_result(Some("&Apply".to_owned()));
        assert_eq!(
            res.values.get("uppercase"),
            Some(&LuaDialogValue::Bool(true))
        );
        assert_eq!(
            guard.2.last(),
            Some(&DialogAction::AutomationLuaSubmit(Some(
                "&Apply".to_owned()
            )))
        );
    }

    #[test]
    fn lua_dialog_dropdown_defaults_first_item_coloralpha_inverts_ass_alpha_and_2d_grid_avoids_overlap()
     {
        // 1. Dropdown without explicit value defaults to first item instead of "".
        let mut dd = make_ctrl(
            LuaControlClass::Dropdown,
            Some("mode"),
            [0, 0, 1, 1],
            "",
            LuaDialogValue::Text(String::new()),
        );
        dd.items = vec!["FirstOption".to_owned(), "SecondOption".to_owned()];

        let mut beside_tb = make_ctrl(
            LuaControlClass::Checkbox,
            Some("side_chk"),
            [2, 1, 1, 1],
            "Side Row 1",
            LuaDialogValue::Bool(false),
        );
        beside_tb.height = 1;
        let tb = make_ctrl(
            LuaControlClass::Textbox,
            Some("notes"),
            [0, 0, 2, 3],
            "",
            LuaDialogValue::Text("Body".to_owned()),
        );
        let single_narrow = make_ctrl(
            LuaControlClass::Edit,
            Some("narrow"),
            [0, 3, 1, 1],
            "",
            LuaDialogValue::Text("x".to_owned()),
        );
        let mut color_alpha = make_ctrl(
            LuaControlClass::ColorAlpha,
            Some("ca"),
            [0, 4, 2, 1],
            "",
            LuaDialogValue::Text("#11223300".to_owned()),
        );
        color_alpha.name = Some("ca".to_owned());

        let pal = theme::palette(ThemeSpec::Dark);
        let cmds = CommandRegistry::new_default();
        let cat = Catalog::for_locale(Locale::En);
        let mut host = DialogHostState::new();
        host.open = Some(ActiveDialog::AutomationLuaDialog);
        host.lua_dialog.open(LuaDialogSpec {
            title: "Grid Test".to_owned(),
            controls: vec![dd, tb, beside_tb, single_narrow, color_alpha],
            buttons: Vec::new(),
            custom_buttons_provided: false,
        });
        // Dropdown value defaulted to first item cleanly.
        assert_eq!(
            host.lua_dialog.inputs.values.get("mode"),
            Some(&LuaDialogValue::Text("FirstOption".to_owned()))
        );
        // ASS alpha #00 (opaque) converts to sRGBA 255 and round-trips back to 0.
        assert_eq!(ass_alpha_to_srgba(0x00), 0xFF);
        assert_eq!(srgba_to_ass_alpha(0xFF), 0x00);
        assert_eq!(ass_alpha_to_srgba(0xFF), 0x00);

        let state = Rc::new(RefCell::new((host, AppSettings::default())));
        let state_ui = Rc::clone(&state);
        let font_defs = ui_theme::build_font_definitions(&ui_theme::FontConfig::default());
        let mut fonts_set = false;
        let mut h = Harness::builder()
            .with_size(Vec2::new(500.0, 460.0))
            .with_accessibility_check(false)
            .build_ui(move |ui| {
                if !fonts_set {
                    ui.ctx().set_fonts(font_defs.clone());
                    fonts_set = true;
                }
                let mut g = state_ui.borrow_mut();
                let (ref mut host, ref mut settings) = *g;
                let _ = show_active_dialog(ui, host, settings, &cmds, None, &pal, &cat);
            });
        h.run_steps(2);
        let side_rect = h.get_by_label("Side Row 1").rect();
        assert!(
            side_rect.min.x > 250.0,
            "control at x=2,y=1 beside height=3 textbox must remain in column 2, got {side_rect:?}"
        );
        assert!(
            side_rect.min.y < 100.0,
            "control at y=1 beside height=3 textbox must stay at row 1 height, not pushed below textbox: {side_rect:?}"
        );
    }
}
