//! Aegisub 3.5.1-style "Open autosave file" dialog (`Files` left list, `Versions` right list,
//! `Open` / `Cancel` bottom-right buttons, double-click to open, Esc to cancel, lazy population
//! via [`autosave::list_autosave_groups`]).

use std::path::{Path, PathBuf};

use autosave::{AutosaveFileGroup, list_autosave_groups, list_autosave_groups_in_dirs};
use egui::{Key, RichText, ScrollArea, Ui};
use i18n_catalog::Catalog;

/// Action returned by [`show_open_autosave_dialog`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OpenAutosaveAction {
    None,
    Open(PathBuf),
    Cancel,
}

/// Persistent UI state for the Aegisub-style "Open autosave file" dialog.
#[derive(Debug, Clone, Default)]
pub struct OpenAutosaveDialogState {
    pub open: bool,
    pub autosave_dir: Option<PathBuf>,
    pub fallback_dir: Option<PathBuf>,
    pub groups: Vec<AutosaveFileGroup>,
    pub selected_file: Option<usize>,
    pub selected_version: Option<usize>,
    pub load_error: Option<String>,
    loaded: bool,
}

impl OpenAutosaveDialogState {
    /// Creates a closed dialog state bound to `autosave_dir` (loads lazily when opened).
    #[must_use]
    pub const fn new(autosave_dir: PathBuf) -> Self {
        Self {
            open: false,
            autosave_dir: Some(autosave_dir),
            fallback_dir: None,
            groups: Vec::new(),
            selected_file: None,
            selected_version: None,
            load_error: None,
            loaded: false,
        }
    }

    /// Opens the dialog for `autosave_dir` and marks it to populate lazily on the next render.
    pub fn open_for_dir(&mut self, autosave_dir: PathBuf) {
        self.autosave_dir = Some(autosave_dir);
        self.fallback_dir = None;
        self.open = true;
        self.loaded = false;
        self.load_error = None;
    }

    /// Opens the dialog for primary `autosave_dir` and optional `fallback_dir`, marking it to
    /// populate lazily on the next render.
    pub fn open_for_dirs(&mut self, autosave_dir: PathBuf, fallback_dir: Option<PathBuf>) {
        self.autosave_dir = Some(autosave_dir);
        self.fallback_dir = fallback_dir;
        self.open = true;
        self.loaded = false;
        self.load_error = None;
    }

    /// Opens the dialog with pre-populated document groups (useful for tests or background loads).
    pub fn open_with_groups(&mut self, groups: Vec<AutosaveFileGroup>) {
        self.groups = groups;
        self.open = true;
        self.loaded = true;
        self.load_error = None;
        self.reset_selection();
    }

    /// Reloads document groups from `self.autosave_dir` (and `self.fallback_dir`, if configured).
    pub fn refresh(&mut self) {
        self.loaded = true;
        self.load_error = None;
        let groups_res = if self.fallback_dir.is_some() {
            let dirs = self
                .autosave_dir
                .iter()
                .chain(self.fallback_dir.iter())
                .map(PathBuf::as_path);
            list_autosave_groups_in_dirs(dirs).map(|report| report.groups)
        } else if let Some(dir) = self.autosave_dir.as_deref() {
            list_autosave_groups(dir)
        } else {
            self.groups.clear();
            self.selected_file = None;
            self.selected_version = None;
            return;
        };
        match groups_res {
            Ok(groups) => {
                self.groups = groups;
                self.reset_selection();
            }
            Err(err) => {
                self.groups.clear();
                self.selected_file = None;
                self.selected_version = None;
                self.load_error = Some(err.to_string());
            }
        }
    }

    /// Lazily populates `groups` if the dialog has not loaded yet.
    pub fn ensure_loaded(&mut self) {
        if !self.loaded && (self.autosave_dir.is_some() || self.fallback_dir.is_some()) {
            self.refresh();
        }
    }

    /// Closes the dialog without selecting an autosave file.
    pub const fn close(&mut self) {
        self.open = false;
    }

    /// Returns the path of the currently selected autosave version, if any.
    #[must_use]
    pub fn selected_version_path(&self) -> Option<&Path> {
        let file_idx = self.selected_file?;
        let ver_idx = self.selected_version?;
        self.groups
            .get(file_idx)
            .and_then(|g| g.versions.get(ver_idx))
            .map(|v| v.path.as_path())
    }

