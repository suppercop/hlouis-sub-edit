//! Full Aegisub 3.5.1 Styles Manager UI (`egui 0.37`) wired to [`styles_catalog`] (`.sty`
//! catalog storage + import from another `.ass` script via native `rfd` file dialog) and
//! [`style_editor`] (duplicate, delete with in-use warning, sort, reorder top/up/down/bottom).

use ass_core::{AssStyle, EditCommand, ScriptFile};
use egui::{Color32, Pos2, RichText, Role, ScrollArea, Sense, Stroke, Ui, Vec2, WidgetInfo};
use i18n_catalog::Catalog;
use std::collections::HashMap;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use style_editor::{duplicate_style, prepare_delete_style, sort_styles};
use styles_catalog::{
    ConflictPolicy, StyleCatalog, import_styles, list_catalogs, load_catalog, save_catalog,
};

/// Outcome emitted by [`show_styles_manager`].
#[derive(Debug, Clone)]
pub enum StyleManagerUiAction {
    /// No script-level mutation or navigation requested this frame.
    None,
    /// Commit an atomic [`EditCommand`] to the active [`ScriptFile`].
    CommitScriptEdit {
        description: String,
        command: EditCommand,
    },
    /// Open the full Style Editor for a script style.
    OpenScriptStyleEditor(String),
    /// Open the full Style Editor for a storage catalog style.
    OpenStorageStyleEditor {
        catalog_name: String,
        index: usize,
        style: AssStyle,
    },
    /// Copy a script style to the other subtitle (`to_second == true` copies Main -> Second).
    CopyStyleToOther { style: AssStyle, to_second: bool },
    /// Open contextual help for Styles Manager.
    Help,
    /// Close the Styles Manager window.
    Close,
}

/// Pending confirmation when deleting a script style currently referenced by dialogue events.
#[derive(Debug, Clone)]
pub struct PendingDeleteConfirm {
    pub style_name: String,
    pub in_use_count: usize,
}

/// Sub-panel state for choosing which styles to import from another `.ass` script.
#[derive(Debug, Clone, Default)]
pub struct ScriptImportPanel {
    pub open: bool,
    pub source_path: String,
    pub loaded_styles: Vec<AssStyle>,
    pub selected: Vec<bool>,
    pub status: Option<String>,
}

/// Full state for the Styles Manager dialog, owning loaded `.sty` catalogs and optional disk dir.
#[derive(Debug, Clone)]
pub struct StyleManagerState {
    /// Directory where `<catalog>.sty` files are persisted (`None` = in-memory only).
    pub storage_dir: Option<PathBuf>,
    /// Loaded catalogs keyed by name in display order.
    pub catalogs: Vec<StyleCatalog>,
    /// Name of the active catalog shown in the Storage pane.
    pub active_catalog: String,
    /// Input buffer for creating a new catalog.
    pub new_catalog_name: String,
    /// Selected index in the active storage catalog.
    pub selected_storage: Option<usize>,
    /// Selected index in the active script's `[V4+ Styles]`.
    pub selected_script: Option<usize>,
    /// Conflict policy used when copying or importing styles.
    pub conflict_policy: ConflictPolicy,
    /// Pending delete confirmation when deleting an in-use script style.
    pub pending_delete: Option<PendingDeleteConfirm>,
    /// Import-from-another-script checklist state.
    pub import_panel: ScriptImportPanel,
    /// When `true` (headless/tests), show an inline path + Load fallback instead of invoking `rfd`.
    pub headless_import_fallback: bool,
    /// Last status or error feedback shown in the dialog footer.
    pub status_message: Option<String>,
    /// Whether a second subtitle is open and available as a target.
    pub second_sub_available: bool,
    /// When `true` (and `second_sub_available` is `true`), the Current Script pane targets the second subtitle.
    pub target_second_sub: bool,
}

impl Default for StyleManagerState {
    fn default() -> Self {
        Self::new_in_memory()
    }
}

fn is_safe_catalog_name(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && !name.contains("..")
        && !name.chars().any(|c| {
            matches!(
                c,
                '/' | '\\' | '\0' | ':' | '*' | '?' | '"' | '<' | '>' | '|'
            )
        })
}

impl StyleManagerState {
    /// Creates an in-memory Styles Manager seeded with a `"Default"` catalog.
    #[must_use]
    pub fn new_in_memory() -> Self {
        let mut default_cat = StyleCatalog::new("Default");
        default_cat.styles.push(AssStyle::default());
        Self {
            storage_dir: None,
            catalogs: vec![default_cat],
            active_catalog: "Default".to_owned(),
            new_catalog_name: String::new(),
            selected_storage: Some(0),
            selected_script: Some(0),
            conflict_policy: ConflictPolicy::RenameWithSuffix,
            pending_delete: None,
            import_panel: ScriptImportPanel::default(),
            headless_import_fallback: false,
            status_message: None,
            second_sub_available: false,
            target_second_sub: false,
        }
    }

    /// Creates a Styles Manager backed by `<dir>/*.sty` catalog files on disk.
    #[must_use]
    pub fn with_storage_dir(dir: PathBuf) -> Self {
        let mut state = Self::new_in_memory();
        state.storage_dir = Some(dir);
        state.reload_catalogs_from_disk();
        state
    }

    /// Scans `storage_dir` for `.sty` catalogs and loads them (keeping `"Default"` if empty).
    pub fn reload_catalogs_from_disk(&mut self) {
        let Some(ref dir) = self.storage_dir else {
            return;
        };
        let names = match list_catalogs(dir) {
            Ok(names) => names,
            Err(err) => {
                self.status_message = Some(format!("Failed to list style catalogs: {err}"));
                return;
            }
        };
        if names.is_empty() {
            return;
        }
        let mut loaded = Vec::with_capacity(names.len());
        let mut first_load_err: Option<String> = None;
        for name in names {
            match load_catalog(dir, &name) {
                Ok(cat) => loaded.push(cat),
                Err(err) => {
                    if first_load_err.is_none() {
                        first_load_err = Some(format!("Failed to load catalog '{name}': {err}"));
                    }
                }
            }
        }
        if let Some(err) = first_load_err {
            self.status_message = Some(err);
        }
        if !loaded.is_empty() {
            self.active_catalog.clone_from(&loaded[0].name);
            self.catalogs = loaded;
            self.selected_storage = if self.catalogs[0].styles.is_empty() {
                None
            } else {
                Some(0)
            };
        }
    }

