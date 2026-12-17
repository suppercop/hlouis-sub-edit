//! Full Aegisub 3.5.1 Styles Manager UI (`egui 0.37`) wired to [`styles_catalog`] (`.sty`
//! catalog storage + import from another `.ass` script via host-provided file dialog or inline
//! fallback panel) and
//! [`style_editor`] (duplicate, delete with in-use warning, sort, reorder top/up/down/bottom).

use ass_core::{AssStyle, EditCommand, ScriptFile};
#[cfg(test)]
use egui::Modifiers;
use egui::{Color32, Key, Pos2, RichText, Role, ScrollArea, Sense, Stroke, Ui, Vec2, WidgetInfo};
use i18n_catalog::{Catalog, Locale};
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use style_editor::{
    cmp_style_names, duplicate_style_with_prefix, prepare_delete_style, sort_styles,
};
use styles_catalog::{
    CatalogRevision, ConflictPolicy, StyleCatalog, StylesCatalogError, delete_catalog_checked,
    import_styles, list_catalogs, load_catalog_with_revision, normalize_style_schema,
    save_catalog_checked,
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

impl ScriptImportPanel {
    fn clear_preview(&mut self) {
        self.loaded_styles.clear();
        self.selected.clear();
        self.status = None;
    }
}

/// Full state for the Styles Manager dialog, owning loaded `.sty` catalogs and optional disk dir.
#[derive(Debug, Clone)]
#[allow(clippy::struct_excessive_bools)]
pub struct StyleManagerState {
    /// Directory where `<catalog>.sty` files are persisted (`None` = in-memory only).
    pub storage_dir: Option<PathBuf>,
    /// Loaded catalogs keyed by name in display order.
    pub catalogs: Vec<StyleCatalog>,
    /// A missing entry (including the unsaved Default) never authorizes replacement.
    disk_revisions: std::collections::HashMap<String, CatalogRevision>,
    /// Name of the active catalog shown in the Storage pane.
    pub active_catalog: String,
    /// Input buffer for creating a new catalog.
    pub new_catalog_name: String,
    /// Whether the "New storage name" prompt sub-panel is currently open.
    pub new_catalog_prompt_open: bool,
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
    /// When `true` (headless/tests), show an inline path + Load fallback.
    pub headless_import_fallback: bool,
    /// When `true`, clicking "Import from script..." sets [`Self::pending_import_browse`] for a
    /// host with a parent window handle instead of opening the inline path fallback panel.
    pub host_handles_import_browse: bool,
    /// Set to `true` when the user clicked "Import from script..." while [`Self::host_handles_import_browse`] is `true`.
    pub pending_import_browse: bool,
    /// Last status or error feedback shown in the dialog footer.
    pub status_message: Option<String>,
    /// Whether a second subtitle is open and available as a target.
    pub second_sub_available: bool,
    /// When `true` (and `second_sub_available` is `true`), the Current Script pane targets the second subtitle.
    pub target_second_sub: bool,
    /// Optional caller-supplied monotonic document revision for O(1) usage cache invalidation.
    /// When `None`, `script_style_usage_count` hashes all events directly.
    pub script_revision: Option<u64>,
    /// Revisions are local to the document, not unique across tabs or reopened scripts.
    script_document: Option<(bool, u64)>,
    /// Cached per-style event usage counts for hover tooltips.
    script_usage_cache: Option<ScriptStyleUsageCache>,
    pending_focus_storage: Option<usize>,
    pending_focus_script: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ScriptUsageKey {
    target_second_sub: bool,
    script_revision: Option<u64>,
    styles_len: usize,
    styles_hash: u64,
    events_len: usize,
    events_hash: u64,
}

#[derive(Debug, Clone)]
struct ScriptStyleUsageCache {
    key: ScriptUsageKey,
    counts_by_slot: Vec<usize>,
    style_slots: Vec<usize>,
}

impl Default for StyleManagerState {
    fn default() -> Self {
        Self::new_in_memory()
    }
}

fn is_windows_reserved_device_name(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or(name);
    let upper = stem.as_bytes();
    matches!(
        upper.len(),
        3 if upper.eq_ignore_ascii_case(b"CON")
            || upper.eq_ignore_ascii_case(b"PRN")
            || upper.eq_ignore_ascii_case(b"AUX")
            || upper.eq_ignore_ascii_case(b"NUL")
    ) || (upper.len() == 4
        && (upper[..3].eq_ignore_ascii_case(b"COM") || upper[..3].eq_ignore_ascii_case(b"LPT"))
        && matches!(upper[3], b'1'..=b'9'))
}

fn is_safe_catalog_name(name: &str) -> bool {
    let trimmed = name.trim();
    !trimmed.is_empty()
        && name != "."
        && name != ".."
        && !name.contains("..")
        && !name.ends_with('.')
        && !name.ends_with(' ')
        && !is_windows_reserved_device_name(trimmed)
        && !name.chars().any(|c| {
            c.is_control()
                || matches!(
                    c,
                    '/' | '\\' | '\0' | ':' | '*' | '?' | '"' | '<' | '>' | '|'
                )
        })
}

#[inline]
fn strip_star_style(s: &str) -> &str {
    if s.as_bytes().first() == Some(&b'*') {
        s.trim_start_matches('*')
    } else {
        s
    }
}

#[inline]
fn fnv_hash_str_ci(mut h: u64, s: &str) -> u64 {
    for &b in s.as_bytes() {
        h ^= u64::from(b.to_ascii_lowercase());
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

#[inline]
fn fnv_hash_u64(mut h: u64, v: u64) -> u64 {
    h ^= v;
    h.wrapping_mul(0x0100_0000_01b3)
}

#[inline]
fn fnv_hash_bytes(mut h: u64, bytes: &[u8]) -> u64 {
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

#[inline]
fn canonical_style_key(name: &str) -> String {
    strip_star_style(name).to_ascii_lowercase()
}

fn compute_script_usage_key(
    script: &ScriptFile,
    script_styles: &[&AssStyle],
    target_second_sub: bool,
    script_revision: Option<u64>,
) -> ScriptUsageKey {
    let mut styles_hash: u64 = 0xcbf2_9ce4_8422_2325;
    for st in script_styles {
        styles_hash = fnv_hash_str_ci(styles_hash, strip_star_style(st.name()));
        styles_hash = fnv_hash_u64(styles_hash, 0xFF);
    }
    let (events_len, events_hash) = if script_revision.is_some() {
        (0, 0)
    } else if let Some(ev_sec) = script.events_section() {
        let count = ev_sec.event_count();
        let mut h = fnv_hash_u64(0xcbf2_9ce4_8422_2325, count as u64);
        for ev in script.events() {
            h = fnv_hash_str_ci(h, ev.style());
            h = fnv_hash_u64(h, 0xFE);
            h = fnv_hash_bytes(h, ev.text().as_bytes());
            h = fnv_hash_u64(h, 0xFF);
        }
        (count, h)
    } else {
        (0, 0)
    };
    ScriptUsageKey {
        target_second_sub,
        script_revision,
        styles_len: script_styles.len(),
        styles_hash,
        events_len,
        events_hash,
    }
}

#[inline]
fn is_rnd_tag_slice(bytes: &[u8], after_r: usize, block_end: usize, in_t: bool) -> bool {
    let rest = &bytes[after_r..block_end];
    if !rest.starts_with(b"nd") {
        return false;
    }
    let mut idx = 2usize;
    if idx < rest.len() && matches!(rest[idx], b'x' | b'y' | b'z' | b's') {
        idx += 1;
    }
    match rest.get(idx).copied() {
        None | Some(b'\\' | b'+' | b'-' | b'.') => true,
        Some(b')') => in_t,
        Some(b) => b.is_ascii_digit() || b.is_ascii_whitespace(),
    }
}

fn visit_r_tag_names<F>(text: &str, mut visit: F)
where
    F: FnMut(&str),
{
    let bytes = text.as_bytes();
    let len = bytes.len();
    let mut pos = 0usize;
    while pos < len {
        let Some(rel_open) = bytes[pos..].iter().position(|&b| b == b'{') else {
            return;
        };
        let block_start = pos + rel_open + 1;
        let Some(rel_close) = bytes[block_start..].iter().position(|&b| b == b'}') else {
            return;
        };
        let block_end = block_start + rel_close;
        let mut i = block_start;
        let mut t_depth = 0u32;
        while i < block_end {
            let b = bytes[i];
            if b == b'\\' && i + 1 < block_end {
                let next = bytes[i + 1];
                if next == b'r' {
                    let name_start = i + 2;
                    if is_rnd_tag_slice(bytes, name_start, block_end, t_depth > 0) {
                        i = name_start + 2;
                        continue;
                    }
                    let mut name_end = name_start;
                    let mut inner_parens = 0u32;
                    while name_end < block_end {
                        let nb = bytes[name_end];
                        if nb == b'\\' {
                            break;
                        }
                        if t_depth > 0 {
                            if nb == b'(' {
                                inner_parens = inner_parens.saturating_add(1);
                            } else if nb == b')' {
                                if inner_parens == 0 {
                                    break;
                                }
                                inner_parens -= 1;
                            }
                        }
                        name_end += 1;
                    }
                    if name_end > name_start {
                        visit(&text[name_start..name_end]);
                    }
                    i = name_end;
                    continue;
                } else if next == b't' {
                    let mut j = i + 2;
                    while j < block_end && bytes[j].is_ascii_whitespace() {
                        j += 1;
                    }
                    if j < block_end && bytes[j] == b'(' {
                        t_depth = t_depth.saturating_add(1);
                        i = j + 1;
                        continue;
                    }
                }
                i += 1;
            } else if b == b'(' && t_depth > 0 {
                t_depth = t_depth.saturating_add(1);
                i += 1;
            } else if b == b')' && t_depth > 0 {
                t_depth -= 1;
                i += 1;
            } else {
                i += 1;
            }
        }
        pos = block_end + 1;
    }
}

fn build_script_style_usage_cache(
    script: &ScriptFile,
    script_styles: &[&AssStyle],
    key: ScriptUsageKey,
) -> ScriptStyleUsageCache {
    use std::collections::HashMap;
    let mut slot_by_key: HashMap<String, usize> = HashMap::with_capacity(script_styles.len());
    let mut style_slots = Vec::with_capacity(script_styles.len());
    let mut unique_count = 0usize;
    for st in script_styles {
        let canon = canonical_style_key(st.name());
        let slot = if let Some(&existing) = slot_by_key.get(&canon) {
            existing
        } else {
            let s = unique_count;
            unique_count += 1;
            slot_by_key.insert(canon, s);
            s
        };
        style_slots.push(slot);
    }

    let mut counts_by_slot = vec![0usize; unique_count];
    if unique_count > 0 {
        let mut seen_stamp = vec![0u32; unique_count];
        let mut stamp = 0u32;
        let mut scratch_key = String::with_capacity(64);
        let lookup_slot = |raw_name: &str, buf: &mut String| -> Option<usize> {
            let stripped = strip_star_style(raw_name);
            buf.clear();
            buf.push_str(stripped);
            buf.make_ascii_lowercase();
            slot_by_key.get(buf.as_str()).copied()
        };

        for ev in script.events() {
            stamp = stamp.wrapping_add(1);
            if stamp == 0 {
                seen_stamp.fill(0);
                stamp = 1;
            }
            if let Some(slot) = lookup_slot(ev.style(), &mut scratch_key) {
                seen_stamp[slot] = stamp;
                counts_by_slot[slot] += 1;
            }
            let txt = ev.text();
            if txt.as_bytes().windows(2).any(|w| w == b"\\r") {
                visit_r_tag_names(txt, |r_name| {
                    if let Some(slot) = lookup_slot(r_name, &mut scratch_key)
                        && seen_stamp[slot] != stamp
                    {
                        seen_stamp[slot] = stamp;
                        counts_by_slot[slot] += 1;
                    }
                });
            }
        }
    }

    ScriptStyleUsageCache {
        key,
        counts_by_slot,
        style_slots,
    }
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
            disk_revisions: std::collections::HashMap::new(),
            active_catalog: "Default".to_owned(),
            new_catalog_name: String::new(),
            new_catalog_prompt_open: false,
            selected_storage: Some(0),
            selected_script: Some(0),
            conflict_policy: ConflictPolicy::RenameWithSuffix,
            pending_delete: None,
            import_panel: ScriptImportPanel::default(),
            headless_import_fallback: false,
            host_handles_import_browse: false,
            pending_import_browse: false,
            status_message: None,
            second_sub_available: false,
            target_second_sub: false,
            script_revision: None,
            script_document: None,
            script_usage_cache: None,
            pending_focus_storage: None,
            pending_focus_script: None,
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
        self.reload_catalogs_from_disk_with(None);
    }

    /// Scans `storage_dir` for `.sty` catalogs and loads them, formatting any disk error through `catalog`.
    pub fn reload_catalogs_from_disk_localized(&mut self, catalog: &Catalog) {
        self.reload_catalogs_from_disk_with(Some(catalog));
    }

    fn reload_catalogs_from_disk_with(&mut self, catalog: Option<&Catalog>) {
        let Some(ref dir) = self.storage_dir else {
            return;
        };
        let names = match list_catalogs(dir) {
            Ok(names) => names,
            Err(err) => {
                let err_str = err.to_string();
                self.status_message = Some(fmt_catalog_1_opt(
                    catalog,
                    "dlg-styles-status-list-failed",
                    "err",
                    &err_str,
                    &format!("Failed to list style catalogs: {err_str}"),
                ));
                return;
            }
        };
        self.status_message = None;
        if names.is_empty() {
            self.catalogs = Self::new_in_memory().catalogs;
            self.disk_revisions.clear();
            self.active_catalog.clone_from(&self.catalogs[0].name);
            self.selected_storage = Some(0);
            return;
        }
        let mut loaded = Vec::with_capacity(names.len());
        let mut revisions = std::collections::HashMap::with_capacity(names.len());
        let mut first_load_err: Option<String> = None;
        for name in names {
            match load_catalog_with_revision(dir, &name) {
                Ok((cat, revision)) => {
                    revisions.insert(name, revision);
                    loaded.push(cat);
                }
                Err(err) => {
                    if first_load_err.is_none() {
                        let err_str = err.to_string();
                        first_load_err = Some(fmt_catalog_2_opt(
                            catalog,
                            "dlg-styles-status-load-failed",
                            "name",
                            &name,
                            "err",
                            &err_str,
                            &format!("Failed to load catalog '{name}': {err_str}"),
                        ));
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
            self.disk_revisions = revisions;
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

    /// Saves the currently active catalog to `storage_dir` if configured, returning `Err` and
    /// surfacing the reason into `status_message` on disk/validation failure.
    fn try_persist_active_catalog(&mut self, catalog: Option<&Catalog>) -> Result<(), String> {
        if let Some(idx) = self
            .catalogs
            .iter()
            .position(|c| c.name == self.active_catalog)
        {
            self.persist_catalog_at(idx, catalog)?;
        }
        Ok(())
    }

    fn persist_catalog_at(&mut self, idx: usize, catalog: Option<&Catalog>) -> Result<(), String> {
        let Some(dir) = &self.storage_dir else {
            return Ok(());
        };
        let cat = &self.catalogs[idx];
        match save_catalog_checked(dir, cat, self.disk_revisions.get(&cat.name)) {
            Ok(revision) => {
                self.disk_revisions.insert(cat.name.clone(), revision);
                Ok(())
            }
            Err(err) => {
                let msg = catalog_save_error(catalog, &cat.name, &err);
                self.status_message = Some(msg.clone());
                Err(msg)
            }
        }
    }

    /// Saves the currently active catalog to `storage_dir` if configured.
    pub fn persist_active_catalog(&mut self) {
        let _ = self.try_persist_active_catalog(None);
    }

    /// Updates a style in `catalog_name` at `index` (called after Style Editor saves a storage edit),
    /// rejecting duplicate style names and surfacing disk write errors in `status_message`.
    ///
    /// # Errors
    /// Returns an error string if the catalog/index is missing, `style` collides with another
    /// style in the same catalog, or persisting the `.sty` file fails.
    pub fn try_update_storage_style(
        &mut self,
        catalog_name: &str,
        index: usize,
        style: AssStyle,
    ) -> Result<(), String> {
        self.try_update_storage_style_with(catalog_name, index, style, None)
    }

    /// Localized variant of [`Self::try_update_storage_style`] formatting error messages through `catalog`.
    ///
    /// # Errors
    /// Returns a localized error string if the catalog/index is missing, `style` collides with
    /// another style in the same catalog, or persisting the `.sty` file fails.
    pub fn try_update_storage_style_localized(
        &mut self,
        catalog_name: &str,
        index: usize,
        style: AssStyle,
        catalog: &Catalog,
    ) -> Result<(), String> {
        self.try_update_storage_style_with(catalog_name, index, style, Some(catalog))
    }

    fn try_update_storage_style_with(
        &mut self,
        catalog_name: &str,
        index: usize,
        style: AssStyle,
        catalog: Option<&Catalog>,
    ) -> Result<(), String> {
        let Some(cat_idx) = self.catalogs.iter().position(|c| c.name == catalog_name) else {
            let msg = fmt_catalog_1_opt(
                catalog,
                "dlg-styles-status-catalog-not-found",
                "name",
                catalog_name,
                &format!("Catalog '{catalog_name}' not found."),
            );
            self.status_message = Some(msg.clone());
            return Err(msg);
        };
        if index >= self.catalogs[cat_idx].styles.len() {
            let idx_str = index.to_string();
            let msg = fmt_catalog_2_opt(
                catalog,
                "dlg-styles-status-index-out-of-range",
                "index",
                &idx_str,
                "name",
                catalog_name,
                &format!("Style index {index} out of range in '{catalog_name}'."),
            );
            self.status_message = Some(msg.clone());
            return Err(msg);
        }
        let target_key = strip_star_style(style.name().trim());
        let has_dup = self.catalogs[cat_idx]
            .styles
            .iter()
            .enumerate()
            .any(|(i, existing)| {
                i != index && strip_star_style(existing.name()).eq_ignore_ascii_case(target_key)
            });
        if has_dup {
            let msg = fmt_catalog_2_opt(
                catalog,
                "dlg-styles-status-duplicate-style",
                "style",
                style.name(),
                "name",
                catalog_name,
                &format!(
                    "Style '{}' already exists in catalog '{catalog_name}'.",
                    style.name()
                ),
            );
            self.status_message = Some(msg.clone());
            return Err(msg);
        }

        let prev = std::mem::replace(
            &mut self.catalogs[cat_idx].styles[index],
            normalize_style_schema(style),
        );
        if let Err(err) = self.persist_catalog_at(cat_idx, catalog) {
            self.catalogs[cat_idx].styles[index] = prev;
            return Err(err);
        }
        Ok(())
    }

    /// Updates a style in `catalog_name` at `index` (called after Style Editor saves a storage edit).
    pub fn update_storage_style(&mut self, catalog_name: &str, index: usize, style: AssStyle) {
        let _ = self.try_update_storage_style(catalog_name, index, style);
    }

    /// Reorders a style inside the active storage catalog from `from` to `to`.
    pub fn move_storage_style(&mut self, from: usize, to: usize) -> bool {
        self.move_storage_style_with_catalog(from, to, None)
    }

    fn move_storage_style_with_catalog(
        &mut self,
        from: usize,
        to: usize,
        catalog: Option<&Catalog>,
    ) -> bool {
        let Some(cat) = self.active_catalog_mut() else {
            return false;
        };
        if from >= cat.styles.len() || to >= cat.styles.len() || from == to {
            return false;
        }
        let item = cat.styles.remove(from);
        cat.styles.insert(to, item);
        let prev_sel = self.selected_storage;
        self.selected_storage = Some(to);
        if self.try_persist_active_catalog(catalog).is_err() {
            if let Some(cat) = self.active_catalog_mut() {
                let rollback = cat.styles.remove(to);
                cat.styles.insert(from, rollback);
            }
            self.selected_storage = prev_sel;
            return false;
        }
        true
    }

    /// Creates a new catalog named `name` (if valid, non-empty, and not duplicate) and activates it.
    pub fn create_catalog(&mut self, name: &str) -> bool {
        self.create_catalog_with_catalog(name, None)
    }

    fn create_catalog_with_catalog(&mut self, name: &str, catalog: Option<&Catalog>) -> bool {
        let clean = name.trim();
        if !is_safe_catalog_name(clean) {
            self.status_message = Some(fmt_catalog_1_opt(
                catalog,
                "dlg-styles-status-invalid-catalog",
                "name",
                clean,
                &format!("Invalid catalog name '{clean}'."),
            ));
            return false;
        }
        if self
            .catalogs
            .iter()
            .any(|c| c.name.eq_ignore_ascii_case(clean))
        {
            self.status_message = Some(fmt_catalog_1_opt(
                catalog,
                "dlg-styles-status-duplicate-catalog",
                "name",
                clean,
                &format!("Catalog '{clean}' already exists."),
            ));
            return false;
        }
        let cat = StyleCatalog::new(clean);
        if let Some(dir) = &self.storage_dir {
            match save_catalog_checked(dir, &cat, None) {
                Ok(revision) => {
                    self.disk_revisions.insert(clean.to_owned(), revision);
                }
                Err(err) => {
                    self.status_message = Some(catalog_save_error(catalog, clean, &err));
                    return false;
                }
            }
        }
        self.catalogs.push(cat);
        clean.clone_into(&mut self.active_catalog);
        self.selected_storage = None;
        self.status_message = Some(fmt_catalog_1_opt(
            catalog,
            "dlg-styles-status-created-catalog",
            "name",
            clean,
            &format!("Created catalog '{clean}'"),
        ));
        true
    }

    /// Deletes the active catalog (refusing if it is the only catalog left).
    pub fn delete_active_catalog(&mut self) -> bool {
        self.delete_active_catalog_with_catalog(None)
    }

    fn delete_active_catalog_with_catalog(&mut self, catalog: Option<&Catalog>) -> bool {
        if self.catalogs.len() <= 1 {
            self.status_message = Some(tr_opt(
                catalog,
                "dlg-styles-status-cannot-delete-last",
                "Cannot delete the last style catalog.",
            ));
            return false;
        }
        let name = self.active_catalog.clone();
        if let Some(dir) = &self.storage_dir
            && let Some(revision) = self.disk_revisions.get(&name)
            && let Err(err) = delete_catalog_checked(dir, &name, revision)
        {
            let path_disp = dir.join(format!("{name}.sty")).display().to_string();
            self.status_message = Some(if matches!(err, StylesCatalogError::Conflict) {
                catalog_save_error(catalog, &name, &err)
            } else {
                let err_str = err.to_string();
                fmt_catalog_2_opt(
                    catalog,
                    "dlg-styles-status-delete-catalog-failed",
                    "path",
                    &path_disp,
                    "err",
                    &err_str,
                    &format!("Failed to delete catalog file '{path_disp}': {err_str}"),
                )
            });
            return false;
        }
        self.disk_revisions.remove(&name);
        self.catalogs.retain(|c| c.name != name);
        if let Some(first) = self.catalogs.first() {
            self.active_catalog = first.name.clone();
            self.selected_storage = if first.styles.is_empty() {
                None
            } else {
                Some(0)
            };
        }
        self.status_message = Some(fmt_catalog_1_opt(
            catalog,
            "dlg-styles-status-deleted-catalog",
            "name",
            &name,
            &format!("Deleted catalog '{name}'"),
        ));
        true
    }

    /// Loads styles from an external `.ass` file on disk into `import_panel`, auto-detecting
    /// non-UTF-8 encodings (Shift-JIS, Windows-1258, UTF-16, etc.).
    ///
    /// # Errors
    /// Returns an error message if `path` cannot be read or decoded.
    pub fn load_import_script_file(&mut self, path: &Path) -> Result<usize, String> {
        self.load_import_script_file_with_catalog(path, None)
    }

    /// Loads styles from an external `.ass` file on disk into `import_panel`, localizing status
    /// messages via `catalog` when provided.
    ///
    /// # Errors
    /// Returns an error message if `path` cannot be read or decoded.
    pub fn load_import_script_file_with_catalog(
        &mut self,
        path: &Path,
        catalog: Option<&Catalog>,
    ) -> Result<usize, String> {
        self.import_panel.clear_preview();
        self.import_panel.source_path = path.display().to_string();
        let path_disp = &self.import_panel.source_path;
        let bytes = fs::read(path).map_err(|e| {
            fmt_catalog_2_opt(
                catalog,
                "err-read-file",
                "path",
                path_disp,
                "error",
                &e.to_string(),
                &format!("Cannot read file {path_disp}: {e}"),
            )
        })?;
        let (raw, encoding) = ass_core::decode_bytes_cow(&bytes);
        if encoding.had_errors {
            return Err(fmt_catalog_2_opt(
                catalog,
                "dlg-styles-status-decode-import",
                "path",
                path_disp,
                "encoding",
                encoding.name,
                &format!(
                    "Cannot import styles from {path_disp}: invalid {} data.",
                    encoding.name
                ),
            ));
        }
        let parsed = ass_core::parse_ass(&raw).value;
        let styles: Vec<AssStyle> = parsed
            .styles()
            .cloned()
            .map(normalize_style_schema)
            .collect();
        let count = styles.len();
        let count_s = count.to_string();
        self.import_panel.selected = vec![true; count];
        self.import_panel.loaded_styles = styles;
        self.import_panel.status = Some(fmt_catalog_2_opt(
            catalog,
            "dlg-styles-status-loaded-import",
            "count",
            &count_s,
            "path",
            path_disp,
            &format!("Loaded {count} style(s) from {path_disp}"),
        ));
        Ok(count)
    }

    /// Builds an atomic [`EditCommand`] importing the checked styles from `import_panel` into `script`.
    pub fn build_import_command(&mut self, script: &ScriptFile) -> Option<StyleManagerUiAction> {
        self.build_import_command_with_catalog(script, None)
    }

    fn build_import_command_with_catalog(
        &mut self,
        script: &ScriptFile,
        catalog: Option<&Catalog>,
    ) -> Option<StyleManagerUiAction> {
        let chosen: Vec<AssStyle> = self
            .import_panel
            .loaded_styles
            .iter()
            .zip(self.import_panel.selected.iter())
            .filter_map(|(st, &sel)| if sel { Some(st.clone()) } else { None })
            .collect();
        if chosen.is_empty() {
            self.import_panel.status = Some(tr_opt(
                catalog,
                "dlg-styles-status-select-import",
                "Select at least one style to import.",
            ));
            return None;
        }
        match prepare_import(script, &chosen, self.conflict_policy, catalog) {
            Ok((command, count)) => {
                let count_s = count.to_string();
                self.import_panel.open = false;
                self.status_message = Some(fmt_catalog_1_opt(
                    catalog,
                    "dlg-styles-status-imported",
                    "count",
                    &count_s,
                    &format!("Imported {count} style(s) from script."),
                ));
                Some(StyleManagerUiAction::CommitScriptEdit {
                    description: format!("import {count} style(s)"),
                    command,
                })
            }
            Err(err) => {
                self.import_panel.status = Some(err);
                None
            }
        }
    }

    /// Bind pending confirmations and usage counts to the script supplied for this frame.
    pub fn bind_script_document(&mut self, instance_id: u64, revision: u64) {
        let target = (self.target_second_sub, instance_id);
        if self.script_document != Some(target) {
            if self.script_document.is_some() {
                self.selected_script = None;
            }
            self.script_document = Some(target);
            self.script_usage_cache = None;
            self.pending_delete = None;
        } else if self.script_revision != Some(revision) {
            self.pending_delete = None;
        }
        self.script_revision = Some(revision);
    }

    /// Returns cached line usage count for script style `style_idx` (counting `*Style` prefix
    /// variants and inline `\r<Style>` overrides), recomputing once per script/styles change.
    pub fn script_style_usage_count(
        &mut self,
        script: &ScriptFile,
        script_styles: &[&AssStyle],
        style_idx: usize,
    ) -> usize {
        let key = compute_script_usage_key(
            script,
            script_styles,
            self.target_second_sub,
            self.script_revision,
        );
        let cache_hit = self
            .script_usage_cache
            .as_ref()
            .is_some_and(|c| c.key == key && c.style_slots.len() == script_styles.len());
        if !cache_hit {
            let built = build_script_style_usage_cache(script, script_styles, key);
            self.script_usage_cache = Some(built);
        }
        let Some(ref cache) = self.script_usage_cache else {
            return 0;
        };
        let Some(&slot) = cache.style_slots.get(style_idx) else {
            return 0;
        };
        cache.counts_by_slot.get(slot).copied().unwrap_or(0)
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
    Up,
    Down,
    Top,
    Bottom,
    SortAlpha,
}

fn paint_sort_alpha_icon(p: &egui::Painter, c: Pos2, fg: Color32, stroke: Stroke) {
    let ax = c.x - 4.2;
    p.line_segment([Pos2::new(ax, c.y - 5.5), Pos2::new(ax, c.y + 5.0)], stroke);
    p.line_segment(
        [Pos2::new(ax - 2.4, c.y + 2.2), Pos2::new(ax, c.y + 5.2)],
        stroke,
    );
    p.line_segment(
        [Pos2::new(ax + 2.4, c.y + 2.2), Pos2::new(ax, c.y + 5.2)],
        stroke,
    );
    let lx = c.x + 2.6;
    let thin = Stroke::new(1.2, fg);
    p.line_segment(
        [Pos2::new(lx - 2.3, c.y - 1.0), Pos2::new(lx, c.y - 6.0)],
        thin,
    );
    p.line_segment(
        [Pos2::new(lx, c.y - 6.0), Pos2::new(lx + 2.3, c.y - 1.0)],
        thin,
    );
    p.line_segment(
        [
            Pos2::new(lx - 1.4, c.y - 2.7),
            Pos2::new(lx + 1.4, c.y - 2.7),
        ],
        thin,
    );
    p.line_segment(
        [
            Pos2::new(lx - 2.2, c.y + 1.2),
            Pos2::new(lx + 2.2, c.y + 1.2),
        ],
        thin,
    );
    p.line_segment(
        [
            Pos2::new(lx + 2.2, c.y + 1.2),
            Pos2::new(lx - 2.2, c.y + 5.8),
        ],
        thin,
    );
    p.line_segment(
        [
            Pos2::new(lx - 2.2, c.y + 5.8),
            Pos2::new(lx + 2.2, c.y + 5.8),
        ],
        thin,
    );
}

fn paint_move_icon(p: &egui::Painter, c: Pos2, icon: MoveIcon, fg: Color32) {
    let stroke = Stroke::new(1.4, fg);
    match icon {
        MoveIcon::Top => {
            p.line_segment(
                [
                    Pos2::new(c.x - 5.0, c.y - 5.0),
                    Pos2::new(c.x + 5.0, c.y - 5.0),
                ],
                stroke,
            );
            p.add(egui::Shape::convex_polygon(
                vec![
                    Pos2::new(c.x, c.y - 2.5),
                    Pos2::new(c.x - 4.8, c.y + 4.5),
                    Pos2::new(c.x + 4.8, c.y + 4.5),
                ],
                fg,
                Stroke::NONE,
            ));
        }
        MoveIcon::Up => {
            p.add(egui::Shape::convex_polygon(
                vec![
                    Pos2::new(c.x, c.y - 4.2),
                    Pos2::new(c.x - 5.0, c.y + 3.8),
                    Pos2::new(c.x + 5.0, c.y + 3.8),
                ],
                fg,
                Stroke::NONE,
            ));
        }
        MoveIcon::Down => {
            p.add(egui::Shape::convex_polygon(
                vec![
                    Pos2::new(c.x, c.y + 4.2),
                    Pos2::new(c.x - 5.0, c.y - 3.8),
                    Pos2::new(c.x + 5.0, c.y - 3.8),
                ],
                fg,
                Stroke::NONE,
            ));
        }
        MoveIcon::Bottom => {
            p.add(egui::Shape::convex_polygon(
                vec![
                    Pos2::new(c.x, c.y + 2.5),
                    Pos2::new(c.x - 4.8, c.y - 4.5),
                    Pos2::new(c.x + 4.8, c.y - 4.5),
                ],
                fg,
                Stroke::NONE,
            ));
            p.line_segment(
                [
                    Pos2::new(c.x - 5.0, c.y + 5.0),
                    Pos2::new(c.x + 5.0, c.y + 5.0),
                ],
                stroke,
            );
        }
        MoveIcon::SortAlpha => paint_sort_alpha_icon(p, c, fg, stroke),
    }
}

/// Square 28x28 vector-painted reorder/sort button (zero Unicode glyphs).
fn move_icon_button(ui: &mut Ui, icon: MoveIcon, enabled: bool, tooltip: &str) -> bool {
    let sense = if enabled {
        Sense::click()
    } else {
        Sense::hover()
    };
    let (raw_rect, resp) = ui.allocate_exact_size(Vec2::splat(28.0), sense);
    let ppp = ui.ctx().pixels_per_point().clamp(0.5, 16.0);
    let rect = ui_theme::snap_rect_px(raw_rect, ppp);
    resp.widget_info(|| WidgetInfo::labeled(Role::Button, enabled, tooltip));
    let visuals = if enabled {
        ui.style().interact(&resp)
    } else {
        &ui.style().visuals.widgets.noninteractive
    };
    let p = ui.painter();
    p.rect_filled(rect, 3.0, visuals.bg_fill);
    p.rect_stroke(rect, 3.0, visuals.bg_stroke, egui::StrokeKind::Inside);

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
    paint_move_icon(p, rect.center(), icon, fg);
    resp.on_hover_text(tooltip).clicked() && enabled
}

fn next_unique_style_name<'a, I>(base: &str, existing: I) -> String
where
    I: IntoIterator<Item = &'a str>,
{
    let set: std::collections::HashSet<String> =
        existing.into_iter().map(canonical_style_key).collect();
    if !set.contains(&canonical_style_key(base)) {
        return base.to_owned();
    }
    let mut n = 1usize;
    loop {
        let cand = format!("{base} {n}");
        if !set.contains(&canonical_style_key(&cand)) {
            return cand;
        }
        n += 1;
    }
}

fn clamp_selection(sel: &mut Option<usize>, len: usize) {
    if let Some(idx) = *sel
        && idx >= len
    {
        *sel = if len == 0 { None } else { Some(len - 1) };
    }
}

fn create_catalog_from_input(state: &mut StyleManagerState, catalog: &Catalog) {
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
    if state.create_catalog_with_catalog(&name, Some(catalog)) {
        state.new_catalog_name.clear();
        state.new_catalog_prompt_open = false;
    }
}

fn render_new_catalog_prompt(
    ui: &mut Ui,
    state: &mut StyleManagerState,
    catalog: &Catalog,
    popup_was_open: bool,
) {
    ui.add_space(4.0);
    crate::hud::cyber_card_visuals(
        ui,
        catalog
            .get("dlg-styles-new-catalog-title")
            .unwrap_or("New storage name"),
        |ui| {
            ui.small(
                catalog
                    .get("dlg-styles-new-catalog-prompt")
                    .unwrap_or("Enter name for the new style storage:"),
            );
            ui.horizontal(|ui| {
                let prompt_id = ui.make_persistent_id("hlouis_new_catalog_name_input");
                let te_resp = ui.add(
                    egui::TextEdit::singleline(&mut state.new_catalog_name)
                        .id(prompt_id)
                        .hint_text(
                            catalog
                                .get("dlg-styles-new-catalog-hint")
                                .unwrap_or("New catalog..."),
                        )
                        .desired_width(240.0),
                );
                if ui.is_enabled()
                    && !popup_was_open
                    && !te_resp.has_focus()
                    && ui.ctx().memory(|m| m.focused().is_none())
                {
                    te_resp.request_focus();
                }
                let enter_ok = te_resp.has_focus()
                    && ui_theme::modal::consume_dialog_key(ui, popup_was_open, Key::Enter);
                let esc_cancel =
                    ui_theme::modal::consume_dialog_key(ui, popup_was_open, Key::Escape);
                if ui.button(catalog.get("btn-ok").unwrap_or("OK")).clicked() || enter_ok {
                    create_catalog_from_input(state, catalog);
                }
                if ui
                    .button(catalog.get("btn-cancel").unwrap_or("Cancel"))
                    .clicked()
                    || esc_cancel
                {
                    state.new_catalog_name.clear();
                    state.new_catalog_prompt_open = false;
                }
            });
        },
    );
}

fn conflict_label(catalog: &Catalog, policy: ConflictPolicy) -> &str {
    match policy {
        ConflictPolicy::Overwrite => catalog
            .get("dlg-styles-conflict-overwrite")
            .unwrap_or("Overwrite"),
        ConflictPolicy::RenameWithSuffix => catalog
            .get("dlg-styles-conflict-rename")
            .unwrap_or("Rename with suffix"),
        ConflictPolicy::Skip => catalog.get("dlg-styles-conflict-skip").unwrap_or("Skip"),
    }
}

fn render_catalog_group(
    ui: &mut Ui,
    state: &mut StyleManagerState,
    catalog: &Catalog,
    popup_was_open: bool,
) {
    let grp_title = catalog
        .get("dlg-styles-catalog-group")
        .unwrap_or("Catalog of available storages");
    crate::hud::cyber_card_visuals(ui, grp_title, |ui| {
        let avail_w = ui.available_width().max(260.0);
        ui.set_min_width(avail_w);
        let btn_w = 84.0_f32;
        let btn_h = 24.0_f32;
        let gap = ui.spacing().item_spacing.x;
        let combo_w = (avail_w - btn_w * 2.0 - gap * 2.0 - 2.0).floor().max(120.0);
        ui.horizontal(|ui| {
            let mut switched_catalog: Option<String> = None;
            let mut reload = false;
            egui::ComboBox::from_id_salt("hlouis_style_mgr_catalog")
                .width(combo_w)
                .selected_text(&state.active_catalog)
                .show_ui(ui, |ui| {
                    for cat in &state.catalogs {
                        let selected = state.active_catalog == cat.name;
                        if ui.selectable_label(selected, &cat.name).clicked() && !selected {
                            switched_catalog = Some(cat.name.clone());
                        }
                    }
                    if state.storage_dir.is_some() {
                        ui.separator();
                        reload = ui
                            .button(
                                catalog
                                    .get("dlg-styles-reload")
                                    .unwrap_or("Reload catalogs"),
                            )
                            .clicked();
                    }
                });
            if reload {
                state.reload_catalogs_from_disk_localized(catalog);
            } else if let Some(new_active) = switched_catalog {
                state.active_catalog = new_active;
                state.selected_storage = state
                    .active_catalog_ref()
                    .and_then(|c| if c.styles.is_empty() { None } else { Some(0) });
            }

            if ui
                .add_sized(
                    Vec2::new(btn_w, btn_h),
                    egui::Button::new(catalog.get("btn-new").unwrap_or("New")),
                )
                .clicked()
            {
                state.new_catalog_name.clear();
                state.new_catalog_prompt_open = true;
            }
            if ui
                .add_enabled_ui(!state.catalogs.is_empty(), |ui| {
                    ui.add_sized(
                        Vec2::new(btn_w, btn_h),
                        egui::Button::new(catalog.get("btn-delete").unwrap_or("Delete")),
                    )
                })
                .inner
                .clicked()
            {
                let _ = state.delete_active_catalog_with_catalog(Some(catalog));
            }
        });

        if state.new_catalog_prompt_open {
            render_new_catalog_prompt(ui, state, catalog, popup_was_open);
        }

        ui.add_space(3.0);
        ui.horizontal(|ui| {
            let pol_lbl = ui.label(
                catalog
                    .get("dlg-styles-on-conflict")
                    .unwrap_or("On conflict:"),
            );
            egui::ComboBox::from_id_salt("hlouis_style_mgr_conflict_policy")
                .selected_text(conflict_label(catalog, state.conflict_policy))
                .width((avail_w - pol_lbl.rect.width() - gap * 2.0).clamp(130.0, 220.0))
                .show_ui(ui, |ui| {
                    for pol in [
                        ConflictPolicy::RenameWithSuffix,
                        ConflictPolicy::Overwrite,
                        ConflictPolicy::Skip,
                    ] {
                        let _ = ui.selectable_value(
                            &mut state.conflict_policy,
                            pol,
                            conflict_label(catalog, pol),
                        );
                    }
                })
                .response
                .labelled_by(pol_lbl.id);
        });
    });
}

#[derive(Clone, Copy)]
enum ListNavResult {
    None,
    Moved(usize),
    ActivateEdit(usize),
    Delete(usize),
}

fn handle_list_nav_keys(
    ui: &Ui,
    selected: &mut Option<usize>,
    len: usize,
    list_focused: bool,
    guard_ok: bool,
) -> ListNavResult {
    if !list_focused || !guard_ok || len == 0 || ui.ctx().text_edit_focused() {
        return ListNavResult::None;
    }
    if ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, Key::ArrowDown)) {
        let next = selected.map_or(0, |idx| (idx + 1).min(len - 1));
        *selected = Some(next);
        ui.ctx().request_repaint();
        return ListNavResult::Moved(next);
    }
    if ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, Key::ArrowUp)) {
        let prev = selected.map_or(0, |idx| idx.saturating_sub(1));
        *selected = Some(prev);
        ui.ctx().request_repaint();
        return ListNavResult::Moved(prev);
    }
    if ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, Key::Enter))
        && let Some(idx) = *selected
        && idx < len
    {
        return ListNavResult::ActivateEdit(idx);
    }
    if ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, Key::Delete))
        && let Some(idx) = *selected
        && idx < len
    {
        return ListNavResult::Delete(idx);
    }
    ListNavResult::None
}

fn localized_new_style_base(catalog: &Catalog) -> &'static str {
    match catalog.locale() {
        Locale::Vi => "Style mới",
        Locale::En => "New Style",
    }
}

fn localized_new_storage_style_base(catalog: &Catalog) -> &'static str {
    match catalog.locale() {
        Locale::Vi => "Style lưu trữ",
        Locale::En => "StorageStyle",
    }
}