    fn reset_selection(&mut self) {
        if self.groups.is_empty() {
            self.selected_file = None;
            self.selected_version = None;
        } else {
            self.selected_file = Some(0);
            self.selected_version = (!self.groups[0].versions.is_empty()).then_some(0);
        }
    }

    fn clamp_selection(&mut self) {
        let Some(file_idx) = self.selected_file else {
            self.selected_version = None;
            return;
        };
        if self.groups.is_empty() {
            self.selected_file = None;
            self.selected_version = None;
            return;
        }
        let clamped_file = file_idx.min(self.groups.len() - 1);
        self.selected_file = Some(clamped_file);
        let ver_len = self.groups[clamped_file].versions.len();
        if ver_len == 0 {
            self.selected_version = None;
        } else if let Some(ver_idx) = self.selected_version {
            self.selected_version = Some(ver_idx.min(ver_len - 1));
        }
    }
}

fn show_open_autosave_panes(
    ui: &mut Ui,
    state: &mut OpenAutosaveDialogState,
    catalog: &Catalog,
    just_opened: bool,
) -> OpenAutosaveAction {
    let mut action = OpenAutosaveAction::None;
    let files_heading = catalog.get("open-autosave-files").unwrap_or("Files");
    let versions_heading = catalog.get("open-autosave-versions").unwrap_or("Versions");
    let empty_label = catalog
        .get("dlg-autosave-empty")
        .unwrap_or("No autosave files found.");
    let select_file_hint = catalog
        .get("dlg-autosave-no-file-selected")
        .unwrap_or("Select a file to inspect saved versions.");

    ui.horizontal(|ui| {
        // Left pane: Files (one entry per document, newest first).
        let left_w = 340.0_f32;
        ui.vertical(|ui| {
            ui.set_width(left_w);
            ui.set_max_width(left_w);
            ui.label(RichText::new(files_heading).strong());
            ui_theme::sunken_list_frame(ui).show(ui, |ui| {
                ScrollArea::vertical()
                    .id_salt("open_autosave_files_list")
                    .min_scrolled_height(180.0)
                    .max_height(260.0)
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        ui.set_min_size(egui::vec2(ui.available_width(), 180.0));
                        if state.groups.is_empty() {
                            ui.label(RichText::new(empty_label).weak());
                        } else {
                            for (idx, group) in state.groups.iter().enumerate() {
                                let is_selected = state.selected_file == Some(idx);
                                let resp = ui.selectable_label(is_selected, &group.display_name);
                                if just_opened && idx == 0 {
                                    resp.request_focus();
                                }
                                if resp.clicked() {
                                    state.selected_file = Some(idx);
                                    state.selected_version =
                                        (!group.versions.is_empty()).then_some(0);
                                }
                            }
                        }
                    });
            });
        });

        ui.add_space(6.0);

        // Right pane: Versions (timestamps for selected file, newest first).
        let right_w = ui.available_width().max(210.0);
        ui.vertical(|ui| {
            ui.set_width(right_w);
            ui.set_max_width(right_w);
            ui.label(RichText::new(versions_heading).strong());
            ui_theme::sunken_list_frame(ui).show(ui, |ui| {
                ScrollArea::vertical()
                    .id_salt("open_autosave_versions_list")
                    .min_scrolled_height(180.0)
                    .max_height(260.0)
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        ui.set_min_size(egui::vec2(ui.available_width(), 180.0));
                        if let Some(file_idx) = state.selected_file
                            && let Some(group) = state.groups.get(file_idx)
                        {
                            for (v_idx, ver) in group.versions.iter().enumerate() {
                                let is_selected = state.selected_version == Some(v_idx);
                                let resp = ui.selectable_label(is_selected, &ver.display_time);
                                if resp.double_clicked() {
                                    state.selected_version = Some(v_idx);
                                    state.open = false;
                                    action = OpenAutosaveAction::Open(ver.path.clone());
                                } else if resp.clicked() {
                                    state.selected_version = Some(v_idx);
                                }
                            }
                        } else {
                            ui.label(RichText::new(select_file_hint).weak());
                        }
                    });
            });
        });
    });
    action
}