    /// Returns a reference to the currently active [`StyleCatalog`].
    #[must_use]
    pub fn active_catalog_ref(&self) -> Option<&StyleCatalog> {
        self.catalogs.iter().find(|c| c.name == self.active_catalog)
    }

    /// Returns a mutable reference to the currently active [`StyleCatalog`].
    pub fn active_catalog_mut(&mut self) -> Option<&mut StyleCatalog> {
        let active = self.active_catalog.as_str();
        self.catalogs.iter_mut().find(|c| c.name == active)
    }

    /// Saves the currently active catalog to `storage_dir` if configured.
    pub fn persist_active_catalog(&mut self) {
        let Some(ref dir) = self.storage_dir else {
            return;
        };
        if let Some(cat) = self.catalogs.iter().find(|c| c.name == self.active_catalog)
            && let Err(err) = save_catalog(dir, cat)
        {
            self.status_message = Some(format!("Failed to save catalog: {err}"));
        }
    }

    /// Updates a style in `catalog_name` at `index` (called after Style Editor saves a storage edit).
    pub fn update_storage_style(&mut self, catalog_name: &str, index: usize, style: AssStyle) {
        if let Some(cat) = self.catalogs.iter_mut().find(|c| c.name == catalog_name)
            && let Some(slot) = cat.styles.get_mut(index)
        {
            *slot = style;
        }
        if self.active_catalog == catalog_name {
            self.persist_active_catalog();
        }
    }

    /// Reorders a style inside the active storage catalog from `from` to `to`.
    pub fn move_storage_style(&mut self, from: usize, to: usize) -> bool {
        let Some(cat) = self.active_catalog_mut() else {
            return false;
        };
        if from >= cat.styles.len() || to >= cat.styles.len() || from == to {
            return false;
        }
        let item = cat.styles.remove(from);
        cat.styles.insert(to, item);
        self.selected_storage = Some(to);
        self.persist_active_catalog();
        true
    }

    /// Creates a new catalog named `name` (if valid, non-empty, and not duplicate) and activates it.
    pub fn create_catalog(&mut self, name: &str) -> bool {
        let clean = name.trim();
        if !is_safe_catalog_name(clean) || self.catalogs.iter().any(|c| c.name == clean) {
            return false;
        }
        let cat = StyleCatalog::new(clean);
        self.catalogs.push(cat);
        clean.clone_into(&mut self.active_catalog);
        self.selected_storage = None;
        self.persist_active_catalog();
        self.status_message = Some(format!("Created catalog '{clean}'"));
        true
    }

    /// Deletes the active catalog (refusing if it is the only catalog left).
    pub fn delete_active_catalog(&mut self) -> bool {
        if self.catalogs.len() <= 1 {
            self.status_message = Some("Cannot delete the last style catalog.".to_owned());
            return false;
        }
        let name = self.active_catalog.clone();
        if let Some(ref dir) = self.storage_dir
            && is_safe_catalog_name(&name)
        {
            let path = dir.join(format!("{name}.sty"));
            if let Err(err) = fs::remove_file(&path)
                && err.kind() != std::io::ErrorKind::NotFound
            {
                self.status_message = Some(format!(
                    "Failed to delete catalog file '{}': {err}",
                    path.display()
                ));
                return false;
            }
        }
        self.catalogs.retain(|c| c.name != name);
        if let Some(first) = self.catalogs.first() {
            self.active_catalog = first.name.clone();
            self.selected_storage = if first.styles.is_empty() {
                None
            } else {
                Some(0)
            };
        }
        self.status_message = Some(format!("Deleted catalog '{name}'"));
        true
    }

    /// Loads styles from an external `.ass` file on disk into `import_panel`, auto-detecting
    /// non-UTF-8 encodings (Shift-JIS, Windows-1258, UTF-16, etc.).
    ///
    /// # Errors
    /// Returns an error message if `path` cannot be read.
    pub fn load_import_script_file(&mut self, path: &Path) -> Result<usize, String> {
        let bytes = fs::read(path).map_err(|e| format!("Cannot read file: {e}"))?;
        let (raw, _) = ass_core::decode_bytes(&bytes);
        let parsed = ass_core::parse_ass(&raw).value;
        let styles: Vec<AssStyle> = parsed.styles().cloned().collect();
        let count = styles.len();
        self.import_panel.source_path = path.display().to_string();
        self.import_panel.selected = vec![true; count];
        self.import_panel.loaded_styles = styles;
        self.import_panel.status = Some(format!("Loaded {count} style(s) from {}", path.display()));
        Ok(count)
    }

    /// Builds an atomic [`EditCommand`] importing the checked styles from `import_panel` into `script`.
    pub fn build_import_command(&mut self, script: &ScriptFile) -> Option<StyleManagerUiAction> {
        let chosen: Vec<AssStyle> = self
            .import_panel
            .loaded_styles
            .iter()
            .zip(self.import_panel.selected.iter())
            .filter_map(|(st, &sel)| if sel { Some(st.clone()) } else { None })
            .collect();
        if chosen.is_empty() {
            self.import_panel.status = Some("Select at least one style to import.".to_owned());
            return None;
        }
        match import_styles(script, &chosen, self.conflict_policy) {
            Ok(command) => {
                let count = chosen.len();
                self.import_panel.open = false;
                self.status_message = Some(format!("Imported {count} style(s) from script."));
                Some(StyleManagerUiAction::CommitScriptEdit {
                    description: format!("import {count} style(s)"),
                    command,
                })
            }
            Err(err) => {
                self.import_panel.status = Some(err.to_string());
                None
            }
        }
    }
}