fn localized_copy_prefix(catalog: &Catalog) -> &'static str {
    match catalog.locale() {
        Locale::Vi => "Bản sao của",
        Locale::En => "Copy of",
    }
}

fn localized_copy_style_base(catalog: &Catalog, src_name: &str) -> String {
    format!("{} {src_name}", localized_copy_prefix(catalog))
}

fn delete_storage_style_at(state: &mut StyleManagerState, i: usize, catalog: &Catalog) {
    let Some(cat) = state.active_catalog_mut() else {
        return;
    };
    if i >= cat.styles.len() {
        return;
    }
    let removed = cat.styles.remove(i);
    let prev_sel = state.selected_storage;
    if state.try_persist_active_catalog(Some(catalog)).is_err() {
        if let Some(cat_mut) = state.active_catalog_mut() {
            cat_mut.styles.insert(i, removed);
        }
        state.selected_storage = prev_sel;
    } else {
        let new_len = state.active_catalog_ref().map_or(0, |c| c.styles.len());
        state.selected_storage = if new_len == 0 {
            None
        } else {
            Some(i.min(new_len - 1))
        };
    }
}

fn delete_script_style_named(
    state: &mut StyleManagerState,
    script: &ScriptFile,
    style_name: &str,
    catalog: &Catalog,
    action: &mut StyleManagerUiAction,
) {
    match prepare_delete_style(script, style_name) {
        Ok(plan) if plan.in_use_event_count > 0 => {
            state.pending_delete = Some(PendingDeleteConfirm {
                style_name: style_name.to_owned(),
                in_use_count: plan.in_use_event_count,
            });
        }
        Ok(plan) => {
            state.status_message = Some(fmt_catalog_1(
                catalog,
                "dlg-styles-status-deleted",
                "name",
                style_name,
                &format!("Deleted '{style_name}'."),
            ));
            *action = StyleManagerUiAction::CommitScriptEdit {
                description: format!("delete style '{style_name}'"),
                command: plan.command,
            };
        }
        Err(err) => state.status_message = Some(err.to_string()),
    }
}