/// Renders the Aegisub 3.5.1-style "Open autosave file" dialog.
///
/// Layout:
/// - Left list: `Files` (one entry per document, newest first)
/// - Right list: `Versions` (timestamps for the selected document, newest first)
/// - Bottom right: `Open` (enabled only when a version is selected) and `Cancel`
/// - Double-clicking a version opens it immediately; pressing `Escape` or `Cancel` closes.
pub fn show_open_autosave_dialog(
    ui: &mut Ui,
    state: &mut OpenAutosaveDialogState,
    catalog: &Catalog,
) -> OpenAutosaveAction {
    state.ensure_loaded();
    state.clamp_selection();

    let cur_pass = ui.ctx().cumulative_pass_nr();
    let pass_id = ui.make_persistent_id("hlouis_open_autosave_last_pass");
    let prev_pass = ui.ctx().data(|d| d.get_temp::<u64>(pass_id)).unwrap_or(0);
    let just_opened = cur_pass.saturating_sub(prev_pass) > 1;
    ui.ctx().data_mut(|d| d.insert_temp(pass_id, cur_pass));

    let error_color = ui.visuals().error_fg_color;
    if let Some(err) = &state.load_error {
        ui.label(RichText::new(err).color(error_color));
        ui.separator();
    }

    let mut action = show_open_autosave_panes(ui, state, catalog, just_opened);

    let selected_path = state.selected_version_path().map(Path::to_path_buf);
    let open_label = catalog.get("btn-open").unwrap_or("Open");
    let cancel_label = catalog.get("btn-cancel").unwrap_or("Cancel");
    let open_enabled = selected_path.is_some();

    let [open_clicked, cancel_clicked] = ui_theme::dialog_footer_buttons(
        ui,
        [
            (open_label, open_enabled, true),
            (cancel_label, true, false),
        ],
    );
    if open_clicked && let Some(path) = selected_path.as_ref() {
        state.open = false;
        action = OpenAutosaveAction::Open(path.clone());
    } else if cancel_clicked {
        state.open = false;
        action = OpenAutosaveAction::Cancel;
    }

    if action == OpenAutosaveAction::None {
        if open_enabled
            && ui.input(|i| i.key_pressed(Key::Enter))
            && let Some(path) = selected_path
        {
            state.open = false;
            action = OpenAutosaveAction::Open(path);
        } else if ui.input(|i| i.key_pressed(Key::Escape)) {
            state.open = false;
            action = OpenAutosaveAction::Cancel;
        }
    }

    action
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui_kittest::Harness;
    use egui_kittest::kittest::Queryable;
    use i18n_catalog::Locale;
    use std::cell::RefCell;
    use std::fs;
    use std::rc::Rc;

    #[test]
    fn open_autosave_dialog_empty_directory_disables_open_and_cancels() {
        let dir = tempfile::tempdir().expect("tempdir");
        let state = Rc::new(RefCell::new(OpenAutosaveDialogState::new(
            dir.path().to_path_buf(),
        )));
        state.borrow_mut().open_for_dir(dir.path().to_path_buf());
        let last_action = Rc::new(RefCell::new(OpenAutosaveAction::None));
        let cat = Catalog::for_locale(Locale::En);

        let st = Rc::clone(&state);
        let act = Rc::clone(&last_action);
        let mut harness = Harness::builder()
            .with_accessibility_check(false)
            .build_ui(move |ui| {
                let res = show_open_autosave_dialog(ui, &mut st.borrow_mut(), &cat);
                if res != OpenAutosaveAction::None {
                    *act.borrow_mut() = res;
                }
            });
        harness.run();

        assert_eq!(state.borrow().groups.len(), 0);
        assert_eq!(state.borrow().selected_version_path(), None);
        assert_eq!(*last_action.borrow(), OpenAutosaveAction::None);

        // Clicking Cancel closes the dialog and returns Cancel.
        harness.get_by_label("Cancel").click();
        harness.run();
        assert_eq!(*last_action.borrow(), OpenAutosaveAction::Cancel);
        assert!(!state.borrow().open);
    }

    #[test]
    fn open_autosave_dialog_populates_selects_file_updates_versions_and_opens_selected_path() {
        let dir = tempfile::tempdir().expect("tempdir");
        let ep02_v1 = dir.path().join("ep02.AUTOSAVE.1700007200000-00000003.ass");
        let ep01_v2 = dir.path().join("ep01.AUTOSAVE.1700003600000-00000002.ass");
        let ep01_v1 = dir.path().join("ep01.AUTOSAVE.1700000000000-00000001.ass");
        fs::write(&ep02_v1, b"[Script Info]\nTitle: ep02\n").expect("write ep02");
        fs::write(&ep01_v2, b"[Script Info]\nTitle: ep01 v2\n").expect("write ep01 v2");
        fs::write(&ep01_v1, b"[Script Info]\nTitle: ep01 v1\n").expect("write ep01 v1");

        let state = Rc::new(RefCell::new(OpenAutosaveDialogState::default()));
        state.borrow_mut().open_for_dir(dir.path().to_path_buf());
        let last_action = Rc::new(RefCell::new(OpenAutosaveAction::None));
        let cat = Catalog::for_locale(Locale::En);

        let st = Rc::clone(&state);
        let act = Rc::clone(&last_action);
        let mut harness = Harness::builder()
            .with_accessibility_check(false)
            .build_ui(move |ui| {
                let res = show_open_autosave_dialog(ui, &mut st.borrow_mut(), &cat);
                if res != OpenAutosaveAction::None {
                    *act.borrow_mut() = res;
                }
            });
        harness.run();

        // Lazy load populated 2 groups, newest first: ep02 then ep01.
        assert_eq!(state.borrow().groups.len(), 2);
        assert_eq!(state.borrow().groups[0].display_name, "ep02");
        assert_eq!(state.borrow().groups[1].display_name, "ep01");
        assert_eq!(
            state.borrow().selected_version_path(),
            Some(ep02_v1.as_path())
        );

        // Selecting `ep01` updates the Versions pane to ep01's 2 versions (newest first).
        harness.get_by_label("ep01").click();
        harness.run();
        assert_eq!(state.borrow().selected_file, Some(1));
        assert_eq!(state.borrow().selected_version, Some(0));
        assert_eq!(
            state.borrow().selected_version_path(),
            Some(ep01_v2.as_path())
        );

        // Select the older version of ep01 and click Open.
        let older_time = state.borrow().groups[1].versions[1].display_time.clone();
        harness.get_by_label(&older_time).click();
        harness.run();
        assert_eq!(
            state.borrow().selected_version_path(),
            Some(ep01_v1.as_path())
        );

        harness.get_by_label("Open").click();
        harness.run();
        assert_eq!(
            *last_action.borrow(),
            OpenAutosaveAction::Open(ep01_v1.clone())
        );
        assert!(!state.borrow().open);
    }

    #[test]
    fn open_autosave_empty_wells_keep_full_min_height_and_show_placeholders() {
        let state = Rc::new(RefCell::new(OpenAutosaveDialogState {
            open: true,
            ..Default::default()
        }));
        let cat = Catalog::for_locale(Locale::En);
        let st = Rc::clone(&state);
        let mut harness = Harness::builder()
            .with_size(egui::vec2(680.0, 380.0))
            .with_accessibility_check(false)
            .build_ui(move |ui| {
                let _ = show_open_autosave_dialog(ui, &mut st.borrow_mut(), &cat);
            });
        harness.run();

        let empty_r = harness
            .get_by_label("No autosaved subtitle files found.")
            .rect();
        let sel_r = harness
            .get_by_label("Select a file to inspect saved versions.")
            .rect();
        let open_btn = harness.get_by_label("Open").rect();
        assert!(
            open_btn.top() - empty_r.top() >= 150.0,
            "empty Files scroll well collapsed: empty={empty_r:?} open={open_btn:?}"
        );
        assert!(
            open_btn.top() - sel_r.top() >= 150.0,
            "empty Versions scroll well collapsed: sel={sel_r:?} open={open_btn:?}"
        );
    }

    #[test]
    fn open_autosave_open_for_dirs_merges_fallback_when_primary_unreadable() {
        let primary = tempfile::tempdir().expect("primary parent");
        let broken_primary = primary.path().join("broken_primary");
        std::fs::write(&broken_primary, b"not a directory").expect("write blocking file");

        let fallback = tempfile::tempdir().expect("fallback");
        let fb_snap = fallback
            .path()
            .join("fb_ep.AUTOSAVE.1700000000100-00000001.ass");
        std::fs::write(
            &fb_snap,
            b"[Events]\nDialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,Fallback\n",
        )
        .expect("write fallback snap");

        let mut state = OpenAutosaveDialogState::default();
        state.open_for_dirs(broken_primary, Some(fallback.path().to_path_buf()));
        state.ensure_loaded();

        assert!(
            state.load_error.is_none(),
            "expected fallback rescue: {:?}",
            state.load_error
        );
        assert_eq!(state.groups.len(), 1);
        assert_eq!(state.groups[0].display_name, "fb_ep");
        assert_eq!(state.selected_version_path(), Some(fb_snap.as_path()));
    }
}