/// Builds an atomic [`EditCommand`] moving script style at `from` to `to` (supporting Top/Up/Down/Bottom).
#[must_use]
pub fn move_script_style(script: &ScriptFile, from: usize, to: usize) -> Option<EditCommand> {
    let styles: Vec<AssStyle> = script.styles().cloned().collect();
    if from >= styles.len() || to >= styles.len() || from == to {
        return None;
    }
    let mut reordered = styles.clone();
    let item = reordered.remove(from);
    reordered.insert(to, item);
    let mut cmds = Vec::new();
    for (idx, (before, after)) in styles.into_iter().zip(reordered).enumerate() {
        if before != after {
            cmds.push(EditCommand::ModifyStyle {
                index: idx,
                before: Box::new(before),
                after: Box::new(after),
            });
        }
    }
    if cmds.is_empty() {
        None
    } else {
        Some(EditCommand::Batch(cmds))
    }
}

#[derive(Clone, Copy)]
enum MoveIcon {
    Top,
    Up,
    Down,
    Bottom,
}

/// Compact 18x18 vector-painted reorder button (zero Unicode glyphs).
fn move_icon_button(ui: &mut Ui, icon: MoveIcon, enabled: bool, tooltip: &str) -> bool {
    let sense = if enabled {
        Sense::click()
    } else {
        Sense::hover()
    };
    let (rect, resp) = ui.allocate_exact_size(Vec2::splat(18.0), sense);
    resp.widget_info(|| WidgetInfo::labeled(Role::Button, enabled, tooltip));
    let visuals = if enabled {
        ui.style().interact(&resp)
    } else {
        &ui.style().visuals.widgets.noninteractive
    };
    let p = ui.painter();
    p.rect_filled(rect, 2.0, visuals.bg_fill);
    p.rect_stroke(rect, 2.0, visuals.bg_stroke, egui::StrokeKind::Inside);

    let fg = if enabled {
        visuals.fg_stroke.color
    } else {
        Color32::from_rgba_unmultiplied(
            visuals.fg_stroke.color.r(),
            visuals.fg_stroke.color.g(),
            visuals.fg_stroke.color.b(),
            96,
        )
    };
    let c = rect.center();
    let stroke = Stroke::new(1.4, fg);
    match icon {
        MoveIcon::Top => {
            p.line_segment(
                [
                    Pos2::new(c.x - 4.5, c.y - 4.5),
                    Pos2::new(c.x + 4.5, c.y - 4.5),
                ],
                stroke,
            );
            p.add(egui::Shape::convex_polygon(
                vec![
                    Pos2::new(c.x, c.y - 2.2),
                    Pos2::new(c.x - 4.2, c.y + 3.8),
                    Pos2::new(c.x + 4.2, c.y + 3.8),
                ],
                fg,
                Stroke::NONE,
            ));
        }
        MoveIcon::Up => {
            p.add(egui::Shape::convex_polygon(
                vec![
                    Pos2::new(c.x, c.y - 3.6),
                    Pos2::new(c.x - 4.4, c.y + 3.2),
                    Pos2::new(c.x + 4.4, c.y + 3.2),
                ],
                fg,
                Stroke::NONE,
            ));
        }
        MoveIcon::Down => {
            p.add(egui::Shape::convex_polygon(
                vec![
                    Pos2::new(c.x, c.y + 3.6),
                    Pos2::new(c.x - 4.4, c.y - 3.2),
                    Pos2::new(c.x + 4.4, c.y - 3.2),
                ],
                fg,
                Stroke::NONE,
            ));
        }
        MoveIcon::Bottom => {
            p.add(egui::Shape::convex_polygon(
                vec![
                    Pos2::new(c.x, c.y + 2.2),
                    Pos2::new(c.x - 4.2, c.y - 3.8),
                    Pos2::new(c.x + 4.2, c.y - 3.8),
                ],
                fg,
                Stroke::NONE,
            ));
            p.line_segment(
                [
                    Pos2::new(c.x - 4.5, c.y + 4.5),
                    Pos2::new(c.x + 4.5, c.y + 4.5),
                ],
                stroke,
            );
        }
    }
    resp.on_hover_text(tooltip).clicked() && enabled
}

/// Counts dialogue/comment event references per style name borrowing directly from `script`
/// (zero per-event heap allocations).
fn build_style_usage_map(script: &ScriptFile) -> HashMap<&str, usize> {
    let mut map: HashMap<&str, usize> = HashMap::new();
    for ev in script.events() {
        *map.entry(ev.style()).or_insert(0) += 1;
    }
    map
}

fn next_unique_style_name<'a, I>(base: &str, existing: I) -> String
where
    I: IntoIterator<Item = &'a str>,
{
    let set: std::collections::HashSet<&str> = existing.into_iter().collect();
    if !set.contains(base) {
        return base.to_owned();
    }
    let mut n = 1usize;
    loop {
        let cand = format!("{base} {n}");
        if !set.contains(cand.as_str()) {
            return cand;
        }
        n += 1;
    }
}

fn conflict_policy_label(policy: ConflictPolicy, catalog: &Catalog) -> &'static str {
    match policy {
        ConflictPolicy::Overwrite => catalog
            .get("dlg-styles-conflict-overwrite")
            .unwrap_or("Overwrite"),
        ConflictPolicy::RenameWithSuffix => catalog
            .get("dlg-styles-conflict-rename")
            .unwrap_or("Rename (suffix)"),
        ConflictPolicy::Skip => catalog
            .get("dlg-styles-conflict-skip")
            .unwrap_or("Skip existing"),
    }
}

fn clamp_selection(sel: &mut Option<usize>, len: usize) {
    if let Some(idx) = *sel
        && idx >= len
    {
        *sel = if len == 0 { None } else { Some(len - 1) };
    }
}