#[allow(clippy::too_many_lines)]
fn render_storage_group(
    ui: &mut Ui,
    state: &mut StyleManagerState,
    script: &ScriptFile,
    catalog: &Catalog,
    nav_guard_ok: bool,
    action: &mut StyleManagerUiAction,
) {
    let storage_title = catalog.get("dlg-styles-storage-plain").unwrap_or("Storage");
    crate::hud::cyber_card_visuals(ui, storage_title, |ui| {
        let pane_w = ui.available_width().max(180.0);
        ui.set_min_width(pane_w);
        let storage_len = state.active_catalog_ref().map_or(0, |c| c.styles.len());
        let icon_col_w = 28.0_f32;
        let gap = ui.spacing().item_spacing.x;
        let list_w = (pane_w - icon_col_w - gap).floor().max(110.0);

        let mut clicked_storage: Option<usize> = None;
        let mut double_clicked_storage: Option<usize> = None;
        let mut storage_list_focused = false;
        let pending_focus = state.pending_focus_storage.take();

        ui.horizontal_top(|ui| {
            ui.allocate_ui(Vec2::new(list_w, 200.0), |ui| {
                crate::hud::cyber_well_visuals(ui, |ui| {
                    ui.set_min_size(Vec2::new((list_w - 10.0).max(80.0), 190.0));
                    ScrollArea::vertical()
                        .id_salt("hlouis_style_mgr_storage_scroll")
                        .min_scrolled_height(190.0)
                        .max_height(190.0)
                        .show(ui, |ui| {
                            ui.vertical(|ui| {
                                if let Some(cat) = state.active_catalog_ref() {
                                    for (i, st) in cat.styles.iter().enumerate() {
                                        let sel = state.selected_storage == Some(i);
                                        let mut resp = ui.selectable_label(sel, st.name());
                                        if pending_focus == Some(i) {
                                            resp.request_focus();
                                            resp.scroll_to_me(None);
                                        }
                                        if resp.hovered() {
                                            resp = resp.on_hover_text(format!(
                                                "{} {:.0}pt",
                                                st.fontname(),
                                                st.fontsize()
                                            ));
                                        }
                                        if resp.clicked() || resp.double_clicked() {
                                            resp.request_focus();
                                        }
                                        if resp.has_focus() {
                                            storage_list_focused = true;
                                        }
                                        if resp.clicked() {
                                            clicked_storage = Some(i);
                                        }
                                        if resp.double_clicked() {
                                            double_clicked_storage = Some(i);
                                        }
                                    }
                                }
                            });
                        });
                });
            });

            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = 4.0;
                let can_up = state.selected_storage.is_some_and(|i| i > 0);
                let can_down = state.selected_storage.is_some_and(|i| i + 1 < storage_len);
                if move_icon_button(
                    ui,
                    MoveIcon::Up,
                    can_up,
                    catalog.get("dlg-styles-move-up").unwrap_or("Move Up"),
                ) && let Some(i) = state.selected_storage
                {
                    state.move_storage_style_with_catalog(i, i - 1, Some(catalog));
                }
                if move_icon_button(
                    ui,
                    MoveIcon::Down,
                    can_down,
                    catalog.get("dlg-styles-move-down").unwrap_or("Move Down"),
                ) && let Some(i) = state.selected_storage
                {
                    state.move_storage_style_with_catalog(i, i + 1, Some(catalog));
                }
                if move_icon_button(
                    ui,
                    MoveIcon::Top,
                    can_up,
                    catalog.get("dlg-styles-move-top").unwrap_or("Move to Top"),
                ) && let Some(i) = state.selected_storage
                {
                    state.move_storage_style_with_catalog(i, 0, Some(catalog));
                }
                if move_icon_button(
                    ui,
                    MoveIcon::Bottom,
                    can_down,
                    catalog
                        .get("dlg-styles-move-bottom")
                        .unwrap_or("Move to Bottom"),
                ) && let Some(i) = state.selected_storage
                    && storage_len > 0
                {
                    state.move_storage_style_with_catalog(i, storage_len - 1, Some(catalog));
                }
                if move_icon_button(
                    ui,
                    MoveIcon::SortAlpha,
                    storage_len > 1,
                    catalog
                        .get("dlg-styles-sort-alpha")
                        .unwrap_or("Sort styles alphabetically"),
                ) {
                    let prev_sel = state.selected_storage;
                    if let Some(cat) = state.active_catalog_mut() {
                        let prev_styles = cat.styles.clone();
                        let mut order: Vec<usize> = (0..cat.styles.len()).collect();
                        order.sort_by(|&a, &b| {
                            cmp_style_names(cat.styles[a].name(), cat.styles[b].name())
                        });
                        let new_sel =
                            prev_sel.and_then(|sel| order.iter().position(|&orig| orig == sel));
                        cat.styles = order.iter().map(|&orig| cat.styles[orig].clone()).collect();
                        if state.try_persist_active_catalog(Some(catalog)).is_err() {
                            if let Some(cat_mut) = state.active_catalog_mut() {
                                cat_mut.styles = prev_styles;
                            }
                        } else {
                            state.selected_storage = new_sel;
                        }
                    }
                }
            });
        });

        if let Some(i) = clicked_storage {
            state.selected_storage = Some(i);
            storage_list_focused = true;
        }
        if let Some(i) = double_clicked_storage {
            state.selected_storage = Some(i);
            if let Some(cat) = state.active_catalog_ref()
                && let Some(st) = cat.styles.get(i).cloned()
            {
                *action = StyleManagerUiAction::OpenStorageStyleEditor {
                    catalog_name: cat.name.clone(),
                    index: i,
                    style: st,
                };
            }
        } else {
            match handle_list_nav_keys(
                ui,
                &mut state.selected_storage,
                storage_len,
                storage_list_focused,
                nav_guard_ok,
            ) {
                ListNavResult::Moved(next) => {
                    state.pending_focus_storage = Some(next);
                }
                ListNavResult::ActivateEdit(i) => {
                    if let Some(cat) = state.active_catalog_ref()
                        && let Some(st) = cat.styles.get(i).cloned()
                    {
                        *action = StyleManagerUiAction::OpenStorageStyleEditor {
                            catalog_name: cat.name.clone(),
                            index: i,
                            style: st,
                        };
                    }
                }
                ListNavResult::Delete(i) => {
                    delete_storage_style_at(state, i, catalog);
                    state.pending_focus_storage = state.selected_storage;
                }
                ListNavResult::None => {}
            }
        }

        let has_storage_sel = state.selected_storage.is_some_and(|i| i < storage_len);
        ui.add_space(6.0);
        if ui
            .add_enabled(
                has_storage_sel,
                egui::Button::new(
                    catalog
                        .get("dlg-styles-copy-to-script-arrow")
                        .unwrap_or("Copy to current script ->"),
                )
                .min_size(Vec2::new(pane_w, 24.0)),
            )
            .clicked()
            && let Some(i) = state.selected_storage
            && let Some(st) = state
                .active_catalog_ref()
                .and_then(|c| c.styles.get(i))
                .cloned()
        {
            match prepare_import(
                script,
                std::slice::from_ref(&st),
                state.conflict_policy,
                Some(catalog),
            ) {
                Ok((command, _)) => {
                    state.status_message = Some(fmt_catalog_1(
                        catalog,
                        "dlg-styles-status-copied-to-script",
                        "name",
                        st.name(),
                        &format!("Copied '{}' to current script.", st.name()),
                    ));
                    *action = StyleManagerUiAction::CommitScriptEdit {
                        description: format!("copy style '{}' to script", st.name()),
                        command,
                    };
                }
                Err(err) => state.status_message = Some(err),
            }
        }

        ui.add_space(4.0);
        let btn_w = ((pane_w - gap * 3.0) / 4.0).floor().max(52.0);
        let btn_size = Vec2::new(btn_w, 24.0);
        ui.horizontal(|ui| {
            if ui
                .add(egui::Button::new(catalog.get("btn-new").unwrap_or("New")).min_size(btn_size))
                .clicked()
                && let Some(cat) = state.active_catalog_mut()
            {
                let base = localized_new_storage_style_base(catalog);
                let new_name = next_unique_style_name(base, cat.styles.iter().map(AssStyle::name));
                let mut st = AssStyle::default();
                st.set_name(new_name);
                let idx = cat.styles.len();
                cat.styles.push(st.clone());
                let cat_name = cat.name.clone();
                if state.try_persist_active_catalog(Some(catalog)).is_err() {
                    if let Some(cat_mut) = state.active_catalog_mut() {
                        let _ = cat_mut.styles.pop();
                    }
                } else {
                    state.selected_storage = Some(idx);
                    *action = StyleManagerUiAction::OpenStorageStyleEditor {
                        catalog_name: cat_name,
                        index: idx,
                        style: st,
                    };
                }
            }
            if ui
                .add_enabled(
                    has_storage_sel,
                    egui::Button::new(catalog.get("btn-edit").unwrap_or("Edit")).min_size(btn_size),
                )
                .clicked()
                && let Some(i) = state.selected_storage
                && let Some(cat) = state.active_catalog_ref()
                && let Some(st) = cat.styles.get(i).cloned()
            {
                *action = StyleManagerUiAction::OpenStorageStyleEditor {
                    catalog_name: cat.name.clone(),
                    index: i,
                    style: st,
                };
            }
            if ui
                .add_enabled(
                    has_storage_sel,
                    egui::Button::new(catalog.get("btn-copy").unwrap_or("Copy")).min_size(btn_size),
                )
                .clicked()
                && let Some(i) = state.selected_storage
                && let Some(cat) = state.active_catalog_mut()
                && let Some(src) = cat.styles.get(i).cloned()
            {
                let base = localized_copy_style_base(catalog, src.name());
                let new_name = next_unique_style_name(&base, cat.styles.iter().map(AssStyle::name));
                let mut cloned = src;
                cloned.set_name(new_name);
                cat.styles.push(cloned);
                let new_idx = cat.styles.len() - 1;
                if state.try_persist_active_catalog(Some(catalog)).is_err() {
                    if let Some(cat_mut) = state.active_catalog_mut() {
                        let _ = cat_mut.styles.pop();
                    }
                } else {
                    state.selected_storage = Some(new_idx);
                }
            }
            if ui
                .add_enabled(
                    has_storage_sel,
                    egui::Button::new(catalog.get("btn-delete").unwrap_or("Delete"))
                        .min_size(btn_size),
                )
                .clicked()
                && let Some(i) = state.selected_storage
            {
                delete_storage_style_at(state, i, catalog);
            }
        });
    });
}