/// Renders the Styles Manager dialog into `ui`.
#[allow(clippy::too_many_lines)]
pub fn show_styles_manager(
    ui: &mut Ui,
    state: &mut StyleManagerState,
    script: &ScriptFile,
    catalog: &Catalog,
) -> StyleManagerUiAction {
    let mut action = StyleManagerUiAction::None;

    if !state.second_sub_available {
        state.target_second_sub = false;
    }

    // 1. Catalog selector & Conflict policy bar
    ui.horizontal_wrapped(|ui| {
        let cat_lbl = ui.label(
            catalog
                .get("dlg-styles-catalog-label")
                .unwrap_or("Catalog:"),
        );
        let mut switched_catalog: Option<String> = None;
        let cat_cb = egui::ComboBox::from_id_salt("hlouis_style_mgr_catalog")
            .selected_text(&state.active_catalog)
            .show_ui(ui, |ui| {
                for cat in &state.catalogs {
                    let selected = state.active_catalog == cat.name;
                    if ui.selectable_label(selected, &cat.name).clicked() && !selected {
                        switched_catalog = Some(cat.name.clone());
                    }
                }
            });
        cat_cb.response.labelled_by(cat_lbl.id);
        if let Some(new_active) = switched_catalog {
            state.active_catalog = new_active;
            state.selected_storage = state
                .active_catalog_ref()
                .and_then(|c| if c.styles.is_empty() { None } else { Some(0) });
        }

        let new_cat_a11y = catalog
            .get("dlg-styles-new-catalog-a11y")
            .unwrap_or("New catalog name");
        ui.add(
            egui::TextEdit::singleline(&mut state.new_catalog_name)
                .hint_text(
                    catalog
                        .get("dlg-styles-new-catalog-hint")
                        .unwrap_or("New catalog..."),
                )
                .desired_width(110.0),
        )
        .widget_info(|| WidgetInfo::labeled(Role::TextInput, true, new_cat_a11y));
        if ui
            .button(
                catalog
                    .get("dlg-styles-new-catalog-btn")
                    .unwrap_or("New Catalog"),
            )
            .clicked()
        {
            let name = if state.new_catalog_name.trim().is_empty() {
                let mut num_buf = String::new();
                let _ = write!(num_buf, "{}", state.catalogs.len() + 1);
                let mut gen_name = String::new();
                if !catalog.format_into(
                    "dlg-styles-catalog-prefix",
                    &[("num", &num_buf)],
                    &mut gen_name,
                ) {
                    let _ = write!(gen_name, "Catalog {num_buf}");
                }
                gen_name
            } else {
                state.new_catalog_name.trim().to_owned()
            };
            if state.create_catalog(&name) {
                state.new_catalog_name.clear();
            }
        }
        if ui
            .button(
                catalog
                    .get("dlg-styles-delete-catalog-btn")
                    .unwrap_or("Delete Catalog"),
            )
            .clicked()
        {
            let _ = state.delete_active_catalog();
        }
        ui.separator();
        let conflict_lbl = ui.label(
            catalog
                .get("dlg-styles-on-conflict")
                .unwrap_or("On conflict:"),
        );
        let cur_conflict_lbl = conflict_policy_label(state.conflict_policy, catalog);
        let conflict_cb = egui::ComboBox::from_id_salt("hlouis_style_mgr_conflict")
            .selected_text(cur_conflict_lbl)
            .width(120.0)
            .show_ui(ui, |ui| {
                for p in [
                    ConflictPolicy::RenameWithSuffix,
                    ConflictPolicy::Overwrite,
                    ConflictPolicy::Skip,
                ] {
                    ui.selectable_value(
                        &mut state.conflict_policy,
                        p,
                        conflict_policy_label(p, catalog),
                    );
                }
            });
        conflict_cb.response.labelled_by(conflict_lbl.id);
    });

    ui.separator();

    // 2. Pending in-use delete warning banner
    if let Some(pending) = state.pending_delete.clone() {
        let mut count_buf = String::new();
        let _ = write!(count_buf, "{}", pending.in_use_count);
        let mut warn_msg = String::new();
        if !catalog.format_into(
            "dlg-styles-delete-confirm",
            &[("name", pending.style_name.as_str()), ("count", &count_buf)],
            &mut warn_msg,
        ) {
            let _ = write!(
                warn_msg,
                "Style '{}' is used by {} dialogue line(s). Delete anyway?",
                pending.style_name, pending.in_use_count
            );
        }
        ui.group(|ui| {
            ui.colored_label(ui.visuals().warn_fg_color, warn_msg);
            ui.horizontal(|ui| {
                if ui
                    .button(
                        catalog
                            .get("dlg-styles-delete-anyway")
                            .unwrap_or("Delete Anyway"),
                    )
                    .clicked()
                {
                    match prepare_delete_style(script, &pending.style_name) {
                        Ok(plan) => {
                            action = StyleManagerUiAction::CommitScriptEdit {
                                description: format!("delete style '{}'", pending.style_name),
                                command: plan.command,
                            };
                            state.status_message =
                                Some(format!("Deleted style '{}'", pending.style_name));
                        }
                        Err(err) => {
                            state.status_message = Some(format!(
                                "Failed to delete style '{}': {err}",
                                pending.style_name
                            ));
                        }
                    }
                    state.pending_delete = None;
                }
                if ui
                    .button(catalog.get("btn-cancel").unwrap_or("Cancel"))
                    .clicked()
                {
                    state.pending_delete = None;
                }
            });
        });
    }

    // 3. Import-from-script checklist panel (shown after native rfd pick, or with inline path
    //    fallback when `headless_import_fallback` is enabled for headless/test sessions).
    if state.import_panel.open {
        ui.group(|ui| {
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new(
                        catalog
                            .get("dlg-styles-import-title")
                            .unwrap_or("Import Styles from Script"),
                    )
                    .strong(),
                );
                if ui
                    .button(catalog.get("btn-close").unwrap_or("Close"))
                    .clicked()
                {
                    state.import_panel.open = false;
                }
            });
            if state.headless_import_fallback {
                ui.horizontal(|ui| {
                    let path_lbl = ui.label(
                        catalog
                            .get("dlg-styles-import-path")
                            .unwrap_or("Script path:"),
                    );
                    ui.add(
                        egui::TextEdit::singleline(&mut state.import_panel.source_path)
                            .desired_width(260.0),
                    )
                    .labelled_by(path_lbl.id);
                    if ui
                        .button(catalog.get("dlg-styles-import-load").unwrap_or("Load"))
                        .clicked()
                    {
                        let path = PathBuf::from(state.import_panel.source_path.trim());
                        if let Err(err) = state.load_import_script_file(&path) {
                            state.import_panel.status = Some(err);
                        }
                    }
                });
            }
            if !state.import_panel.loaded_styles.is_empty() {
                ui.horizontal(|ui| {
                    if ui
                        .button(catalog.get("dlg-styles-select-all").unwrap_or("Select All"))
                        .clicked()
                    {
                        state.import_panel.selected.fill(true);
                    }
                    if ui
                        .button(
                            catalog
                                .get("dlg-styles-select-none")
                                .unwrap_or("Select None"),
                        )
                        .clicked()
                    {
                        state.import_panel.selected.fill(false);
                    }
                    if ui
                        .button(
                            catalog
                                .get("dlg-styles-import-selected")
                                .unwrap_or("Import Selected"),
                        )
                        .clicked()
                        && let Some(act) = state.build_import_command(script)
                    {
                        action = act;
                    }
                });
                ScrollArea::vertical()
                    .id_salt("hlouis_style_import_list")
                    .max_height(100.0)
                    .show(ui, |ui| {
                        for (i, st) in state.import_panel.loaded_styles.iter().enumerate() {
                            if let Some(checked) = state.import_panel.selected.get_mut(i) {
                                ui.checkbox(
                                    checked,
                                    format!(
                                        "{} ({} {:.0}pt)",
                                        st.name(),
                                        st.fontname(),
                                        st.fontsize()
                                    ),
                                );
                            }
                        }
                    });
            }
            if let Some(ref msg) = state.import_panel.status {
                ui.small(msg);
            }
        });
        ui.separator();
    }

    // 4. Two side-by-side panels: Storage (Catalog) vs Current Script
    let script_styles: Vec<&AssStyle> = script.styles().collect();
    let usage = build_style_usage_map(script);
    let storage_len = state.active_catalog_ref().map_or(0, |c| c.styles.len());
    clamp_selection(&mut state.selected_storage, storage_len);
    clamp_selection(&mut state.selected_script, script_styles.len());

    ui.columns(2, |cols| {
        let mut count_buf = String::with_capacity(16);
        let mut hdr_buf = String::with_capacity(48);
        let mut row_buf = String::with_capacity(64);
        let mut size_buf = String::with_capacity(16);
        // Left column: Storage
        cols[0].group(|ui| {
            let _ = write!(count_buf, "{storage_len}");
            if !catalog.format_into(
                "dlg-styles-storage-heading",
                &[("count", &count_buf)],
                &mut hdr_buf,
            ) {
                hdr_buf.clear();
                let _ = write!(hdr_buf, "Storage ({storage_len})");
            }
            ui.label(RichText::new(hdr_buf.as_str()).strong());
            let mut clicked_storage: Option<usize> = None;
            let mut double_clicked_storage: Option<usize> = None;
            ScrollArea::vertical()
                .id_salt("hlouis_style_mgr_storage_scroll")
                .max_height(210.0)
                .show(ui, |ui| {
                    if let Some(cat) = state.active_catalog_ref() {
                        for (i, st) in cat.styles.iter().enumerate() {
                            let sel = state.selected_storage == Some(i);
                            row_buf.clear();
                            let _ = write!(
                                row_buf,
                                "{}  ({} {:.0}pt)",
                                st.name(),
                                st.fontname(),
                                st.fontsize()
                            );
                            let resp = ui.selectable_label(sel, row_buf.as_str());
                            if resp.clicked() {
                                clicked_storage = Some(i);
                            }
                            if resp.double_clicked() {
                                double_clicked_storage = Some(i);
                            }
                        }
                    }
                });
            if let Some(i) = clicked_storage {
                state.selected_storage = Some(i);
            }
            if let Some(i) = double_clicked_storage {
                state.selected_storage = Some(i);
                if let Some(cat) = state.active_catalog_ref()
                    && let Some(st) = cat.styles.get(i).cloned()
                {
                    action = StyleManagerUiAction::OpenStorageStyleEditor {
                        catalog_name: cat.name.clone(),
                        index: i,
                        style: st,
                    };
                }
            }

            let has_storage_sel = state.selected_storage.is_some_and(|i| i < storage_len);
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
                    && let Some(i) = state.selected_storage
                    && let Some(st) = state
                        .active_catalog_ref()
                        .and_then(|c| c.styles.get(i))
                        .cloned()
                {
                    match import_styles(script, std::slice::from_ref(&st), state.conflict_policy) {
                        Ok(command) => {
                            state.status_message =
                                Some(format!("Copied '{}' to current script.", st.name()));
                            action = StyleManagerUiAction::CommitScriptEdit {
                                description: format!("copy style '{}' to script", st.name()),
                                command,
                            };
                        }
                        Err(err) => {
                            state.status_message = Some(err.to_string());
                        }
                    }
                }
                if ui.button(catalog.get("btn-new").unwrap_or("New")).clicked()
                    && let Some(cat) = state.active_catalog_mut()
                {
                    let new_name = next_unique_style_name(
                        "StorageStyle",
                        cat.styles.iter().map(AssStyle::name),
                    );
                    let mut st = AssStyle::default();
                    st.set_name(new_name);
                    let idx = cat.styles.len();
                    cat.styles.push(st.clone());
                    let cat_name = cat.name.clone();
                    state.selected_storage = Some(idx);
                    state.persist_active_catalog();
                    action = StyleManagerUiAction::OpenStorageStyleEditor {
                        catalog_name: cat_name,
                        index: idx,
                        style: st,
                    };
                }
                if ui
                    .add_enabled(
                        has_storage_sel,
                        egui::Button::new(catalog.get("btn-edit").unwrap_or("Edit")),
                    )
                    .clicked()
                    && let Some(i) = state.selected_storage
                    && let Some(cat) = state.active_catalog_ref()
                    && let Some(st) = cat.styles.get(i).cloned()
                {
                    action = StyleManagerUiAction::OpenStorageStyleEditor {
                        catalog_name: cat.name.clone(),
                        index: i,
                        style: st,
                    };
                }
                if ui
                    .add_enabled(
                        has_storage_sel,
                        egui::Button::new(catalog.get("btn-copy").unwrap_or("Copy")),
                    )
                    .clicked()
                    && let Some(i) = state.selected_storage
                    && let Some(cat) = state.active_catalog_mut()
                    && let Some(src) = cat.styles.get(i).cloned()
                {
                    let base = format!("Copy of {}", src.name());
                    let new_name =
                        next_unique_style_name(&base, cat.styles.iter().map(AssStyle::name));
                    let mut cloned = src;
                    cloned.set_name(new_name);
                    cat.styles.push(cloned);
                    state.selected_storage = Some(cat.styles.len() - 1);
                    state.persist_active_catalog();
                }
                if ui
                    .add_enabled(
                        has_storage_sel,
                        egui::Button::new(catalog.get("btn-delete").unwrap_or("Delete")),
                    )
                    .clicked()
                    && let Some(i) = state.selected_storage
                    && let Some(cat) = state.active_catalog_mut()
                    && i < cat.styles.len()
                {
                    cat.styles.remove(i);
                    state.selected_storage = if cat.styles.is_empty() {
                        None
                    } else {
                        Some(i.min(cat.styles.len() - 1))
                    };
                    state.persist_active_catalog();
                }
            });

            // Compact reorder icon bar (Top / Up / Down / Bottom + Sort)
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 2.0;
                let storage_len_now = state.active_catalog_ref().map_or(0, |c| c.styles.len());
                let can_up = state.selected_storage.is_some_and(|i| i > 0);
                let can_down = state
                    .selected_storage
                    .is_some_and(|i| i + 1 < storage_len_now);
                if move_icon_button(
                    ui,
                    MoveIcon::Top,
                    can_up,
                    catalog.get("dlg-styles-move-top").unwrap_or("Move to Top"),
                ) && let Some(i) = state.selected_storage
                {
                    let _ = state.move_storage_style(i, 0);
                }
                if move_icon_button(
                    ui,
                    MoveIcon::Up,
                    can_up,
                    catalog.get("dlg-styles-move-up").unwrap_or("Move Up"),
                ) && let Some(i) = state.selected_storage
                {
                    let _ = state.move_storage_style(i, i - 1);
                }
                if move_icon_button(
                    ui,
                    MoveIcon::Down,
                    can_down,
                    catalog.get("dlg-styles-move-down").unwrap_or("Move Down"),
                ) && let Some(i) = state.selected_storage
                {
                    let _ = state.move_storage_style(i, i + 1);
                }
                if move_icon_button(
                    ui,
                    MoveIcon::Bottom,
                    can_down,
                    catalog
                        .get("dlg-styles-move-bottom")
                        .unwrap_or("Move to Bottom"),
                ) && let Some(i) = state.selected_storage
                    && storage_len_now > 0
                {
                    let _ = state.move_storage_style(i, storage_len_now - 1);
                }
                ui.add_space(4.0);
                if ui
                    .button(catalog.get("dlg-styles-sort").unwrap_or("Sort"))
                    .clicked()
                    && let Some(cat) = state.active_catalog_mut()
                {
                    cat.styles.sort_by_key(|a| a.name().to_lowercase());
                    state.persist_active_catalog();
                }
            });
        });

        // Right column: Current Script
        cols[1].group(|ui| {
            count_buf.clear();
            let _ = write!(count_buf, "{}", script_styles.len());
            if !catalog.format_into(
                "dlg-styles-script-heading",
                &[("count", &count_buf)],
                &mut hdr_buf,
            ) {
                hdr_buf.clear();
                let _ = write!(hdr_buf, "Current Script ({})", script_styles.len());
            }
            if state.second_sub_available {
                ui.horizontal(|ui| {
                    ui.label(RichText::new(hdr_buf.as_str()).strong());
                    ui.separator();
                    if ui
                        .selectable_label(
                            !state.target_second_sub,
                            catalog.get("dlg-styles-main-target").unwrap_or("Main"),
                        )
                        .clicked()
                        && state.target_second_sub
                    {
                        state.target_second_sub = false;
                        state.selected_script = None;
                    }
                    if ui
                        .selectable_label(
                            state.target_second_sub,
                            catalog.get("dlg-styles-second-target").unwrap_or("Second"),
                        )
                        .clicked()
                        && !state.target_second_sub
                    {
                        state.target_second_sub = true;
                        state.selected_script = None;
                    }
                });
            } else {
                ui.label(RichText::new(hdr_buf.as_str()).strong());
            }
            ScrollArea::vertical()
                .id_salt("hlouis_style_mgr_script_scroll")
                .max_height(210.0)
                .show(ui, |ui| {
                    for (i, st) in script_styles.iter().enumerate() {
                        let sel = state.selected_script == Some(i);
                        let used = usage.get(st.name()).copied().unwrap_or(0);
                        size_buf.clear();
                        let _ = write!(size_buf, "{:.0}", st.fontsize());
                        if used == 0 {
                            if !catalog.format_into(
                                "dlg-styles-row-unused",
                                &[
                                    ("name", st.name()),
                                    ("font", st.fontname()),
                                    ("size", &size_buf),
                                ],
                                &mut row_buf,
                            ) {
                                row_buf.clear();
                                let _ = write!(
                                    row_buf,
                                    "{}  ({} {}pt, unused)",
                                    st.name(),
                                    st.fontname(),
                                    size_buf
                                );
                            }
                        } else {
                            count_buf.clear();
                            let _ = write!(count_buf, "{used}");
                            if !catalog.format_into(
                                "dlg-styles-row-used",
                                &[
                                    ("name", st.name()),
                                    ("font", st.fontname()),
                                    ("size", &size_buf),
                                    ("count", &count_buf),
                                ],
                                &mut row_buf,
                            ) {
                                row_buf.clear();
                                let _ = write!(
                                    row_buf,
                                    "{}  ({} {}pt, {used} lines)",
                                    st.name(),
                                    st.fontname(),
                                    size_buf
                                );
                            }
                        }
                        let resp = ui.selectable_label(sel, row_buf.as_str());
                        if resp.clicked() {
                            state.selected_script = Some(i);
                        }
                        if resp.double_clicked() {
                            state.selected_script = Some(i);
                            action =
                                StyleManagerUiAction::OpenScriptStyleEditor(st.name().to_owned());
                        }
                    }
                });

            let has_script_sel = state
                .selected_script
                .is_some_and(|i| i < script_styles.len());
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
                    && let Some(i) = state.selected_script
                    && let Some(st) = script_styles.get(i)
                {
                    let name = st.name().to_owned();
                    let policy = state.conflict_policy;
                    if let Some(cat) = state.active_catalog_mut() {
                        let copied = cat.copy_from_script(script, Some(&[name.as_str()]), policy);
                        if copied > 0 {
                            state.persist_active_catalog();
                            state.status_message = Some(format!("Copied '{name}' to storage."));
                        } else {
                            state.status_message =
                                Some(format!("Skipped '{name}' (already in storage)."));
                        }
                    }
                }
                if ui.button(catalog.get("btn-new").unwrap_or("New")).clicked() {
                    let new_name =
                        next_unique_style_name("New Style", script_styles.iter().map(|s| s.name()));
                    let mut st = AssStyle::default();
                    st.set_name(new_name.clone());
                    let cmd = EditCommand::InsertStyle {
                        index: script_styles.len(),
                        style: Box::new(st),
                    };
                    state.selected_script = Some(script_styles.len());
                    action = StyleManagerUiAction::CommitScriptEdit {
                        description: format!("new style '{new_name}'"),
                        command: cmd,
                    };
                }
                if ui
                    .add_enabled(
                        has_script_sel,
                        egui::Button::new(catalog.get("btn-edit").unwrap_or("Edit")),
                    )
                    .clicked()
                    && let Some(i) = state.selected_script
                    && let Some(st) = script_styles.get(i)
                {
                    action = StyleManagerUiAction::OpenScriptStyleEditor(st.name().to_owned());
                }
                if ui
                    .add_enabled(
                        has_script_sel,
                        egui::Button::new(catalog.get("btn-copy").unwrap_or("Copy")),
                    )
                    .clicked()
                    && let Some(i) = state.selected_script
                    && let Some(st) = script_styles.get(i)
                {
                    match duplicate_style(script, st.name()) {
                        Ok(command) => {
                            state.status_message = Some(format!("Duplicated '{}'.", st.name()));
                            action = StyleManagerUiAction::CommitScriptEdit {
                                description: format!("duplicate style '{}'", st.name()),
                                command,
                            };
                        }
                        Err(err) => state.status_message = Some(err.to_string()),
                    }
                }
                if ui
                    .add_enabled(
                        has_script_sel,
                        egui::Button::new(catalog.get("btn-delete").unwrap_or("Delete")),
                    )
                    .clicked()
                    && let Some(i) = state.selected_script
                    && let Some(st) = script_styles.get(i)
                {
                    match prepare_delete_style(script, st.name()) {
                        Ok(plan) if plan.in_use_event_count > 0 => {
                            state.pending_delete = Some(PendingDeleteConfirm {
                                style_name: st.name().to_owned(),
                                in_use_count: plan.in_use_event_count,
                            });
                        }
                        Ok(plan) => {
                            state.status_message = Some(format!("Deleted '{}'.", st.name()));
                            action = StyleManagerUiAction::CommitScriptEdit {
                                description: format!("delete style '{}'", st.name()),
                                command: plan.command,
                            };
                        }
                        Err(err) => state.status_message = Some(err.to_string()),
                    }
                }
                if state.second_sub_available
                    && ui
                        .add_enabled(
                            has_script_sel,
                            egui::Button::new(
                                catalog
                                    .get("dlg-styles-copy-other")
                                    .unwrap_or("Copy style to the other subtitle"),
                            ),
                        )
                        .clicked()
                    && let Some(i) = state.selected_script
                    && let Some(st) = script_styles.get(i)
                {
                    let to_second = !state.target_second_sub;
                    let dest = if to_second { "second" } else { "main" };
                    state.status_message =
                        Some(format!("Copied '{}' to {dest} subtitle.", st.name()));
                    action = StyleManagerUiAction::CopyStyleToOther {
                        style: (*st).clone(),
                        to_second,
                    };
                }
            });

            // Compact reorder icon bar (Top / Up / Down / Bottom + Sort + Import from Script...)
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 2.0;
                let script_len = script_styles.len();
                let can_up = state.selected_script.is_some_and(|i| i > 0);
                let can_down = state.selected_script.is_some_and(|i| i + 1 < script_len);
                if move_icon_button(
                    ui,
                    MoveIcon::Top,
                    can_up,
                    catalog.get("dlg-styles-move-top").unwrap_or("Move to Top"),
                ) && let Some(i) = state.selected_script
                    && let Some(command) = move_script_style(script, i, 0)
                {
                    state.selected_script = Some(0);
                    action = StyleManagerUiAction::CommitScriptEdit {
                        description: "move style to top".to_owned(),
                        command,
                    };
                }
                if move_icon_button(
                    ui,
                    MoveIcon::Up,
                    can_up,
                    catalog.get("dlg-styles-move-up").unwrap_or("Move Up"),
                ) && let Some(i) = state.selected_script
                    && let Some(command) = move_script_style(script, i, i - 1)
                {
                    state.selected_script = Some(i - 1);
                    action = StyleManagerUiAction::CommitScriptEdit {
                        description: "move style up".to_owned(),
                        command,
                    };
                }
                if move_icon_button(
                    ui,
                    MoveIcon::Down,
                    can_down,
                    catalog.get("dlg-styles-move-down").unwrap_or("Move Down"),
                ) && let Some(i) = state.selected_script
                    && let Some(command) = move_script_style(script, i, i + 1)
                {
                    state.selected_script = Some(i + 1);
                    action = StyleManagerUiAction::CommitScriptEdit {
                        description: "move style down".to_owned(),
                        command,
                    };
                }
                if move_icon_button(
                    ui,
                    MoveIcon::Bottom,
                    can_down,
                    catalog
                        .get("dlg-styles-move-bottom")
                        .unwrap_or("Move to Bottom"),
                ) && let Some(i) = state.selected_script
                    && script_len > 0
                    && let Some(command) = move_script_style(script, i, script_len - 1)
                {
                    state.selected_script = Some(script_len - 1);
                    action = StyleManagerUiAction::CommitScriptEdit {
                        description: "move style to bottom".to_owned(),
                        command,
                    };
                }
                ui.add_space(4.0);
                if ui
                    .button(catalog.get("dlg-styles-sort").unwrap_or("Sort"))
                    .clicked()
                {
                    match sort_styles(script) {
                        Ok(command) => {
                            state.status_message = Some("Sorted script styles.".to_owned());
                            action = StyleManagerUiAction::CommitScriptEdit {
                                description: "sort styles".to_owned(),
                                command,
                            };
                        }
                        Err(err) => state.status_message = Some(err.to_string()),
                    }
                }
                ui.add_space(4.0);
                if ui
                    .button(
                        catalog
                            .get("dlg-styles-import-script")
                            .unwrap_or("Import from Script..."),
                    )
                    .clicked()
                {
                    if state.headless_import_fallback {
                        state.import_panel.open = !state.import_panel.open;
                    } else if let Some(path) = rfd::FileDialog::new()
                        .set_title("Import Styles from Script")
                        .add_filter("ASS Subtitles", &["ass"])
                        .pick_file()
                    {
                        match state.load_import_script_file(&path) {
                            Ok(_) => state.import_panel.open = true,
                            Err(err) => state.status_message = Some(err),
                        }
                    }
                }
            });
        });
    });

    if let Some(ref msg) = state.status_message {
        ui.add_space(4.0);
        ui.small(msg);
    }
    let close_lbl = catalog.get("btn-close").unwrap_or("Close");
    let help_lbl = catalog.get("btn-help").unwrap_or("Help");
    let [help_c, close_c] =
        ui_theme::dialog_footer_buttons(ui, [(help_lbl, true, false), (close_lbl, true, true)]);
    if help_c {
        action = StyleManagerUiAction::Help;
    } else if close_c {
        action = StyleManagerUiAction::Close;
    }

    action
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delete_active_catalog_surfaces_remove_file_error_instead_of_ignoring() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut state = StyleManagerState::with_storage_dir(dir.path().to_path_buf());
        assert!(state.create_catalog("Blocked"));
        // Replace Blocked.sty with a directory so fs::remove_file fails with an I/O error
        // (IsADirectory / PermissionDenied) on every platform.
        let sty_path = dir.path().join("Blocked.sty");
        let _ = fs::remove_file(&sty_path);
        fs::create_dir(&sty_path).expect("create blocking dir");

        assert!(
            !state.delete_active_catalog(),
            "delete must fail when removing the backing file fails"
        );
        let msg = state.status_message.as_deref().unwrap_or("");
        assert!(
            msg.contains("Failed to delete catalog file"),
            "expected surfaced error message, got: {msg}"
        );
        assert!(state.catalogs.iter().any(|c| c.name == "Blocked"));
    }

    #[test]
    fn styles_manager_renders_vietnamese_labels_without_english_leaks() {
        use egui_kittest::Harness;
        use egui_kittest::kittest::Queryable;
        use i18n_catalog::Locale;

        let cat_vi = Catalog::for_locale(Locale::Vi);
        let script = ScriptFile::new_default();
        let mut state = StyleManagerState::new_in_memory();
        let fonts = ui_theme::build_font_definitions(&ui_theme::FontConfig::default());
        let mut inited = false;
        let mut harness = Harness::builder()
            .with_size(Vec2::new(760.0, 440.0))
            .with_accessibility_check(false)
            .build_ui(move |ui| {
                if !inited {
                    ui.ctx().set_fonts(fonts.clone());
                    inited = true;
                }
                let _ = show_styles_manager(ui, &mut state, &script, &cat_vi);
            });
        harness.run();

        for expected in [
            "Bộ sưu tập:",
            "Tạo bộ mới",
            "Xóa bộ",
            "Khi trùng tên:",
            "Chép sang kịch bản >>",
            "<< Chép vào thư viện",
            "Sắp xếp",
        ] {
            assert!(
                harness.query_all_by_label(expected).next().is_some(),
                "missing Vietnamese label {expected:?} in Styles Manager"
            );
        }
        assert!(
            harness
                .query_all_by_value("Đổi tên (thêm hậu tố)")
                .next()
                .is_some(),
            "missing Vietnamese conflict policy value in Styles Manager"
        );
        for leaked in [
            "Catalog:",
            "New Catalog",
            "Delete Catalog",
            "On conflict:",
            "Rename (suffix)",
            "Copy to Script >>",
            "<< Copy to Storage",
            "Sort",
        ] {
            assert!(
                harness.query_all_by_label(leaked).next().is_none()
                    && harness.query_all_by_value(leaked).next().is_none(),
                "found English leak {leaked:?} in Vietnamese Styles Manager"
            );
        }
    }

    #[test]
    fn styles_manager_help_button_emits_help_action() {
        use egui_kittest::Harness;
        use egui_kittest::kittest::Queryable;
        use i18n_catalog::Locale;
        use std::cell::RefCell;
        use std::rc::Rc;

        let cat = Catalog::for_locale(Locale::En);
        let script = ScriptFile::new_default();
        let state = Rc::new(RefCell::new(StyleManagerState::new_in_memory()));
        let state_ui = state.clone();
        let emitted: Rc<RefCell<Option<StyleManagerUiAction>>> = Rc::new(RefCell::new(None));
        let emitted_ui = emitted.clone();
        let mut harness = Harness::builder()
            .with_size(Vec2::new(760.0, 440.0))
            .with_accessibility_check(false)
            .build_ui(move |ui| {
                let mut st = state_ui.borrow_mut();
                let act = show_styles_manager(ui, &mut st, &script, &cat);
                if !matches!(act, StyleManagerUiAction::None) {
                    *emitted_ui.borrow_mut() = Some(act);
                }
            });
        harness.run();
        harness.get_by_label("Help").click();
        harness.run();
        assert!(matches!(
            *emitted.borrow(),
            Some(StyleManagerUiAction::Help)
        ));
    }
}