#[allow(clippy::too_many_lines)]
fn render_script_group(
    ui: &mut Ui,
    state: &mut StyleManagerState,
    script: &ScriptFile,
    script_styles: &[&AssStyle],
    catalog: &Catalog,
    nav_guard_ok: bool,
    action: &mut StyleManagerUiAction,
) {
    let script_title = catalog
        .get("dlg-styles-script-plain")
        .unwrap_or("Current script");
    crate::hud::cyber_card_visuals(ui, script_title, |ui| {
        let pane_w = ui.available_width().max(180.0);
        ui.set_min_width(pane_w);

        if state.second_sub_available {
            let was_second = state.target_second_sub;
            ui.horizontal(|ui| {
                if ui
                    .selectable_label(
                        !state.target_second_sub,
                        catalog.get("dlg-styles-main-target").unwrap_or("Main"),
                    )
                    .clicked()
                {
                    state.target_second_sub = false;
                }
                if ui
                    .selectable_label(
                        state.target_second_sub,
                        catalog.get("dlg-styles-second-target").unwrap_or("Second"),
                    )
                    .clicked()
                {
                    state.target_second_sub = true;
                }
            });
            if was_second != state.target_second_sub {
                // This frame still borrows the old script. Never dispatch its commands to the new tab.
                state.pending_delete = None;
                state.selected_script = None;
                state.pending_focus_script = None;
                *action = StyleManagerUiAction::None;
                ui.ctx().request_repaint();
                return;
            }
        }

        let icon_col_w = 28.0_f32;
        let gap = ui.spacing().item_spacing.x;
        let list_w = (pane_w - icon_col_w - gap).floor().max(110.0);
        let list_h = if state.second_sub_available {
            176.0
        } else {
            200.0
        };
        let mut tip_buf = String::new();
        let mut size_buf = String::new();
        let mut count_buf = String::new();

        let mut clicked_script: Option<usize> = None;
        let mut double_clicked_script: Option<(usize, String)> = None;
        let mut hovered_script: Option<usize> = None;
        let mut script_list_focused = false;
        let pending_focus = state.pending_focus_script.take();

        ui.horizontal_top(|ui| {
            ui.allocate_ui(Vec2::new(list_w, list_h), |ui| {
                crate::hud::cyber_well_visuals(ui, |ui| {
                    ui.set_min_size(Vec2::new((list_w - 10.0).max(80.0), list_h - 10.0));
                    ScrollArea::vertical()
                        .id_salt("hlouis_style_mgr_script_scroll")
                        .min_scrolled_height(list_h - 10.0)
                        .max_height(list_h - 10.0)
                        .show(ui, |ui| {
                            ui.vertical(|ui| {
                                for (i, st) in script_styles.iter().enumerate() {
                                    let sel = state.selected_script == Some(i);
                                    let resp = ui.selectable_label(sel, st.name());
                                    if pending_focus == Some(i) {
                                        resp.request_focus();
                                        resp.scroll_to_me(None);
                                    }
                                    if resp.hovered() {
                                        hovered_script = Some(i);
                                    }
                                    if resp.clicked() || resp.double_clicked() {
                                        resp.request_focus();
                                    }
                                    if resp.has_focus() {
                                        script_list_focused = true;
                                    }
                                    if resp.clicked() {
                                        clicked_script = Some(i);
                                    }
                                    if resp.double_clicked() {
                                        double_clicked_script = Some((i, st.name().to_owned()));
                                    }
                                    if hovered_script == Some(i) {
                                        let used = state.script_style_usage_count(
                                            script,
                                            script_styles,
                                            i,
                                        );
                                        size_buf.clear();
                                        let _ = write!(size_buf, "{:.0}", st.fontsize());
                                        tip_buf.clear();
                                        if used == 0 {
                                            if !catalog.format_into(
                                                "dlg-styles-row-unused",
                                                &[
                                                    ("name", st.name()),
                                                    ("font", st.fontname()),
                                                    ("size", &size_buf),
                                                ],
                                                &mut tip_buf,
                                            ) {
                                                let _ = write!(
                                                    tip_buf,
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
                                                &mut tip_buf,
                                            ) {
                                                let _ = write!(
                                                    tip_buf,
                                                    "{}  ({} {}pt, {used} lines)",
                                                    st.name(),
                                                    st.fontname(),
                                                    size_buf
                                                );
                                            }
                                        }
                                        let _ = resp.on_hover_text(tip_buf.as_str());
                                    }
                                }
                            });
                        });
                });
            });
            if let Some(i) = clicked_script {
                state.selected_script = Some(i);
                script_list_focused = true;
            }
            if let Some((i, name)) = double_clicked_script {
                state.selected_script = Some(i);
                *action = StyleManagerUiAction::OpenScriptStyleEditor(name);
            } else {
                match handle_list_nav_keys(
                    ui,
                    &mut state.selected_script,
                    script_styles.len(),
                    script_list_focused,
                    nav_guard_ok,
                ) {
                    ListNavResult::Moved(next) => {
                        state.pending_focus_script = Some(next);
                    }
                    ListNavResult::ActivateEdit(i) => {
                        if let Some(st) = script_styles.get(i) {
                            *action =
                                StyleManagerUiAction::OpenScriptStyleEditor(st.name().to_owned());
                        }
                    }
                    ListNavResult::Delete(i) => {
                        if let Some(st) = script_styles.get(i) {
                            delete_script_style_named(state, script, st.name(), catalog, action);
                            if state.pending_delete.is_none() && script_styles.len() > 1 {
                                state.pending_focus_script = Some(i.min(script_styles.len() - 2));
                            }
                        }
                    }
                    ListNavResult::None => {}
                }
            }

            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = 4.0;
                let script_len = script_styles.len();
                let can_up = state.selected_script.is_some_and(|i| i > 0);
                let can_down = state.selected_script.is_some_and(|i| i + 1 < script_len);
                if move_icon_button(
                    ui,
                    MoveIcon::Up,
                    can_up,
                    catalog.get("dlg-styles-move-up").unwrap_or("Move Up"),
                ) && let Some(i) = state.selected_script
                    && let Some(command) = move_script_style(script, i, i - 1)
                {
                    state.selected_script = Some(i - 1);
                    *action = StyleManagerUiAction::CommitScriptEdit {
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
                    *action = StyleManagerUiAction::CommitScriptEdit {
                        description: "move style down".to_owned(),
                        command,
                    };
                }
                if move_icon_button(
                    ui,
                    MoveIcon::Top,
                    can_up,
                    catalog.get("dlg-styles-move-top").unwrap_or("Move to Top"),
                ) && let Some(i) = state.selected_script
                    && let Some(command) = move_script_style(script, i, 0)
                {
                    state.selected_script = Some(0);
                    *action = StyleManagerUiAction::CommitScriptEdit {
                        description: "move style to top".to_owned(),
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
                    *action = StyleManagerUiAction::CommitScriptEdit {
                        description: "move style to bottom".to_owned(),
                        command,
                    };
                }
                if move_icon_button(
                    ui,
                    MoveIcon::SortAlpha,
                    script_len > 1,
                    catalog
                        .get("dlg-styles-sort-alpha")
                        .unwrap_or("Sort styles alphabetically"),
                ) {
                    match sort_styles(script) {
                        Ok(command) => {
                            if let Some(sel) = state.selected_script {
                                let mut order: Vec<usize> = (0..script_styles.len()).collect();
                                order.sort_by(|&a, &b| {
                                    cmp_style_names(
                                        script_styles[a].name(),
                                        script_styles[b].name(),
                                    )
                                });
                                state.selected_script = order.iter().position(|&orig| orig == sel);
                            }
                            state.script_usage_cache = None;
                            state.status_message = Some(
                                catalog
                                    .get("dlg-styles-status-sorted")
                                    .unwrap_or("Sorted script styles.")
                                    .to_owned(),
                            );
                            *action = StyleManagerUiAction::CommitScriptEdit {
                                description: "sort styles".to_owned(),
                                command,
                            };
                        }
                        Err(err) => state.status_message = Some(err.to_string()),
                    }
                }
            });
        });

        let has_script_sel = state
            .selected_script
            .is_some_and(|i| i < script_styles.len());
        ui.add_space(6.0);
        let half_w = ((pane_w - gap) * 0.5).floor().max(80.0);
        ui.horizontal(|ui| {
            if ui
                .add_enabled(
                    has_script_sel,
                    egui::Button::new(
                        catalog
                            .get("dlg-styles-copy-to-storage-arrow")
                            .unwrap_or("<- Copy to storage"),
                    )
                    .min_size(Vec2::new(half_w, 24.0)),
                )
                .clicked()
                && let Some(i) = state.selected_script
                && let Some(st) = script_styles.get(i)
            {
                let name = st.name().to_owned();
                let policy = state.conflict_policy;
                let prev_styles = state.active_catalog_ref().map(|c| c.styles.clone());
                if let Some(cat) = state.active_catalog_mut() {
                    let copied = cat.copy_from_script(script, Some(&[name.as_str()]), policy);
                    if copied > 0 {
                        if state.try_persist_active_catalog(Some(catalog)).is_err() {
                            if let Some(prev) = prev_styles
                                && let Some(cat_mut) = state.active_catalog_mut()
                            {
                                cat_mut.styles = prev;
                            }
                        } else {
                            state.status_message = Some(fmt_catalog_1(
                                catalog,
                                "dlg-styles-status-copied-to-storage",
                                "name",
                                &name,
                                &format!("Copied '{name}' to storage."),
                            ));
                        }
                    } else {
                        state.status_message = Some(fmt_catalog_1(
                            catalog,
                            "dlg-styles-status-already-storage",
                            "name",
                            &name,
                            &format!("Skipped '{name}' (already in storage)."),
                        ));
                    }
                }
            }
            if ui
                .add(
                    egui::Button::new(
                        catalog
                            .get("dlg-styles-import-script-btn")
                            .unwrap_or("Import from script..."),
                    )
                    .min_size(Vec2::new(half_w, 24.0)),
                )
                .clicked()
            {
                if state.host_handles_import_browse && !state.headless_import_fallback {
                    state.pending_import_browse = true;
                } else {
                    state.import_panel.open = !state.import_panel.open;
                }
            }
        });

        ui.add_space(4.0);
        let btn_w = ((pane_w - gap * 3.0) / 4.0).floor().max(52.0);
        let btn_size = Vec2::new(btn_w, 24.0);
        ui.horizontal(|ui| {
            if ui
                .add(egui::Button::new(catalog.get("btn-new").unwrap_or("New")).min_size(btn_size))
                .clicked()
            {
                let base = localized_new_style_base(catalog);
                let new_name = next_unique_style_name(base, script_styles.iter().map(|s| s.name()));
                let mut st = AssStyle::default();
                st.set_name(new_name.clone());
                let cmd = EditCommand::InsertStyle {
                    index: script_styles.len(),
                    style: Box::new(st),
                };
                state.selected_script = Some(script_styles.len());
                *action = StyleManagerUiAction::CommitScriptEdit {
                    description: format!("new style '{new_name}'"),
                    command: cmd,
                };
            }
            if ui
                .add_enabled(
                    has_script_sel,
                    egui::Button::new(catalog.get("btn-edit").unwrap_or("Edit")).min_size(btn_size),
                )
                .clicked()
                && let Some(i) = state.selected_script
                && let Some(st) = script_styles.get(i)
            {
                *action = StyleManagerUiAction::OpenScriptStyleEditor(st.name().to_owned());
            }
            if ui
                .add_enabled(
                    has_script_sel,
                    egui::Button::new(catalog.get("btn-copy").unwrap_or("Copy")).min_size(btn_size),
                )
                .clicked()
                && let Some(i) = state.selected_script
                && let Some(st) = script_styles.get(i)
            {
                let copy_prefix = localized_copy_prefix(catalog);
                match duplicate_style_with_prefix(script, st.name(), copy_prefix) {
                    Ok(command) => {
                        state.status_message = Some(fmt_catalog_1(
                            catalog,
                            "dlg-styles-status-duplicated",
                            "name",
                            st.name(),
                            &format!("Duplicated '{}'.", st.name()),
                        ));
                        *action = StyleManagerUiAction::CommitScriptEdit {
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
                    egui::Button::new(catalog.get("btn-delete").unwrap_or("Delete"))
                        .min_size(btn_size),
                )
                .clicked()
                && let Some(i) = state.selected_script
                && let Some(st) = script_styles.get(i)
            {
                delete_script_style_named(state, script, st.name(), catalog, action);
            }
        });

        if state.second_sub_available {
            ui.add_space(4.0);
            if ui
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
                let dest = if to_second {
                    catalog.get("dlg-styles-second-target").unwrap_or("Second")
                } else {
                    catalog.get("dlg-styles-main-target").unwrap_or("Main")
                };
                let mut msg = String::new();
                if !catalog.format_into(
                    "dlg-styles-status-copied-other",
                    &[("name", st.name()), ("target", dest)],
                    &mut msg,
                ) {
                    msg = format!("Copied '{}' to {dest}.", st.name());
                }
                state.status_message = Some(msg);
                *action = StyleManagerUiAction::CopyStyleToOther {
                    style: normalize_style_schema((*st).clone()),
                    to_second,
                };
            }
        }
    });
}

/// Renders the Styles Manager dialog into `ui`.
#[allow(clippy::too_many_lines)]
pub fn show_styles_manager(
    ui: &mut Ui,
    state: &mut StyleManagerState,
    script: &ScriptFile,
    catalog: &Catalog,
) -> StyleManagerUiAction {
    let popup_was_open = egui::Popup::is_any_open(ui.ctx());
    let mut action = StyleManagerUiAction::None;

    if !state.second_sub_available && state.target_second_sub {
        state.target_second_sub = false;
        state.pending_delete = None;
        state.selected_script = None;
    }

    // 1. Catalog of available storages top bar
    render_catalog_group(ui, state, catalog, popup_was_open);

    // 2. Pending in-use delete warning banner
    if let Some(pending) = state.pending_delete.clone() {
        ui.add_space(4.0);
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
        crate::hud::cyber_card_visuals(ui, "", |ui| {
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
                            state.script_usage_cache = None;
                            action = StyleManagerUiAction::CommitScriptEdit {
                                description: format!("delete style '{}'", pending.style_name),
                                command: plan.command,
                            };
                            state.status_message = Some(fmt_catalog_1(
                                catalog,
                                "dlg-styles-status-deleted",
                                "name",
                                &pending.style_name,
                                &format!("Deleted '{}'.", pending.style_name),
                            ));
                        }
                        Err(err) => {
                            let err_str = err.to_string();
                            state.status_message = Some(fmt_catalog_2_opt(
                                Some(catalog),
                                "dlg-styles-status-delete-failed",
                                "name",
                                &pending.style_name,
                                "err",
                                &err_str,
                                &format!(
                                    "Failed to delete style '{}': {err_str}",
                                    pending.style_name
                                ),
                            ));
                        }
                    }
                    state.pending_delete = None;
                }
                if ui
                    .button(catalog.get("btn-cancel").unwrap_or("Cancel"))
                    .clicked()
                    || ui_theme::modal::consume_dialog_key(ui, popup_was_open, Key::Escape)
                {
                    state.pending_delete = None;
                }
            });
        });
    }

    // 3. Import-from-script checklist panel
    if state.import_panel.open {
        ui.add_space(4.0);
        crate::hud::cyber_card_visuals(ui, "", |ui| {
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
                    || ui_theme::modal::consume_dialog_key(ui, popup_was_open, Key::Escape)
                {
                    state.import_panel.open = false;
                }
            });
            if state.headless_import_fallback || !state.host_handles_import_browse {
                ui.horizontal(|ui| {
                    let path_lbl = ui.label(
                        catalog
                            .get("dlg-styles-import-path")
                            .unwrap_or("Script path:"),
                    );
                    if ui
                        .add(
                            egui::TextEdit::singleline(&mut state.import_panel.source_path)
                                .desired_width(260.0),
                        )
                        .labelled_by(path_lbl.id)
                        .changed()
                    {
                        state.import_panel.clear_preview();
                    }
                    if ui
                        .button(catalog.get("dlg-styles-import-load").unwrap_or("Load"))
                        .clicked()
                    {
                        let path = PathBuf::from(state.import_panel.source_path.trim());
                        if let Err(err) =
                            state.load_import_script_file_with_catalog(&path, Some(catalog))
                        {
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
                        && let Some(act) =
                            state.build_import_command_with_catalog(script, Some(catalog))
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
    }

    // 4. Two equal side-by-side panels: Storage vs Current script
    let script_styles: Vec<&AssStyle> = script.styles().collect();
    let storage_len = state.active_catalog_ref().map_or(0, |c| c.styles.len());
    clamp_selection(&mut state.selected_storage, storage_len);
    clamp_selection(&mut state.selected_script, script_styles.len());

    let nav_guard_ok = !popup_was_open
        && !egui::Popup::is_any_open(ui.ctx())
        && state.pending_delete.is_none()
        && !state.new_catalog_prompt_open
        && !state.import_panel.open;

    ui.add_space(6.0);
    ui.columns(2, |cols| {
        render_storage_group(
            &mut cols[0],
            state,
            script,
            catalog,
            nav_guard_ok,
            &mut action,
        );
        render_script_group(
            &mut cols[1],
            state,
            script,
            &script_styles,
            catalog,
            nav_guard_ok,
            &mut action,
        );
    });

    if let Some(ref msg) = state.status_message {
        ui.add_space(3.0);
        ui.add(egui::Label::new(RichText::new(msg).small()).wrap());
    }
    let close_lbl = catalog.get("btn-close").unwrap_or("Close");
    let help_lbl = catalog.get("btn-help").unwrap_or("Help");
    let [close_c, help_c] =
        ui_theme::dialog_footer_buttons(ui, [(close_lbl, true, false), (help_lbl, true, false)]);
    if help_c {
        action = StyleManagerUiAction::Help;
    } else if close_c {
        state.pending_delete = None;
        action = StyleManagerUiAction::Close;
    }

    action
}

// Both the checklist and storage copy must respect Skip without recording an empty undo step.
fn prepare_import(
    script: &ScriptFile,
    styles: &[AssStyle],
    policy: ConflictPolicy,
    catalog: Option<&Catalog>,
) -> Result<(EditCommand, usize), String> {
    let command = import_styles(script, styles, policy).map_err(|err| err.to_string())?;
    let count = match &command {
        EditCommand::Batch(edits) => edits.len(),
        _ => 1,
    };
    if count == 0 {
        return Err(tr_opt(
            catalog,
            "dlg-styles-status-skipped-import",
            "All selected styles already exist. No changes made.",
        ));
    }
    Ok((command, count))
}

fn catalog_save_error(catalog: Option<&Catalog>, name: &str, err: &StylesCatalogError) -> String {
    match err {
        StylesCatalogError::Io(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            fmt_catalog_1_opt(
                catalog,
                "dlg-styles-status-duplicate-catalog",
                "name",
                name,
                &format!("Catalog '{name}' already exists."),
            )
        }
        StylesCatalogError::Conflict => fmt_catalog_1_opt(
            catalog,
            "dlg-styles-status-conflict",
            "name",
            name,
            &format!("Catalog '{name}' changed or is busy. Reload catalogs and retry."),
        ),
        _ => fmt_catalog_1_opt(
            catalog,
            "dlg-styles-status-save-failed",
            "err",
            &err.to_string(),
            &format!("Failed to save catalog: {err}"),
        ),
    }
}

fn tr_opt(catalog: Option<&Catalog>, key: &str, fallback: &str) -> String {
    catalog
        .and_then(|c| c.get(key))
        .unwrap_or(fallback)
        .to_owned()
}

fn fmt_catalog_1_opt(
    catalog: Option<&Catalog>,
    key: &str,
    arg_name: &str,
    arg_val: &str,
    fallback: &str,
) -> String {
    if let Some(cat) = catalog {
        fmt_catalog_1(cat, key, arg_name, arg_val, fallback)
    } else {
        fallback.to_owned()
    }
}

fn fmt_catalog_2_opt(
    catalog: Option<&Catalog>,
    key: &str,
    arg1_name: &str,
    arg1_val: &str,
    arg2_name: &str,
    arg2_val: &str,
    fallback: &str,
) -> String {
    if let Some(cat) = catalog {
        let mut out = String::new();
        if cat.format_into(
            key,
            &[(arg1_name, arg1_val), (arg2_name, arg2_val)],
            &mut out,
        ) {
            return out;
        }
    }
    fallback.to_owned()
}

fn fmt_catalog_1(
    catalog: &Catalog,
    key: &str,
    arg_name: &str,
    arg_val: &str,
    fallback: &str,
) -> String {
    let mut out = String::new();
    if catalog.format_into(key, &[(arg_name, arg_val)], &mut out) {
        out
    } else {
        fallback.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_import_clears_previous_preview_and_recovers_on_retry() {
        let dir = tempfile::tempdir().expect("tempdir");
        let a = dir.path().join("a.ass");
        let b = dir.path().join("b.ass");
        let doc = ScriptFile::new_default();
        let raw = ass_core::serialize_ass(&doc);
        fs::write(&a, &raw).expect("write A");
        let vi = Catalog::for_locale(i18n_catalog::Locale::Vi);
        let mut state = StyleManagerState::default();
        for bad_encoding in [false, true] {
            assert_eq!(state.load_import_script_file(&a).expect("A"), 1);
            if bad_encoding {
                fs::write(&b, [0xff, 0xfe, b'A']).expect("malformed UTF-16");
            }
            let err = state
                .load_import_script_file_with_catalog(&b, Some(&vi))
                .expect_err("B must fail");
            assert!(err.contains("b.ass") && !err.contains('$'));
            assert!(err.contains(if bad_encoding {
                "Không thể nhập"
            } else {
                "không thể đọc"
            }));
            assert_eq!(state.import_panel.source_path, b.display().to_string());
            assert_eq!(state.import_panel.loaded_styles, [] as [AssStyle; 0]);
            assert_eq!(state.import_panel.selected, [] as [bool; 0]);
            assert!(state.build_import_command(&doc).is_none());
        }
        fs::write(&b, raw).expect("repair B");
        assert_eq!(state.load_import_script_file(&b).expect("retry B"), 1);
        assert!(state.build_import_command(&doc).is_some());
    }

    #[test]
    fn style_import_counts_edits_and_skips_empty_batches() {
        let mut doc = ScriptFile::new_default();
        let original = ass_core::serialize_ass(&doc);
        let mut state = StyleManagerState {
            conflict_policy: ConflictPolicy::Skip,
            ..StyleManagerState::default()
        };
        let mut existing = AssStyle::default();
        existing.set_fontname("Replacement");
        state.import_panel.loaded_styles.push(existing);
        state.import_panel.selected.push(true);
        let vi = Catalog::for_locale(i18n_catalog::Locale::Vi);
        assert!(
            state
                .build_import_command_with_catalog(&doc, Some(&vi))
                .is_none()
        );
        assert!(
            state
                .import_panel
                .status
                .as_deref()
                .expect("skip status")
                .contains("đã tồn tại")
        );
        let mut new = AssStyle::default();
        new.set_name("Sign");
        state.import_panel.loaded_styles.push(new);
        state.import_panel.selected.push(true);
        for (policy, count) in [
            (ConflictPolicy::Skip, 1),
            (ConflictPolicy::RenameWithSuffix, 2),
            (ConflictPolicy::Overwrite, 2),
        ] {
            state.conflict_policy = policy;
            let Some(StyleManagerUiAction::CommitScriptEdit {
                command,
                description,
            }) = state.build_import_command(&doc)
            else {
                panic!("missing edit")
            };
            assert_eq!(description, format!("import {count} style(s)"));
            command.apply(&mut doc).expect("apply");
            assert!(doc.styles().any(|style| style.name() == "Sign"));
            command.revert(&mut doc).expect("undo");
            assert_eq!(ass_core::serialize_ass(&doc), original);
        }
    }

    #[test]
    fn stale_manager_must_not_clobber_new_or_unlisted_catalogs() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut stale = StyleManagerState::with_storage_dir(dir.path().to_owned());
        let mut owner = StyleManagerState::with_storage_dir(dir.path().to_owned());
        assert!(owner.create_catalog("Shared"));
        owner
            .active_catalog_mut()
            .expect("active")
            .styles
            .push(AssStyle::default());
        owner.try_persist_active_catalog(None).expect("owner save");
        let target = dir.path().join("Shared.sty");
        let original = fs::read(&target).expect("read owner bytes");
        let vi = Catalog::for_locale(i18n_catalog::Locale::Vi);
        assert!(!stale.create_catalog_with_catalog("Shared", Some(&vi)));
        assert!(
            stale
                .status_message
                .as_deref()
                .is_some_and(|s| s.contains("đã tồn tại"))
        );
        assert_eq!(stale.active_catalog, "Default");
        assert_eq!(stale.catalogs.len(), 1);
        assert_eq!(fs::read(&target).expect("after collision"), original);
        let unlisted = dir.path().join("Unlisted.sty");
        fs::write(&unlisted, b"unknown catalog data").expect("write fixture");
        assert!(!stale.create_catalog("Unlisted"));
        assert_eq!(
            fs::read(unlisted).expect("unlisted"),
            b"unknown catalog data"
        );
        #[cfg(windows)]
        {
            let name = dir.path().join("Đẹp.sty");
            fs::write(&name, b"other writer").expect("case fixture");
            assert!(!stale.create_catalog("đẹp"));
            assert_eq!(fs::read(name).expect("case bytes"), b"other writer");
        }
    }

    #[test]
    fn stale_catalog_update_and_delete_require_reload_even_for_equal_length_edits() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut owner = StyleManagerState::with_storage_dir(dir.path().to_owned());
        assert!(owner.create_catalog("Other"));
        assert!(owner.create_catalog("Shared"));
        let mut sample = AssStyle::default();
        sample.set_name("Alpha");
        owner
            .active_catalog_mut()
            .expect("active")
            .styles
            .push(sample.clone());
        owner
            .try_persist_active_catalog(None)
            .expect("seed catalog");
        let mut stale = StyleManagerState::with_storage_dir(dir.path().to_owned());
        stale.active_catalog = "Shared".into();
        let path = dir.path().join("Shared.sty");
        let before = fs::read(&path).expect("get bytes");
        sample.set_name("Bravo");
        owner
            .try_update_storage_style("Shared", 0, sample.clone())
            .expect("owner update");
        let saved = fs::read(&path).expect("get bytes");
        assert_eq!(before.len(), saved.len());
        assert_ne!(before, saved);
        let vi = Catalog::for_locale(i18n_catalog::Locale::Vi);
        sample.set_name("Delta");
        let err = stale
            .try_update_storage_style_localized("Shared", 0, sample.clone(), &vi)
            .expect_err("stale save");
        assert!(err.contains("Tải lại"));
        assert_eq!(
            stale.active_catalog_ref().expect("active").styles[0].name(),
            "Alpha"
        );
        assert!(!stale.delete_active_catalog());
        assert_eq!(fs::read(&path).expect("no stale deletion"), saved);
        stale.reload_catalogs_from_disk_localized(&vi);
        stale
            .try_update_storage_style("Shared", 0, sample)
            .expect("after reload");
        assert_ne!(fs::read(path).expect("updated"), saved);
    }

    #[test]
    fn unsaved_default_never_replaces_or_deletes_another_writers_catalog() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut state = StyleManagerState::with_storage_dir(dir.path().to_owned());
        let path = dir.path().join("Default.sty");
        fs::write(&path, b"other writer").expect("fixture");
        assert!(state.try_persist_active_catalog(None).is_err());
        assert!(state.create_catalog("Other"));
        state.active_catalog = "Default".into();
        assert!(state.delete_active_catalog());
        assert_eq!(fs::read(path).expect("untouched"), b"other writer");
    }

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
            "Danh mục bộ lưu trữ hiện có",
            "Thư viện lưu trữ",
            "Kịch bản hiện tại",
            "Chép sang kịch bản ->",
            "<- Chép vào thư viện",
            "Nhập từ kịch bản...",
            "Đóng",
            "Trợ giúp",
        ] {
            assert!(
                harness.query_all_by_label(expected).next().is_some(),
                "missing Vietnamese label {expected:?} in Styles Manager"
            );
        }
        for leaked in [
            "Catalog of available storages",
            "Current script",
            "Copy to current script ->",
            "<- Copy to storage",
            "Import from script...",
            "Close",
            "Help",
        ] {
            assert!(
                harness.query_all_by_label(leaked).next().is_none()
                    && harness.query_all_by_value(leaked).next().is_none(),
                "found English leak {leaked:?} in Vietnamese Styles Manager"
            );
        }
    }

    #[test]
    fn styles_manager_new_catalog_prompt_and_five_vertical_reorder_buttons() {
        use egui_kittest::Harness;
        use egui_kittest::kittest::Queryable;
        use i18n_catalog::Locale;
        use std::cell::RefCell;
        use std::rc::Rc;

        let cat = Catalog::for_locale(Locale::En);
        let script = ass_core::parse_ass(
            "[V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\n\
             Style: Zeta,Arial,48,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1\n\
             Style: Alpha,Arial,48,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1\n",
        )
        .value;
        let state = Rc::new(RefCell::new(StyleManagerState::new_in_memory()));
        let state_ui = state.clone();
        let emitted: Rc<RefCell<Vec<StyleManagerUiAction>>> = Rc::new(RefCell::new(Vec::new()));
        let emitted_ui = emitted.clone();
        let mut harness = Harness::builder()
            .with_size(Vec2::new(690.0, 475.0))
            .with_accessibility_check(false)
            .build_ui(move |ui| {
                let mut st = state_ui.borrow_mut();
                let act = show_styles_manager(ui, &mut st, &script, &cat);
                if !matches!(act, StyleManagerUiAction::None) {
                    emitted_ui.borrow_mut().push(act);
                }
            });
        harness.run();

        // Storage & Current script clean style names without inline font suffixes.
        assert!(harness.query_all_by_label("Alpha").next().is_some());
        assert!(harness.query_all_by_label("Zeta").next().is_some());
        assert_eq!(
            harness
                .query_all_by_label("Sort styles alphabetically")
                .count(),
            2
        );

        // Clicking Catalog's New opens the "New storage name" prompt.
        harness
            .query_all_by_label("New")
            .next()
            .expect("catalog New")
            .click();
        harness.run();
        assert!(state.borrow().new_catalog_prompt_open);
        assert!(harness.query_by_label("New storage name").is_some());
        state.borrow_mut().new_catalog_name = "AnimeInsert".to_owned();
        harness.get_by_label("OK").click();
        harness.run();
        assert!(!state.borrow().new_catalog_prompt_open);
        assert_eq!(state.borrow().active_catalog, "AnimeInsert");

        // Second Sort alphabetically button sorts Current script styles.
        harness
            .query_all_by_label("Sort styles alphabetically")
            .nth(1)
            .expect("script sort button")
            .click();
        harness.run();
        assert!(
            emitted
                .borrow()
                .iter()
                .any(|a| matches!(a, StyleManagerUiAction::CommitScriptEdit { description, .. } if description == "sort styles"))
        );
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

    #[test]
    fn styles_manager_lists_stack_vertically_and_close_is_neutral() {
        use egui_kittest::Harness;
        use egui_kittest::kittest::Queryable;
        use i18n_catalog::Locale;

        let cat = Catalog::for_locale(Locale::En);
        let script = ass_core::parse_ass(
            "[V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\n\
             Style: ScriptA,Arial,48,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1\n\
             Style: ScriptB,Arial,48,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1\n",
        )
        .value;
        let mut state = StyleManagerState::new_in_memory();
        let template_style = script.styles().next().cloned().expect("script style");
        let mut st1 = template_style.clone();
        st1.set_name("StoreA");
        let mut st2 = template_style;
        st2.set_name("StoreB");
        if let Some(c) = state.active_catalog_mut() {
            c.styles = vec![st1, st2];
        }
        let mut harness = Harness::builder()
            .with_size(Vec2::new(720.0, 475.0))
            .with_accessibility_check(false)
            .build_ui(move |ui| {
                let _ = show_styles_manager(ui, &mut state, &script, &cat);
            });
        harness.run();

        let store_a = harness.get_by_label("StoreA").rect();
        let store_b = harness.get_by_label("StoreB").rect();
        assert!(
            (store_a.min.x - store_b.min.x).abs() < 1.0 && store_b.min.y > store_a.min.y,
            "storage styles must stack vertically: StoreA={store_a:?} StoreB={store_b:?}"
        );
        let script_a = harness.get_by_label("ScriptA").rect();
        let script_b = harness.get_by_label("ScriptB").rect();
        assert!(
            (script_a.min.x - script_b.min.x).abs() < 1.0 && script_b.min.y > script_a.min.y,
            "script styles must stack vertically: ScriptA={script_a:?} ScriptB={script_b:?}"
        );

        let close_rect = harness.get_by_label("Close").rect();
        let help_rect = harness.get_by_label("Help").rect();
        assert!(close_rect.is_positive() && help_rect.is_positive());
        assert!(close_rect.max.x < help_rect.min.x);
    }

    struct TempStorageDir(PathBuf);
    impl TempStorageDir {
        fn new(tag: &str) -> Self {
            static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "hlouis_sm_test_{tag}_{}_{}",
                std::process::id(),
                n
            ));
            let _ = std::fs::create_dir_all(&dir);
            Self(dir)
        }
    }
    impl Drop for TempStorageDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn create_catalog_rejects_reserved_names_and_propagates_save_errors() {
        let dir = TempStorageDir::new("catalog_err");
        let mut st = StyleManagerState::with_storage_dir(dir.0.clone());

        for bad in ["CON", "nul", "Lpt1", "bad.", "a/b", "a..b", ""] {
            assert!(
                !st.create_catalog(bad),
                "reserved or unsafe catalog name {bad:?} must be rejected"
            );
            assert!(st.status_message.is_some());
        }

        // Pre-create a directory at BlockedCat.sty so save_catalog fails on disk write.
        let blocked_target = dir.0.join("BlockedCat.sty");
        std::fs::create_dir_all(&blocked_target).expect("create blocking dir");
        let before_len = st.catalogs.len();
        assert!(!st.create_catalog("BlockedCat"));
        assert_eq!(st.catalogs.len(), before_len);
        assert!(st.status_message.is_some());

        // Make ValidCat.sty unwritable (directory collision after initial load) and verify update fails cleanly.
        assert!(st.create_catalog("ValidCat"));
        let valid_file = dir.0.join("ValidCat.sty");
        std::fs::remove_file(&valid_file).expect("remove sty file");
        std::fs::create_dir_all(&valid_file).expect("replace with dir");
        if let Some(c) = st.active_catalog_mut() {
            c.styles.push(AssStyle::default());
        }
        let mut edited = AssStyle::default();
        edited.set_name("UpdatedStyle");
        assert!(st.try_update_storage_style("ValidCat", 0, edited).is_err());
        assert!(st.status_message.is_some());
    }

    #[test]
    fn style_manager_rejects_duplicate_names_and_remaps_sort_selection() {
        use egui_kittest::Harness;
        use egui_kittest::kittest::Queryable;
        use std::cell::RefCell;
        use std::rc::Rc;

        let script = ass_core::parse_ass(
            "[V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\n\
             Style: Zeta,Arial,48,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1\n\
             Style: Alpha,Arial,48,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1\n",
        )
        .value;
        let mut st = StyleManagerState::new_in_memory();
        let tmpl = script.styles().next().cloned().expect("tmpl");
        let mut s_z = tmpl.clone();
        s_z.set_name("Zeta");
        let mut s_a = tmpl;
        s_a.set_name("Alpha");
        if let Some(c) = st.active_catalog_mut() {
            c.styles = vec![s_z, s_a];
        }

        // Reject case-insensitive duplicate rename.
        let active_cat_name = st.active_catalog.clone();
        let mut dup = st.active_catalog_mut().expect("cat").styles[0].clone();
        dup.set_name("alpha");
        assert!(
            st.try_update_storage_style(&active_cat_name, 0, dup)
                .is_err()
        );
        assert_eq!(
            st.active_catalog_mut().expect("cat").styles[0].name(),
            "Zeta"
        );

        // Sort storage styles and confirm selection tracks "Alpha" from 1 -> 0.
        st.selected_storage = Some(1);
        let cat_i18n = Catalog::for_locale(i18n_catalog::Locale::En);
        let names = ["Zeta", "Alpha"];
        assert_eq!(
            next_unique_style_name("Alpha", names.iter().copied()),
            "Alpha 1"
        );
        assert_eq!(
            next_unique_style_name("*alpha", names.iter().copied()),
            "*alpha 1"
        );

        st.selected_script = Some(1); // "Alpha" in script [Zeta, Alpha]
        let st_rc = Rc::new(RefCell::new(st));
        let st_ui = Rc::clone(&st_rc);
        let mut harness = Harness::builder()
            .with_size(Vec2::new(720.0, 500.0))
            .with_accessibility_check(false)
            .build_ui(move |ui| {
                let mut g = st_ui.borrow_mut();
                let _ = show_styles_manager(ui, &mut g, &script, &cat_i18n);
            });
        harness.run();
        harness
            .query_all_by_label("Sort styles alphabetically")
            .next()
            .expect("storage sort")
            .click();
        harness.run();
        {
            let mut g = st_rc.borrow_mut();
            let sel = g.selected_storage.expect("selected storage");
            assert_eq!(
                g.active_catalog_mut().expect("cat").styles[sel].name(),
                "Alpha"
            );
        }
    }

    #[test]
    fn script_style_usage_count_handles_asterisk_inline_reset_and_caches() {
        let script = ass_core::parse_ass(
            "[V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\n\
             Style: Title,Arial,48,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1\n\
             Style: nd2,Arial,48,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1\n\n\
             [Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n\
             Dialogue: 0,0:00:00.00,0:00:02.00,Title,,0,0,0,,Direct\n\
             Dialogue: 0,0:00:02.00,0:00:04.00,*Title,,0,0,0,,Starred\n\
             Dialogue: 0,0:00:04.00,0:00:06.00,Default,,0,0,0,,{\\rTitle}Reset inline\n\
             Dialogue: 0,0:00:06.00,0:00:08.00,Default,,0,0,0,,{\\rnd2}Randomize angle\n",
        )
        .value;
        let styles: Vec<&AssStyle> = script.styles().collect();
        let mut st = StyleManagerState::new_in_memory();
        assert_eq!(st.script_style_usage_count(&script, &styles, 0), 3);
        // Repeat lookup hits cache cleanly.
        assert_eq!(st.script_style_usage_count(&script, &styles, 0), 3);
        assert_eq!(st.script_style_usage_count(&script, &styles, 1), 0);
    }

    #[test]
    fn script_style_usage_count_handles_utf8_names_and_unsampled_middle_row_edits() {
        let mut script = ass_core::parse_ass(
            "[V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\n\
             Style: Tiêu đề,Arial,48,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1\n\
             Style: 字幕,Arial,48,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1\n\n\
             [Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n",
        )
        .value;
        {
            let ev_sec = script.ensure_events_section_mut();
            for i in 0..20 {
                let mut ev = ass_core::AssEvent::dialogue(
                    ass_core::AssTime::from_cs(i * 100),
                    ass_core::AssTime::from_cs((i + 1) * 100),
                    "line",
                );
                if i == 1 {
                    ev.set_style("*Tiêu đề");
                } else if i == 2 {
                    ev.set_style("Default");
                    ev.set_text("{\\rTiêu đề}override");
                } else if i == 3 {
                    ev.set_style("字幕");
                } else {
                    ev.set_style("Tiêu đề");
                }
                ev_sec.push_event(ev);
            }
        }
        let mut st = StyleManagerState::new_in_memory();
        {
            let styles: Vec<&AssStyle> = script.styles().collect();
            assert_eq!(st.script_style_usage_count(&script, &styles, 0), 19);
            assert_eq!(st.script_style_usage_count(&script, &styles, 1), 1);
        }

        // Modify row 1 (an unsampled index for count=20, where sample_indices were 0,5,10,15,19).
        script
            .ensure_events_section_mut()
            .get_event_mut(1)
            .expect("row 1")
            .set_style("字幕");
        {
            let styles: Vec<&AssStyle> = script.styles().collect();
            assert_eq!(st.script_style_usage_count(&script, &styles, 0), 18);
            assert_eq!(st.script_style_usage_count(&script, &styles, 1), 2);
        }

        // O(1) cache key mode when caller provides monotonic script_revision.
        st.script_revision = Some(10);
        {
            let styles: Vec<&AssStyle> = script.styles().collect();
            assert_eq!(st.script_style_usage_count(&script, &styles, 1), 2);
        }
        script
            .ensure_events_section_mut()
            .get_event_mut(1)
            .expect("row 1")
            .set_style("Tiêu đề");
        // Revision bumped -> recomputes cleanly.
        st.script_revision = Some(11);
        {
            let styles: Vec<&AssStyle> = script.styles().collect();
            assert_eq!(st.script_style_usage_count(&script, &styles, 0), 19);
            assert_eq!(st.script_style_usage_count(&script, &styles, 1), 1);
        }
    }

    #[test]
    fn pending_delete_and_usage_do_not_cross_documents_or_revisions() {
        let mut a = ScriptFile::new_default();
        let b = a.clone();
        a.ensure_events_section_mut()
            .push_event(ass_core::AssEvent::dialogue(
                ass_core::AssTime::from_cs(0),
                ass_core::AssTime::from_cs(100),
                "hello",
            ));
        let mut state = StyleManagerState::new_in_memory();
        let pending = || {
            Some(PendingDeleteConfirm {
                style_name: "Default".into(),
                in_use_count: 1,
            })
        };
        state.bind_script_document(1, 0);
        state.pending_delete = pending();
        assert_eq!(
            state.script_style_usage_count(&a, &a.styles().collect::<Vec<_>>(), 0),
            1
        );
        state.bind_script_document(1, 0);
        assert!(state.pending_delete.is_some());
        state.bind_script_document(2, 0);
        assert!(state.pending_delete.is_none());
        assert_eq!(
            state.script_style_usage_count(&b, &b.styles().collect::<Vec<_>>(), 0),
            0
        );
        state.pending_delete = pending();
        state.bind_script_document(2, 1);
        assert!(state.pending_delete.is_none());
        state.pending_delete = pending();
        state.target_second_sub = true;
        state.bind_script_document(2, 1);
        assert!(state.pending_delete.is_none());
    }

    #[test]
    fn delete_anyway_only_commits_on_the_original_tab() {
        use egui_kittest::{Harness, kittest::Queryable};
        use std::{cell::RefCell, rc::Rc};
        let cat = Catalog::for_locale(i18n_catalog::Locale::En);
        let mut main = ScriptFile::new_default();
        main.ensure_events_section_mut()
            .push_event(ass_core::AssEvent::dialogue(
                ass_core::AssTime::from_cs(0),
                ass_core::AssTime::from_cs(100),
                "hello",
            ));
        let docs = Rc::new(RefCell::new([main.clone(), main]));
        let ui_docs = Rc::clone(&docs);
        let mut state = StyleManagerState {
            second_sub_available: true,
            ..StyleManagerState::default()
        };
        let mut harness = Harness::builder()
            .with_size(Vec2::new(880.0, 760.0))
            .with_accessibility_check(false)
            .build_ui(move |ui| {
                let mut docs = ui_docs.borrow_mut();
                let tab = usize::from(state.target_second_sub);
                state.bind_script_document(tab as u64, 0);
                if let StyleManagerUiAction::CommitScriptEdit { command, .. } =
                    show_styles_manager(ui, &mut state, &docs[tab], &cat)
                {
                    command
                        .apply(&mut docs[usize::from(state.target_second_sub)])
                        .expect("apply delete");
                }
            });
        harness.run();
        harness
            .query_all_by_label("Delete")
            .last()
            .expect("script Delete")
            .click();
        harness.run();
        assert!(harness.query_by_label("Delete Anyway").is_some());
        harness.get_by_label("Second").click();
        harness.run();
        assert!(harness.query_by_label("Delete Anyway").is_none());
        assert!(docs.borrow().iter().all(|doc| doc.styles().count() == 1));
        harness
            .query_all_by_label("Default")
            .last()
            .expect("second style")
            .click();
        harness.run();
        harness
            .query_all_by_label("Delete")
            .last()
            .expect("script Delete")
            .click();
        harness.run();
        harness.get_by_label("Delete Anyway").click();
        harness.run();
        assert_eq!(docs.borrow()[0].styles().count(), 1);
        assert_eq!(docs.borrow()[1].styles().count(), 0);
    }

    #[test]
    fn escape_cancels_pending_delete_and_import_panel_without_leaking_to_outer_shell() {
        use egui_kittest::Harness;
        use std::cell::RefCell;
        use std::rc::Rc;

        let mut script = ScriptFile::new_default();
        let ev_sec = script.ensure_events_section_mut();
        ev_sec.push_event(ass_core::AssEvent::dialogue(
            ass_core::AssTime::from_cs(0),
            ass_core::AssTime::from_cs(100),
            "hello",
        ));

        let cat_i18n = Catalog::for_locale(i18n_catalog::Locale::En);
        let mut init = StyleManagerState::new_in_memory();
        init.pending_delete = Some(PendingDeleteConfirm {
            style_name: "Default".to_owned(),
            in_use_count: 1,
        });
        init.import_panel.open = true;

        let shared = Rc::new(RefCell::new((init, false)));
        let st_ui = Rc::clone(&shared);
        let mut harness = Harness::builder()
            .with_size(Vec2::new(720.0, 500.0))
            .with_accessibility_check(false)
            .build_ui(move |ui| {
                let mut g = st_ui.borrow_mut();
                let (ref mut st, ref mut outer_escaped) = *g;
                let _ = show_styles_manager(ui, st, &script, &cat_i18n);
                if ui.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape)) {
                    *outer_escaped = true;
                }
            });
        harness.run();

        // First Esc closes pending_delete and consumes Escape so outer dialog stays open.
        harness.key_press(Key::Escape);
        harness.run();
        {
            let g = shared.borrow();
            assert!(
                g.0.pending_delete.is_none(),
                "Esc must cancel pending_delete"
            );
            assert!(
                g.0.import_panel.open,
                "second sub-panel stays open on first Esc"
            );
            assert!(!g.1, "outer shell must not receive consumed Escape");
        }

        // Second Esc closes import_panel and still consumes Escape.
        harness.key_press(Key::Escape);
        harness.run();
        {
            let g = shared.borrow();
            assert!(!g.0.import_panel.open, "Esc must close import_panel");
            assert!(!g.1, "outer shell must not receive consumed Escape");
        }

        // Third Esc passes through to outer shell when all sub-panels are closed.
        harness.key_press(Key::Escape);
        harness.run();
        assert!(
            shared.borrow().1,
            "outer shell closes once sub-panels are dismissed"
        );
    }

    #[test]
    fn style_manager_conflict_policy_ui_delete_err_param_vi_and_host_import_request() {
        use egui_kittest::Harness;
        use egui_kittest::kittest::Queryable as _;
        use std::cell::RefCell;
        use std::rc::Rc;

        // 1. H07-11 Part 2: Vietnamese delete failure formats { $err } instead of raw fallback.
        let broken_script = ScriptFile::new_default();
        let cat_vi = Catalog::for_locale(i18n_catalog::Locale::Vi);
        let cat_en = Catalog::for_locale(i18n_catalog::Locale::En);
        let mut mgr_err = StyleManagerState::new_in_memory();
        mgr_err.pending_delete = Some(PendingDeleteConfirm {
            style_name: "NonExistentStyle".to_owned(),
            in_use_count: 1,
        });
        let st_err = Rc::new(RefCell::new(mgr_err));
        let st_err_ui = Rc::clone(&st_err);
        let cat_vi_ui = cat_vi.clone();
        let fonts_vi = ui_theme::build_fast_font_definitions();
        let mut h_err_inited = false;
        let mut h_err = Harness::builder()
            .with_size(Vec2::new(720.0, 520.0))
            .with_accessibility_check(false)
            .build_ui(move |ui| {
                if !h_err_inited {
                    ui.ctx().set_fonts(fonts_vi.clone());
                    h_err_inited = true;
                }
                let mut g = st_err_ui.borrow_mut();
                let _ = show_styles_manager(ui, &mut g, &broken_script, &cat_vi_ui);
            });
        h_err.run();
        let del_anyway_vi = cat_vi.get("dlg-styles-delete-anyway").unwrap_or("Vẫn xóa");
        h_err.get_by_label(del_anyway_vi).click();
        h_err.run();
        let err_status = st_err
            .borrow()
            .status_message
            .clone()
            .expect("delete failure status");
        assert!(
            !err_status.contains("Failed to delete style"),
            "Vi delete failure leaked English fallback (likely wrong $err param): {err_status}"
        );
        assert!(
            !err_status.contains("$err"),
            "unsubstituted $err placeholder in status: {err_status}"
        );

        // 2. H10B-07 + V02-NEW-02: ConflictPolicy ComboBox updates state and Copy uses chosen policy,
        // and clicking "Import from script..." queues pending_import_browse when host_handles_import_browse is true.
        let script = ass_core::parse_ass(
            "[V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\n\
             Style: Default,Arial,48,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1\n",
        )
        .value;
        let mut mgr = StyleManagerState::new_in_memory();
        mgr.host_handles_import_browse = true;
        if let Some(cat) = mgr.active_catalog_mut() {
            cat.styles[0].set_fontsize(72.0);
        }
        let st_rc = Rc::new(RefCell::new(mgr));
        let st_ui = Rc::clone(&st_rc);
        let cat_en_ui = cat_en.clone();
        let script_ui = script.clone();
        let mut h = Harness::builder()
            .with_size(Vec2::new(720.0, 560.0))
            .with_accessibility_check(false)
            .build_ui(move |ui| {
                let mut g = st_ui.borrow_mut();
                let _ = show_styles_manager(ui, &mut g, &script_ui, &cat_en_ui);
            });
        h.run();
        assert!(h.query_by_label("On conflict:").is_some());
        h.get_by_label("Import from script...").click();
        h.run();
        assert!(
            st_rc.borrow().pending_import_browse,
            "Import from script must signal pending_import_browse instead of invoking unparented rfd"
        );

        h.get_by_role_and_label(egui::accesskit::Role::ComboBox, "On conflict:")
            .click();
        h.run();
        let overwrite_lbl = cat_en
            .get("dlg-styles-conflict-overwrite")
            .unwrap_or("Overwrite");
        h.get_by_label(overwrite_lbl).click();
        h.run();
        assert_eq!(st_rc.borrow().conflict_policy, ConflictPolicy::Overwrite);

        h.get_by_role_and_label(egui::accesskit::Role::ComboBox, "On conflict:")
            .click();
        h.run();
        let skip_lbl = cat_en.get("dlg-styles-conflict-skip").unwrap_or("Skip");
        h.get_by_label(skip_lbl).click();
        h.run();
        assert_eq!(st_rc.borrow().conflict_policy, ConflictPolicy::Skip);
    }

    #[test]
    fn n27_style_manager_no_spring_repaint_on_second_sub_tab_switch() {
        let script = ScriptFile::new_default();
        let cat = Catalog::for_locale(i18n_catalog::Locale::En);
        let ctx = egui::Context::default();
        ctx.set_fonts(ui_theme::build_font_definitions(
            &ui_theme::FontConfig::default(),
        ));
        let mut state = StyleManagerState {
            second_sub_available: true,
            target_second_sub: false,
            ..StyleManagerState::default()
        };
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::Vec2::new(720.0, 560.0));

        let run_at = |t: f64, st: &mut StyleManagerState| {
            let mut out = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(screen),
                    time: Some(t),
                    ..Default::default()
                },
                |ui| {
                    egui::CentralPanel::default().show(ui, |ui| {
                        let _ = show_styles_manager(ui, st, &script, &cat);
                    });
                },
            );
            out.textures_delta.clear();
            out.viewport_output
                .get(&egui::ViewportId::ROOT)
                .map(|v| v.repaint_delay)
        };

        // Warm up initial layout.
        let _ = run_at(0.0, &mut state);
        let _ = run_at(0.1, &mut state);

        // Flip Main -> Second tab and step 2 frames later; without the unused toggle spring,
        // there must be no continuous animation repaint scheduled.
        state.target_second_sub = true;
        let _ = run_at(1.0, &mut state);
        let delay = run_at(1.016, &mut state);
        assert!(
            delay.is_none_or(|d| d >= std::time::Duration::from_secs(1)),
            "N27(4): unused eval_toggle_spring requested animation repaint after tab switch: {delay:?}"
        );
    }

    #[test]
    fn n27_style_manager_localizes_save_error_in_vi() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut state = StyleManagerState::with_storage_dir(dir.path().to_path_buf());
        assert!(state.create_catalog("BlockedSave"));
        state
            .active_catalog_mut()
            .expect("active catalog")
            .styles
            .push(AssStyle::default());
        let sty_path = dir.path().join("BlockedSave.sty");
        let _ = std::fs::remove_file(&sty_path);
        std::fs::create_dir(&sty_path).expect("block sty file with directory");

        let cat_vi = Catalog::for_locale(i18n_catalog::Locale::Vi);
        let mut other = AssStyle::default();
        other.set_name("Other");
        state
            .active_catalog_mut()
            .expect("active")
            .styles
            .push(other);
        let before = state.active_catalog_ref().expect("active").styles.clone();
        let selection = state.selected_storage;
        assert!(!state.move_storage_style_with_catalog(0, 1, Some(&cat_vi)));
        assert_eq!(state.active_catalog_ref().expect("active").styles, before);
        assert_eq!(state.selected_storage, selection);
        assert!(
            state
                .status_message
                .as_deref()
                .expect("error")
                .contains("Không thể lưu")
        );
        let edited = AssStyle::default();
        let err = state
            .try_update_storage_style_localized("BlockedSave", 0, edited, &cat_vi)
            .expect_err("saving over directory must fail");
        assert!(
            err.contains("Không thể lưu kho lưu trữ"),
            "N27(4): expected Vietnamese localized save error, got: {err:?}"
        );
    }

    #[test]
    fn ass_04_load_import_and_copy_style_clear_foreign_raw_line() {
        use egui_kittest::Harness;
        use egui_kittest::kittest::Queryable;
        use i18n_catalog::Locale;
        use std::cell::RefCell;
        use std::rc::Rc;

        fn assert_alien_fields(style: &AssStyle) {
            assert_eq!(style.fontname(), "SourceSans");
            assert!((style.fontsize() - 54.0).abs() < 0.001);
            assert_eq!(style.bold(), -1);
            assert_eq!(style.margin_v(), 42);
        }

        fn assert_alien_roundtrip(doc: &ScriptFile, ctx: &str) {
            let roundtrip = ass_core::parse_ass(&ass_core::serialize_ass(doc)).value;
            let alien = roundtrip
                .styles()
                .find(|s| s.name() == "Alien")
                .unwrap_or_else(|| panic!("{ctx}: missing style Alien"));
            assert_alien_fields(alien);
        }

        let reordered_ass = "\
[Script Info]
ScriptType: v4.00+

[V4+ Styles]
Format: Fontname, Name, Fontsize, Bold, MarginV
Style: SourceSans,Alien,54,-1,42
";
        let dir = tempfile::tempdir().expect("tempdir");
        let import_path = dir.path().join("reordered.ass");
        fs::write(&import_path, reordered_ass).expect("write import ass");

        let mut import_state = StyleManagerState::new_in_memory();
        let loaded = import_state
            .load_import_script_file(&import_path)
            .expect("load reordered ass");
        assert_eq!(loaded, 1);
        assert!(
            !import_state.import_panel.loaded_styles[0].has_cached_raw_line(),
            "loaded import preview styles must not carry source-schema raw_line"
        );

        let mut dest_doc = ScriptFile::new_default();
        let Some(StyleManagerUiAction::CommitScriptEdit { command, .. }) =
            import_state.build_import_command(&dest_doc)
        else {
            panic!("expected import command");
        };
        command.apply(&mut dest_doc).expect("apply import command");
        assert_alien_roundtrip(&dest_doc, "imported");

        let src_script = ass_core::parse_ass(reordered_ass).value;
        let cat = Catalog::for_locale(Locale::En);
        let mut state_val = StyleManagerState::with_storage_dir(dir.path().to_path_buf());
        state_val.second_sub_available = true;
        state_val.selected_script = Some(0);
        let state = Rc::new(RefCell::new(state_val));
        let state_ui = Rc::clone(&state);
        let emitted: Rc<RefCell<Vec<StyleManagerUiAction>>> = Rc::new(RefCell::new(Vec::new()));
        let emitted_ui = Rc::clone(&emitted);
        let mut harness = Harness::builder()
            .with_size(Vec2::new(760.0, 620.0))
            .with_accessibility_check(false)
            .build_ui(move |ui| {
                let mut st = state_ui.borrow_mut();
                let act = show_styles_manager(ui, &mut st, &src_script, &cat);
                if !matches!(act, StyleManagerUiAction::None) {
                    emitted_ui.borrow_mut().push(act);
                }
            });
        harness.run();
        harness
            .get_by_label("Copy style to the other subtitle")
            .click();
        harness.run();
        harness.get_by_label("<- Copy to storage").click();
        harness.run();

        let copied = emitted
            .borrow()
            .iter()
            .find_map(|act| match act {
                StyleManagerUiAction::CopyStyleToOther { style, to_second } if *to_second => {
                    Some(style.clone())
                }
                _ => None,
            })
            .expect("CopyStyleToOther must be emitted");
        assert!(
            !copied.has_cached_raw_line(),
            "CopyStyleToOther style must not retain source-schema raw_line"
        );
        let mut second_doc = ScriptFile::new_default();
        second_doc
            .ensure_styles_section_mut()
            .insert_style(1, copied);
        assert_alien_roundtrip(&second_doc, "CopyStyleToOther");

        let reloaded = StyleManagerState::with_storage_dir(dir.path().to_path_buf());
        let stored_alien = reloaded
            .active_catalog_ref()
            .expect("active storage catalog")
            .styles
            .iter()
            .find(|s| s.name() == "Alien")
            .expect("stored style must preserve Name after disk reload");
        assert_alien_fields(stored_alien);
    }

    fn assert_m4_sort_consistency() {
        use egui_kittest::Harness;
        use egui_kittest::kittest::Queryable as _;
        use i18n_catalog::Locale;
        use std::cell::RefCell;
        use std::rc::Rc;

        let script = ass_core::parse_ass(
            "[V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\n\
             Style: ßeta,Arial,48,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1\n\
             Style: zeta,Arial,48,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1\n",
        )
        .value;
        let mut state = StyleManagerState::new_in_memory();
        if let Some(c) = state.active_catalog_mut() {
            c.styles = script.styles().cloned().collect();
        }
        let cat = Catalog::for_locale(Locale::En);
        let shared = Rc::new(RefCell::new((state, script)));
        let ui_shared = Rc::clone(&shared);
        let mut harness = Harness::builder()
            .with_size(Vec2::new(760.0, 540.0))
            .with_accessibility_check(false)
            .build_ui(move |ui| {
                let mut g = ui_shared.borrow_mut();
                let (ref mut st, ref mut sc) = *g;
                if let StyleManagerUiAction::CommitScriptEdit { command, .. } =
                    show_styles_manager(ui, st, sc, &cat)
                {
                    command.apply(sc).expect("apply script sort");
                }
            });
        harness.run();
        harness
            .query_all_by_label("Sort styles alphabetically")
            .next()
            .expect("storage sort")
            .click();
        harness.run();
        harness
            .query_all_by_label("Sort styles alphabetically")
            .nth(1)
            .expect("script sort")
            .click();
        harness.run();

        let g = shared.borrow();
        let stor_names: Vec<&str> =
            g.0.active_catalog_ref()
                .expect("cat")
                .styles
                .iter()
                .map(AssStyle::name)
                .collect();
        let sc_names: Vec<&str> = g.1.styles().map(AssStyle::name).collect();
        assert_eq!(
            stor_names, sc_names,
            "Storage sort ({stor_names:?}) and Script sort ({sc_names:?}) must use identical comparator"
        );
    }

    fn assert_m4_keyboard_navigation() {
        use egui_kittest::Harness;
        use egui_kittest::kittest::Queryable as _;
        use i18n_catalog::Locale;
        use std::cell::RefCell;
        use std::rc::Rc;

        let script = ass_core::parse_ass(
            "[V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\n\
             Style: UsedScript,Arial,48,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1\n\
             Style: UnusedScript,Arial,48,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1\n\n\
             [Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n\
             Dialogue: 0,0:00:00.00,0:00:02.00,UsedScript,,0,0,0,,Line\n",
        )
        .value;
        let mut state = StyleManagerState::new_in_memory();
        let tmpl = script.styles().next().cloned().expect("tmpl");
        let mut stor0 = tmpl.clone();
        stor0.set_name("StorOne".to_owned());
        let mut stor1 = tmpl;
        stor1.set_name("StorTwo".to_owned());
        if let Some(c) = state.active_catalog_mut() {
            c.styles = vec![stor0, stor1];
        }
        let cat = Catalog::for_locale(Locale::En);
        let emitted: Rc<RefCell<Vec<StyleManagerUiAction>>> = Rc::new(RefCell::new(Vec::new()));
        let emitted_ui = Rc::clone(&emitted);
        let shared = Rc::new(RefCell::new((state, script)));
        let ui_shared = Rc::clone(&shared);
        let mut harness = Harness::builder()
            .with_size(Vec2::new(760.0, 560.0))
            .with_accessibility_check(false)
            .build_ui(move |ui| {
                let mut g = ui_shared.borrow_mut();
                let (ref mut st, ref mut sc) = *g;
                let act = show_styles_manager(ui, st, sc, &cat);
                if !matches!(act, StyleManagerUiAction::None) {
                    emitted_ui.borrow_mut().push(act.clone());
                    if let StyleManagerUiAction::CommitScriptEdit { command, .. } = act {
                        command.apply(sc).expect("apply script edit");
                    }
                }
            });
        harness.run();

        harness.get_by_label("StorOne").click();
        harness.run();
        harness.key_press(Key::ArrowDown);
        harness.run();
        assert_eq!(shared.borrow().0.selected_storage, Some(1));
        harness.key_press(Key::ArrowUp);
        harness.run();
        assert_eq!(shared.borrow().0.selected_storage, Some(0));
        harness.key_press(Key::Enter);
        harness.run();
        assert!(matches!(
            emitted.borrow().last(),
            Some(StyleManagerUiAction::OpenStorageStyleEditor { index: 0, .. })
        ));
        harness.key_press(Key::Delete);
        harness.run();
        assert_eq!(
            shared
                .borrow()
                .0
                .active_catalog_ref()
                .expect("cat")
                .styles
                .len(),
            1
        );

        harness.get_by_label("UsedScript").click();
        harness.run();
        harness.key_press(Key::ArrowDown);
        harness.run();
        assert_eq!(shared.borrow().0.selected_script, Some(1));
        harness.key_press(Key::Enter);
        harness.run();
        assert!(matches!(
            emitted.borrow().last(),
            Some(StyleManagerUiAction::OpenScriptStyleEditor(n)) if n == "UnusedScript"
        ));
        harness.key_press(Key::Delete);
        harness.run();
        assert_eq!(shared.borrow().1.styles().count(), 1);
        harness.key_press(Key::Delete);
        harness.run();
        assert!(shared.borrow().0.pending_delete.is_some());
    }

    fn assert_s6_localized_new_and_copy() {
        use egui_kittest::Harness;
        use egui_kittest::kittest::Queryable as _;
        use i18n_catalog::Locale;
        use std::cell::RefCell;
        use std::rc::Rc;

        let script = ass_core::parse_ass(
            "[V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\n\
             Style: Sign,Arial,36,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,8,10,10,10,1\n",
        )
        .value;
        let mut state = StyleManagerState::new_in_memory();
        let mut s_stor = script.styles().next().cloned().expect("sign");
        s_stor.set_name("Sign".to_owned());
        if let Some(c) = state.active_catalog_mut() {
            c.styles = vec![s_stor];
        }
        state.selected_storage = Some(0);
        state.selected_script = Some(0);
        let cat_vi = Catalog::for_locale(Locale::Vi);
        let cat_vi_ui = cat_vi.clone();
        let fonts = ui_theme::build_font_definitions(&ui_theme::FontConfig::default());
        let shared = Rc::new(RefCell::new((state, script)));
        let ui_shared = Rc::clone(&shared);
        let mut inited = false;
        let mut harness = Harness::builder()
            .with_size(Vec2::new(760.0, 520.0))
            .with_accessibility_check(false)
            .build_ui(move |ui| {
                if !inited {
                    ui.ctx().set_fonts(fonts.clone());
                    inited = true;
                }
                let mut g = ui_shared.borrow_mut();
                let (ref mut st, ref mut sc) = *g;
                if let StyleManagerUiAction::CommitScriptEdit { command, .. } =
                    show_styles_manager(ui, st, sc, &cat_vi_ui)
                {
                    command.apply(sc).expect("apply vi edit");
                }
            });
        harness.run();

        let new_vi = cat_vi.get("btn-new").unwrap_or("Mới");
        let copy_vi = cat_vi.get("btn-copy").unwrap_or("Sao chép");
        harness
            .query_all_by_label(new_vi)
            .nth(2)
            .expect("script New")
            .click();
        harness.run();
        harness
            .query_all_by_label(copy_vi)
            .next()
            .expect("storage Copy")
            .click();
        harness.run();
        harness
            .query_all_by_label("Sign")
            .last()
            .expect("script Sign")
            .click();
        harness.run();
        harness
            .query_all_by_label(copy_vi)
            .nth(1)
            .expect("script Copy")
            .click();
        harness.run();

        let g = shared.borrow();
        let script_names: Vec<&str> = g.1.styles().map(AssStyle::name).collect();
        let stor_names: Vec<&str> =
            g.0.active_catalog_ref()
                .expect("cat")
                .styles
                .iter()
                .map(AssStyle::name)
                .collect();
        assert!(script_names.contains(&"Style mới"));
        assert!(script_names.contains(&"Bản sao của Sign"));
        assert!(stor_names.contains(&"Bản sao của Sign"));
    }

    #[test]
    fn w24_m4_s6_sort_consistency_keyboard_nav_and_localized_new_copy() {
        assert_m4_sort_consistency();
        assert_m4_keyboard_navigation();
        assert_s6_localized_new_and_copy();
    }
}
