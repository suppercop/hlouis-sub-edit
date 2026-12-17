//! Bridge between [`crate::EditorApp`], [`automation4::AutomationHost`],
//! [`ui_shell::AutomationMenuEntry`], and [`ui_dialogs::ActiveDialog`].

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::TryRecvError;
use std::time::{SystemTime, UNIX_EPOCH};

use ass_core::{AssEvent, EditCommand, EventsSection, KeyValueEntry, ScriptFile};
use automation4::{
    AutomationHost, AutomationPathContext, AutomationSandboxPolicy, AutomationScriptInfo,
    AutomationVideoContext, BackgroundMacroEvent, BackgroundMacroRunner, MacroLogEntry,
    MacroLogLevel, MacroOutcome, TextExtentsFactory, default_exe_automation_dir,
    default_user_automation_dir,
};
use document::CommitType;
use log_window::{LogLevel, LogRecord, RingLogBuffer};
use settings::AutomationPrefs;
use ui_dialogs::{ActiveDialog, AutoMacroProgress};
use ui_dialogs_extra::ExportAutomationFilterEntry;
use ui_shell::AutomationMenuEntry;

use crate::media::PickKind;
use crate::{AppError, EditorApp, text_extents};

/// Lazy-initialized Automation 4 runtime & background macro runner owned by [`EditorApp`].
#[derive(Default)]
pub struct AutomationState {
    pub host: AutomationHost,
    pub initialized: bool,
    pub active_runner: Option<BackgroundMacroRunner>,
    pub active_macro_cancel: Option<Arc<AtomicBool>>,
    pub active_macro_title: String,
    pub active_doc_instance_id: Option<u64>,
    pub active_start_commit_id: Option<u64>,
    pub wakeup: Option<Arc<dyn Fn() + Send + Sync>>,
    pub last_validation_key: Option<(u64, u64, Option<usize>, u64)>,
    cached_script: Option<(u64, u64, Arc<ScriptFile>)>,
    config_fingerprint: Option<(Vec<String>, Vec<String>)>,
}

impl AutomationState {
    /// Applies updated sandbox/autoload settings without forcing eager Lua startup on app boot.
    pub(crate) fn sync_settings(&mut self, prefs: &AutomationPrefs) {
        self.host.set_policy(AutomationSandboxPolicy {
            trace_level: prefs.trace_level,
            safe_sandbox: prefs.safe_sandbox,
            ..AutomationSandboxPolicy::default()
        });
        let fp = (prefs.autoload_dirs.clone(), prefs.extra_scripts.clone());
        if self.config_fingerprint.as_ref() != Some(&fp) {
            self.initialized = false;
            self.last_validation_key = None;
            self.cached_script = None;
        }
    }
}

pub(crate) fn path_context_for_app(
    current_path: Option<&PathBuf>,
    video_path: Option<&PathBuf>,
    audio_path: Option<&PathBuf>,
) -> AutomationPathContext {
    let data_dir = default_exe_automation_dir().and_then(|p| p.parent().map(Path::to_path_buf));
    let user_dir = crate::app_user_data_dir().or_else(default_user_automation_dir);
    AutomationPathContext {
        data_dir,
        user_dir: user_dir.clone(),
        temp_dir: Some(std::env::temp_dir()),
        local_dir: user_dir,
        script_path: current_path.cloned(),
        video_path: video_path.cloned(),
        audio_path: audio_path.cloned(),
    }
}

fn configure_host_paths_and_policy(app: &mut EditorApp) {
    let prefs = &app.shell.settings.automation;
    app.automation.host.set_policy(AutomationSandboxPolicy {
        trace_level: prefs.trace_level,
        safe_sandbox: prefs.safe_sandbox,
        ..AutomationSandboxPolicy::default()
    });

    let pctx = path_context_for_app(
        app.current_path.as_ref(),
        app.video_path.as_ref(),
        app.audio_path.as_ref(),
    );

    let extras: Vec<PathBuf> = prefs
        .extra_scripts
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(|s| PathBuf::from(pctx.decode_path(s)))
        .collect();

    let mut dirs: Vec<PathBuf> = Vec::new();
    let mut incs: Vec<PathBuf> = Vec::new();
    for raw in &prefs.autoload_dirs {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let decoded = PathBuf::from(pctx.decode_path(trimmed));
        if !dirs.contains(&decoded) {
            if let Some(parent) = decoded.parent() {
                let inc = parent.join("include");
                if !incs.contains(&inc) {
                    incs.push(inc);
                }
            }
            dirs.push(decoded);
        }
    }
    app.automation.host.configure_paths(dirs, incs, extras);

    app.automation.config_fingerprint =
        Some((prefs.autoload_dirs.clone(), prefs.extra_scripts.clone()));
}

/// Ensures bundled/autoload/extra `.lua` scripts have been loaded cleanly at least once.
pub fn ensure_loaded(app: &mut EditorApp) {
    let _ = ensure_loaded_checked(app);
}

fn ensure_loaded_checked(app: &mut EditorApp) -> Result<(), String> {
    if app.automation.initialized {
        return Ok(());
    }
    configure_host_paths_and_policy(app);
    let reload_err = match app.automation.host.reload_all() {
        Ok(_) => None,
        Err(err) => {
            let msg = err.to_string();
            app.shell.ring_log.push(LogRecord {
                timestamp_ms: now_millis(),
                level: LogLevel::Error,
                target: "automation".to_owned(),
                message: msg.clone(),
            });
            Some(msg)
        }
    };
    log_script_load_errors(&app.shell.ring_log, &app.automation.host.scripts());
    sync_ui_state(app);
    app.automation.initialized = true;
    app.automation.last_validation_key = None;
    match reload_err {
        Some(err) => Err(err),
        None => Ok(()),
    }
}

/// Synchronizes `ui-shell`'s dynamic Automation menu entries and Manager dialog tables.
pub fn sync_ui_state(app: &mut EditorApp) {
    let scripts: Vec<AutomationScriptInfo> =
        app.automation.host.scripts().into_iter().cloned().collect();
    let macros = app.automation.host.macros().to_vec();
    let dirs = app
        .automation
        .host
        .autoload_dirs()
        .iter()
        .map(|p| p.to_string_lossy().into_owned())
        .collect();

    let menu_entries: Vec<AutomationMenuEntry> = macros
        .iter()
        .map(|m| AutomationMenuEntry {
            macro_id: m.macro_id.clone(),
            menu_path: m.name.clone(),
            description: m.description.clone(),
            enabled: true,
            is_bundled: scripts
                .iter()
                .any(|s| s.script_id == m.script_id && s.is_bundled),
        })
        .collect();

    app.shell.dialogs.automation_mgr.sync(scripts, macros, dirs);

    app.shell.automation_macros = menu_entries;
    let prev_enabled: BTreeMap<String, bool> = app
        .shell
        .export_dialog
        .automation_filters
        .iter()
        .map(|entry| (entry.id.clone(), entry.enabled))
        .collect();
    let filter_entries = app
        .automation
        .host
        .filters()
        .iter()
        .map(|spec| ExportAutomationFilterEntry {
            id: spec.filter_id.clone(),
            name: spec.name.clone(),
            description: spec.description.clone(),
            priority: spec.priority,
            enabled: prev_enabled.get(&spec.filter_id).copied().unwrap_or(false),
        })
        .collect();
    app.shell
        .export_dialog
        .set_automation_filters(filter_entries);
}

/// Called strictly on frames where the Automation menu popup is open (`lazy init + cached validation`).
pub fn on_automation_menu_open(app: &mut EditorApp) {
    ensure_loaded(app);
    let commit_id = app.shell.doc.commit_id();
    let instance_id = app.shell.doc.instance_id();
    let key = (
        instance_id,
        commit_id,
        app.shell.doc.active_line(),
        hash_selection(app.shell.doc.selection()),
    );
    if app.automation.last_validation_key == Some(key) {
        return;
    }
    let script_arc = match &app.automation.cached_script {
        Some((inst, cid, arc)) if *inst == instance_id && *cid == commit_id => Arc::clone(arc),
        _ => {
            let arc = Arc::new(app.shell.doc.snapshot_script_with_pending_amend());
            app.automation.cached_script = Some((instance_id, commit_id, Arc::clone(&arc)));
            arc
        }
    };
    let flags = app.automation.host.validate_all_macros_shared(
        script_arc,
        app.shell.doc.selection(),
        app.shell.doc.active_line(),
    );
    for entry in &mut app.shell.automation_macros {
        entry.enabled = flags.get(&entry.macro_id).copied().unwrap_or(true);
    }
    app.automation.last_validation_key = Some(key);
}

fn run_automation_reload_all(app: &mut EditorApp) -> Result<bool, AppError> {
    app.automation.initialized = false;
    app.automation.last_validation_key = None;
    app.automation.cached_script = None;
    if let Err(err_str) = ensure_loaded_checked(app) {
        let msg = app.fmt_msg(
            "err-auto-reload-failed",
            &[("error", &err_str)],
            &format!("Failed to reload Automation scripts: {err_str}"),
        );
        app.shell.dialogs.automation_mgr.status_msg = Some(msg.clone());
        if app.shell.dialogs.open == Some(ActiveDialog::AutomationManager) {
            app.notify_dialog_inline_error(msg);
            return Ok(true);
        }
        app.notify_error(msg.clone());
        return Err(AppError::Edit(msg));
    }
    let count_s = app.automation.host.scripts().len().to_string();
    let mut msg = String::new();
    if !app
        .shell
        .catalog
        .format_into("status-auto-reloaded", &[("count", &count_s)], &mut msg)
    {
        msg = format!("Reloaded {count_s} Automation script(s)");
    }
    app.shell.dialogs.automation_mgr.status_msg = Some(msg.clone());
    app.notify_status(msg);
    Ok(true)
}

/// Handles Automation host/dialog commands (`Ok(true)` if handled).
pub(crate) fn try_run_command(app: &mut EditorApp, cmd_id: &str) -> Result<bool, AppError> {
    match cmd_id {
        "automation/manager" => {
            ensure_loaded(app);
            sync_ui_state(app);
            app.shell.dialogs.automation_mgr.status_msg = None;
            app.shell.dialogs.open = Some(ActiveDialog::AutomationManager);
            app.last_open_dialog = app.shell.dialogs.open;
            Ok(true)
        }
        "automation/reload" => run_automation_reload_all(app),
        "dialog/automation/open_folder" => {
            ensure_loaded(app);
            if let Some(dir) = app.automation.host.autoload_dirs().first().cloned() {
                let _ = std::fs::create_dir_all(&dir);
                let dir_str = dir.to_string_lossy().into_owned();
                crate::file_menu::open_folder_in_explorer(&dir_str);
                let msg = app.fmt_msg(
                    "status-auto-opened-folder",
                    &[("dir", &dir_str)],
                    &format!("Opened autoload folder: {dir_str}"),
                );
                app.notify_status(msg);
            }
            Ok(true)
        }
        "dialog/automation/add" => {
            let title = app
                .shell
                .catalog
                .get("dlg-auto-mgr-add")
                .unwrap_or("Add Automation Script")
                .to_owned();
            if let Some(path) = app.file_dialogs.as_mut().and_then(|d| {
                d.pick_file_with_filters(PickKind::Subtitles, &title, &[("Lua scripts", &["lua"])])
            }) {
                add_script_path(app, &path)?;
            }
            Ok(true)
        }
        "dialog/automation/remove" => {
            ensure_loaded(app);
            if let Some(script_id) = app.shell.automation_script_action_id.take() {
                remove_script_by_id(app, &script_id);
            }
            Ok(true)
        }
        "dialog/automation/reload_one" => {
            ensure_loaded(app);
            if let Some(script_id) = app.shell.automation_script_action_id.take() {
                let res = app.automation.host.reload_script(&script_id);
                log_script_load_errors(&app.shell.ring_log, &app.automation.host.scripts());
                sync_ui_state(app);
                app.automation.last_validation_key = None;
                res.map_err(|e| AppError::Edit(e.to_string()))?;
            }
            Ok(true)
        }
        "automation/run_macro" => {
            ensure_loaded(app);
            if let Some(macro_id) = app.shell.pending_automation_macro_id.take() {
                start_macro_by_id(app, &macro_id)?;
            }
            Ok(true)
        }
        "automation/cancel_running" => {
            request_cancel_running_macro(app);
            Ok(true)
        }
        "dialog/automation_lua/submit" => {
            resume_lua_dialog(app, true)?;
            Ok(true)
        }
        "dialog/automation_lua/cancel" => {
            resume_lua_dialog(app, false)?;
            Ok(true)
        }
        _ => Ok(false),
    }
}

/// Adds an external `.lua` file to [`AutomationHost`], refreshes UI state, and persists settings.
pub fn add_script_path(app: &mut EditorApp, path: &Path) -> Result<(), AppError> {
    ensure_loaded(app);
    let stored = fs_canonical_or_display(path);
    let _info = app
        .automation
        .host
        .load_script(path)
        .map_err(|e| AppError::Edit(e.to_string()))?;
    if !app
        .shell
        .settings
        .automation
        .extra_scripts
        .iter()
        .any(|existing| existing == &stored)
    {
        app.shell.settings.automation.extra_scripts.push(stored);
        app.automation.config_fingerprint = Some((
            app.shell.settings.automation.autoload_dirs.clone(),
            app.shell.settings.automation.extra_scripts.clone(),
        ));
        persist_automation_prefs(app);
    }
    log_script_load_errors(&app.shell.ring_log, &app.automation.host.scripts());
    sync_ui_state(app);
    app.automation.last_validation_key = None;
    Ok(())
}

/// Removes a manual script by ID and persists `settings.automation.extra_scripts`.
pub fn remove_script_by_id(app: &mut EditorApp, script_id: &str) {
    let target_path = app
        .automation
        .host
        .scripts()
        .into_iter()
        .find(|s| s.script_id == script_id)
        .and_then(|s| s.path.clone());
    let removed = app.automation.host.remove_script(script_id);
    if removed {
        if let Some(ref p) = target_path {
            let p_str = p.to_string_lossy();
            let p_canon = fs_canonical_or_display(p);
            app.shell.settings.automation.extra_scripts.retain(|entry| {
                entry != p_str.as_ref() && entry != &p_canon && Path::new(entry) != p.as_path()
            });
            app.automation.config_fingerprint = Some((
                app.shell.settings.automation.autoload_dirs.clone(),
                app.shell.settings.automation.extra_scripts.clone(),
            ));
            persist_automation_prefs(app);
        }
        sync_ui_state(app);
        app.automation.last_validation_key = None;
    }
}

/// Registers the egui repaint wakeup callback for background Automation 4 macros (`#31`).
pub fn ensure_wakeup(app: &mut EditorApp, ctx: &egui::Context) {
    if app.automation.wakeup.is_none() {
        let wake = ctx.clone();
        app.automation.wakeup = Some(Arc::new(move || wake.request_repaint()));
    }
}

/// Requests cooperative cancellation of any currently running background Automation 4 macro or
/// background Karaoke Templater job (`Opus #47`).
pub fn request_cancel_running_macro(app: &mut EditorApp) {
    if let Some(ref runner) = app.automation.active_runner {
        runner.request_cancel();
    }
    if let Some(ref flag) = app.automation.active_macro_cancel {
        flag.store(true, Ordering::Release);
    }
    app.cancel_kara_templater_job();
    if let Some(ref mut prog) = app.shell.auto_running_macro {
        prog.cancel_requested = true;
    }
    if app.shell.auto_running_macro.is_none()
        && app.shell.dialogs.open == Some(ActiveDialog::AutomationLuaDialog)
        && app.automation.active_runner.is_some()
    {
        // request_cancel already sent Cancel, including to a worker waiting for a dialog.
        app.shell.pending_automation_lua_submit = None;
        app.shell.dialogs.open = None;
        app.last_open_dialog = None;
    }
}

/// Cancels and detaches any running background macro (including any stalled Lua dialog, Opus #26).
pub fn cancel_running_macro(app: &mut EditorApp) {
    request_cancel_running_macro(app);
    clear_running_macro_state(app);
}

fn restore_progress_overlay(app: &mut EditorApp) {
    let Some(ref runner) = app.automation.active_runner else {
        app.shell.auto_running_macro = None;
        return;
    };
    let snap = runner.progress_snapshot();
    let title = snap
        .title
        .filter(|t| !t.is_empty())
        .unwrap_or_else(|| app.automation.active_macro_title.clone());
    app.shell.auto_running_macro = Some(AutoMacroProgress {
        title,
        task: snap.task.unwrap_or_default(),
        progress: snap.progress,
        cancel_requested: false,
    });
}

/// Starts running macro `macro_id` on a dedicated background worker thread without blocking UI.
pub fn start_macro_by_id(app: &mut EditorApp, macro_id: &str) -> Result<(), AppError> {
    ensure_loaded(app);
    app.prepare_automation_job()?;
    if app.automation.wakeup.is_none()
        && let Some(wake) = app.wake_ctx.clone()
    {
        app.automation.wakeup = Some(Arc::new(move || wake.request_repaint()));
    }
    let start_commit_id = app.shell.doc.commit_id();
    let video_ctx = build_video_context(app);
    let paths = path_context_for_app(
        app.current_path.as_ref(),
        app.video_path.as_ref(),
        app.audio_path.as_ref(),
    );
    let extents_script = app.shell.doc.script().clone();
    let extents_factory: TextExtentsFactory =
        Box::new(move || Some(Rc::new(text_extents::app_text_extents(&extents_script))));
    let cancel = Arc::new(AtomicBool::new(false));
    let runner = app
        .automation
        .host
        .start_macro_background(
            macro_id,
            app.shell.doc.script(),
            app.shell.doc.selection(),
            app.shell.doc.active_line(),
            video_ctx,
            Some(paths),
            Some(Arc::clone(&cancel)),
            app.automation.wakeup.clone(),
            Some(extents_factory),
        )
        .map_err(|e| AppError::Edit(e.to_string()))?;

    let snap = runner.progress_snapshot();
    let title = snap.title.unwrap_or_else(|| macro_id.to_owned());
    app.automation.active_macro_title.clone_from(&title);
    app.automation.active_macro_cancel = Some(cancel);
    app.automation.active_doc_instance_id = Some(app.shell.doc.instance_id());
    app.automation.active_start_commit_id = Some(start_commit_id);
    app.shell.auto_running_macro = Some(AutoMacroProgress {
        title,
        task: snap.task.unwrap_or_default(),
        progress: snap.progress,
        cancel_requested: false,
    });
    app.automation.active_runner = Some(runner);
    poll_running_macro(app)
}

fn macro_cancel_requested(app: &EditorApp) -> bool {
    app.automation
        .active_macro_cancel
        .as_ref()
        .is_some_and(|flag| flag.load(Ordering::Acquire))
}

fn resume_lua_dialog(app: &mut EditorApp, submit: bool) -> Result<(), AppError> {
    let pressed = app.shell.pending_automation_lua_submit.take();
    if macro_cancel_requested(app) {
        return Ok(());
    }
    let reply = submit.then(|| app.shell.dialogs.lua_dialog.to_result(pressed));
    if app.shell.dialogs.open == Some(ActiveDialog::AutomationLuaDialog) {
        app.shell.dialogs.open = None;
        app.last_open_dialog = None;
    }
    if app.shell.auto_running_macro.is_none()
        && let Some(ref runner) = app.automation.active_runner
    {
        runner
            .send_dialog_result(reply)
            .map_err(|e| AppError::Edit(e.to_string()))?;
        restore_progress_overlay(app);
        poll_running_macro(app)?;
    }
    Ok(())
}

fn clear_running_macro_state(app: &mut EditorApp) {
    // BackgroundMacroRunner::drop cancels and hands unfinished workers to its shared reaper.
    app.automation.active_runner = None;
    app.automation.active_macro_cancel = None;
    app.automation.active_doc_instance_id = None;
    app.automation.active_start_commit_id = None;
    app.automation.active_macro_title.clear();
    app.shell.auto_running_macro = None;
    if app.shell.dialogs.open == Some(ActiveDialog::AutomationLuaDialog) {
        app.shell.dialogs.open = None;
        app.last_open_dialog = None;
    }
}

fn sync_auto_macro_progress_overlay(
    app: &mut EditorApp,
    snap: &automation4::MacroProgressSnapshot,
) {
    if let Some(ref mut prog) = app.shell.auto_running_macro {
        if let Some(ref title) = snap.title
            && prog.title != *title
        {
            prog.title.clone_from(title);
        }
        match snap.task {
            Some(ref task) => {
                if prog.task != *task {
                    prog.task.clone_from(task);
                }
            }
            None => prog.task.clear(),
        }
        prog.progress = snap.progress;
    }
}

/// Polls the active background Automation 4 macro runner without blocking the UI thread (`#31`).
pub fn poll_running_macro(app: &mut EditorApp) -> Result<(), AppError> {
    enum PollOutcome {
        Pending,
        ShowDialog(automation4::LuaDialogSpec),
        Finished(Box<MacroOutcome>),
        Cancelled(Vec<MacroLogEntry>),
        Error(String),
        Disconnected,
    }

    let Some(doc_id) = app.automation.active_doc_instance_id else {
        return Ok(());
    };
    if doc_id != app.shell.doc.instance_id() {
        cancel_running_macro(app);
        return Ok(());
    }

    let (snap, outcome) = {
        let Some(ref runner) = app.automation.active_runner else {
            return Ok(());
        };
        let snap = runner.progress_snapshot();
        let outcome = match runner.try_recv() {
            Ok(BackgroundMacroEvent::ShowDialog(spec)) => PollOutcome::ShowDialog(spec),
            Ok(BackgroundMacroEvent::Finished(out)) => PollOutcome::Finished(out),
            Ok(BackgroundMacroEvent::Cancelled { logs }) => PollOutcome::Cancelled(logs),
            Ok(BackgroundMacroEvent::Error(err)) => PollOutcome::Error(err),
            Err(TryRecvError::Empty) => PollOutcome::Pending,
            Err(TryRecvError::Disconnected) => PollOutcome::Disconnected,
        };
        (snap, outcome)
    };

    sync_auto_macro_progress_overlay(app, &snap);
    // A successful result or dialog may have been queued before the user clicked Cancel.
    // Check before clearing the runner: its Drop also sets the shared flag.
    let outcome = if macro_cancel_requested(app) {
        match outcome {
            PollOutcome::Pending | PollOutcome::ShowDialog(_) => return Ok(()),
            PollOutcome::Finished(out) => PollOutcome::Cancelled(out.logs),
            other => other,
        }
    } else {
        outcome
    };
    if matches!(outcome, PollOutcome::Pending)
        && app.shell.auto_running_macro.is_none()
        && app.shell.dialogs.open != Some(ActiveDialog::AutomationLuaDialog)
    {
        return resume_lua_dialog(app, false);
    }

    match outcome {
        PollOutcome::Pending => Ok(()),
        PollOutcome::ShowDialog(spec) => {
            app.shell.pending_automation_lua_submit = None;
            app.shell.auto_running_macro = None;
            app.shell.dialogs.lua_dialog.open(spec);
            app.shell.dialogs.open = Some(ActiveDialog::AutomationLuaDialog);
            app.last_open_dialog = app.shell.dialogs.open;
            Ok(())
        }
        PollOutcome::Finished(outcome) => {
            let start_commit_id = app.automation.active_start_commit_id;
            clear_running_macro_state(app);
            apply_macro_outcome(app, *outcome, start_commit_id)
        }
        PollOutcome::Cancelled(logs) => {
            clear_running_macro_state(app);
            emit_logs(&app.shell.ring_log, "automation", &logs);
            app.notify_cat("status-auto-cancelled", "Automation macro cancelled");
            Ok(())
        }
        PollOutcome::Error(err) => {
            clear_running_macro_state(app);
            Err(AppError::Edit(err))
        }
        PollOutcome::Disconnected => {
            clear_running_macro_state(app);
            Ok(())
        }
    }
}

fn apply_macro_outcome(
    app: &mut EditorApp,
    outcome: MacroOutcome,
    start_commit_id: Option<u64>,
) -> Result<(), AppError> {
    if let Some(expected_commit) = start_commit_id
        && (app.shell.doc.commit_id() != expected_commit
            || app.shell.doc.amended_text_line().is_some())
    {
        return Err(AppError::Edit(format!(
            "Automation macro '{}' aborted: script changed while running",
            outcome.macro_name
        )));
    }
    let log_target = format!("automation/{}", outcome.macro_name);
    emit_logs(&app.shell.ring_log, &log_target, &outcome.logs);

    let edit = diff_script_to_edit_command(app.shell.doc.script(), &outcome.script);
    // Applying selection can reset the karaoke controller even without a content edit.
    if edit.is_some() || outcome.selected_events.is_some() || outcome.active_event.is_some() {
        app.require_clean_karaoke_draft_for_automation()?;
    }
    let mut did_full_sync = false;
    if let Some((cmd, commit_type)) = edit {
        let desc = format!("Automation: {}", outcome.macro_name);
        app.commit_and_sync(&desc, cmd, commit_type)?;
        did_full_sync = commit_type != CommitType::TIMES && commit_type != CommitType::TEXT;
    }

    if outcome.selected_events.is_some() || outcome.active_event.is_some() {
        let count = app
            .shell
            .doc
            .script()
            .events_section()
            .map_or(0, EventsSection::event_count);
        let explicit_empty = matches!(outcome.selected_events, Some(ref v) if v.is_empty())
            && outcome.active_event.is_none();
        let sel: Vec<usize> = outcome
            .selected_events
            .unwrap_or_else(|| app.shell.doc.selection().to_vec())
            .into_iter()
            .filter(|&idx| idx < count)
            .collect();
        let active = if explicit_empty {
            None
        } else {
            outcome
                .active_event
                .filter(|&idx| idx < count)
                .or_else(|| sel.first().copied())
        };
        app.shell.doc.set_selection(active, &sel);
        if !did_full_sync {
            app.sync_ui_from_doc();
            app.shell.doc.set_selection(active, &sel);
        }
        app.shell.prune_and_sync_selection_to_visible();
        app.shell.editbox.invalidate_cache();
        app.sync_audio_selection_from_active_line();
        app.shell.grid.scroll_to_active();
    }

    app.automation.last_validation_key = None;
    let mut msg = String::new();
    if !app.shell.catalog.format_into(
        "status-auto-completed",
        &[("name", &outcome.macro_name)],
        &mut msg,
    ) {
        msg = format!("Completed {}", outcome.macro_name);
    }
    app.notify_status(msg);
    Ok(())
}

/// Diffs `before` and `after` [`ScriptFile`] sections into one atomic reversible [`EditCommand`].
#[must_use]
pub fn diff_script_to_edit_command(
    before: &ScriptFile,
    after: &ScriptFile,
) -> Option<(EditCommand, CommitType)> {
    let mut cmds: Vec<EditCommand> = Vec::new();
    let mut commit_type = CommitType::NONE;

    diff_script_info(before, after, &mut cmds, &mut commit_type);
    diff_styles(before, after, &mut cmds, &mut commit_type);
    diff_events(before, after, &mut cmds, &mut commit_type);

    if cmds.is_empty() {
        None
    } else if cmds.len() == 1 {
        Some((cmds.remove(0), commit_type))
    } else {
        Some((EditCommand::Batch(cmds), commit_type))
    }
}

fn diff_script_info(
    before: &ScriptFile,
    after: &ScriptFile,
    cmds: &mut Vec<EditCommand>,
    commit_type: &mut CommitType,
) {
    let before_map = collect_info_map(before);
    let after_map = collect_info_map(after);

    for (k, old_v) in &before_map {
        if !after_map.contains_key(k) {
            cmds.push(EditCommand::SetScriptInfo {
                key: k.clone(),
                before: Some(old_v.clone()),
                after: None,
            });
            *commit_type = commit_type.union(CommitType::SCRIPT_INFO);
        }
    }
    for (k, new_v) in &after_map {
        let old_opt = before_map.get(k);
        if old_opt != Some(new_v) {
            cmds.push(EditCommand::SetScriptInfo {
                key: k.clone(),
                before: old_opt.cloned(),
                after: Some(new_v.clone()),
            });
            *commit_type = commit_type.union(CommitType::SCRIPT_INFO);
        }
    }
}

fn collect_info_map(script: &ScriptFile) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    if let Some(sec) = script.script_info() {
        for entry in &sec.entries {
            if let KeyValueEntry::KeyValue { key, value, .. } = entry {
                map.insert(key.clone(), value.clone());
            }
        }
    }
    map
}

fn diff_styles(
    before: &ScriptFile,
    after: &ScriptFile,
    cmds: &mut Vec<EditCommand>,
    commit_type: &mut CommitType,
) {
    let b_styles: Vec<_> = before.styles().collect();
    let a_styles: Vec<_> = after.styles().collect();
    let common = b_styles.len().min(a_styles.len());

    for i in 0..common {
        if b_styles[i] != a_styles[i] {
            cmds.push(EditCommand::ModifyStyle {
                index: i,
                before: Box::new(b_styles[i].clone()),
                after: Box::new(a_styles[i].clone()),
            });
            *commit_type = commit_type.union(CommitType::STYLES);
        }
    }
    if a_styles.len() < b_styles.len() {
        for i in (a_styles.len()..b_styles.len()).rev() {
            cmds.push(EditCommand::DeleteStyle {
                index: i,
                style: Box::new(b_styles[i].clone()),
            });
            *commit_type = commit_type.union(CommitType::STYLES);
        }
    } else if a_styles.len() > b_styles.len() {
        for (i, st) in a_styles.iter().enumerate().skip(b_styles.len()) {
            cmds.push(EditCommand::InsertStyle {
                index: i,
                style: Box::new((*st).clone()),
            });
            *commit_type = commit_type.union(CommitType::STYLES);
        }
    }
}

fn diff_events(
    before: &ScriptFile,
    after: &ScriptFile,
    cmds: &mut Vec<EditCommand>,
    commit_type: &mut CommitType,
) {
    let b_events: Vec<_> = before.events().collect();
    let a_events: Vec<_> = after.events().collect();
    let b_len = b_events.len();
    let a_len = a_events.len();
    let mut prefix = 0usize;
    while prefix < b_len && prefix < a_len && b_events[prefix] == a_events[prefix] {
        prefix += 1;
    }
    let mut b_end = b_len;
    let mut a_end = a_len;
    while b_end > prefix && a_end > prefix && b_events[b_end - 1] == a_events[a_end - 1] {
        b_end -= 1;
        a_end -= 1;
    }
    let b_mid = b_end - prefix;
    let a_mid = a_end - prefix;
    let common_mid = b_mid.min(a_mid);

    for offset in 0..common_mid {
        let i = prefix + offset;
        let old = b_events[i];
        let new = a_events[i];
        if old != new {
            if old.start() != new.start() || old.end() != new.end() {
                *commit_type = commit_type.union(CommitType::TIMES);
            }
            if old.text() != new.text()
                || old.style() != new.style()
                || old.name() != new.name()
                || old.effect() != new.effect()
                || old.kind() != new.kind()
                || old.layer() != new.layer()
                || old.margin_l() != new.margin_l()
                || old.margin_r() != new.margin_r()
                || old.margin_v() != new.margin_v()
            {
                *commit_type = commit_type.union(CommitType::TEXT);
            }
            if commit_type.is_empty() {
                *commit_type = commit_type.union(CommitType::TEXT);
            }
            cmds.push(EditCommand::ModifyEvent {
                index: i,
                before: Box::new(old.clone()),
                after: Box::new(new.clone()),
            });
        }
    }
    if b_mid > a_mid {
        let items: Vec<_> = (prefix + common_mid..b_end)
            .map(|i| (i, b_events[i].clone()))
            .collect();
        cmds.push(EditCommand::DeleteEvents(items));
        *commit_type = commit_type.union(CommitType::ORDER);
    } else if a_mid > b_mid {
        let items: Vec<(usize, AssEvent)> = (prefix + common_mid..a_end)
            .map(|i| (i, a_events[i].clone()))
            .collect();
        cmds.push(EditCommand::InsertEvents(items));
        *commit_type = commit_type.union(CommitType::ORDER);
    }
}

pub(crate) fn build_video_context(app: &mut EditorApp) -> Option<AutomationVideoContext> {
    app.shell.playback.as_ref()?;
    let (upright_w, upright_h) = app.upright_video_dimensions();
    let width = upright_w.max(1);
    let height = upright_h.max(1);
    let aspect_ratio_type = match app.shell.video.display.aspect_mode {
        video_geometry::AspectRatioMode::Default => 0,
        video_geometry::AspectRatioMode::Fullscreen4x3 => 1,
        video_geometry::AspectRatioMode::Widescreen16x9 => 2,
        video_geometry::AspectRatioMode::Cinematic235 => 3,
        video_geometry::AspectRatioMode::Custom(_) => 4,
    };
    let aspect_ratio = app.shell.video.display.effective_aspect();
    let tc = app.active_video_timecodes();
    let (fps_num, fps_den, frame_times_ms) = if let Some((fps_num_u64, fps_den_u64)) =
        tc.cfr_rational()
    {
        (
            u32::try_from(fps_num_u64).unwrap_or(24_000),
            u32::try_from(fps_den_u64).unwrap_or(1_001),
            Vec::new(),
        )
    } else {
        let frame_count = app.video.frame_count().max(1);
        let mut ms = Vec::with_capacity(frame_count as usize);
        for f in 0..frame_count {
            ms.push(tc.frame_to_time_ms(f, keyframes::TimeType::Exact));
        }
        let (fps_num, fps_den) = if frame_count >= 2 {
            let first = ms[0];
            let last = ms[ms.len() - 1];
            let span_ms = (last - first).max(1);
            let num = u32::try_from(
                ((u128::from(frame_count - 1) * 1_000_000) / u128::from(span_ms.cast_unsigned()))
                    .clamp(1, u128::from(u32::MAX)),
            )
            .unwrap_or(24_000);
            (num, 1_000)
        } else {
            (24_000, 1_001)
        };
        (fps_num, fps_den, ms)
    };
    let keyframes: Vec<i64> = app
        .active_video_keyframes()
        .into_iter()
        .map(i64::from)
        .collect();
    Some(AutomationVideoContext {
        width,
        height,
        aspect_ratio,
        aspect_ratio_type,
        fps_num,
        fps_den,
        frame_times_ms,
        keyframes,
    })
}

fn emit_logs(ring: &RingLogBuffer, target: &str, entries: &[MacroLogEntry]) {
    let ts = now_millis();
    for entry in entries {
        ring.push(LogRecord {
            timestamp_ms: ts,
            level: match entry.level {
                MacroLogLevel::Trace => LogLevel::Trace,
                MacroLogLevel::Debug => LogLevel::Debug,
                MacroLogLevel::Info => LogLevel::Info,
                MacroLogLevel::Warn => LogLevel::Warn,
                MacroLogLevel::Error => LogLevel::Error,
            },
            target: target.to_owned(),
            message: entry.message.clone(),
        });
    }
}

fn log_script_load_errors(ring: &RingLogBuffer, scripts: &[&AutomationScriptInfo]) {
    let ts = now_millis();
    for script in scripts {
        if let Some(err) = &script.load_error {
            ring.push(LogRecord {
                timestamp_ms: ts,
                level: LogLevel::Error,
                target: format!("automation/{}", script.filename),
                message: err.clone(),
            });
        }
    }
}

fn persist_automation_prefs(app: &mut EditorApp) {
    if let Some(path) = app.settings_path.clone()
        && let Err(err) = app.save_settings(&path)
    {
        let err_s = err.to_string();
        let msg = app.fmt_msg(
            "err-settings-save",
            &[("error", &err_s)],
            &format!("Settings save error: {err_s}"),
        );
        app.notify_error(msg);
    }
}

fn fs_canonical_or_display(path: &Path) -> String {
    std::fs::canonicalize(path)
        .unwrap_or_else(|_| path.to_path_buf())
        .to_string_lossy()
        .into_owned()
}

#[inline]
fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

#[inline]
fn hash_selection(sel: &[usize]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &idx in sel {
        h ^= u64::try_from(idx).unwrap_or(0);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

#[cfg(test)]
mod w14_6b_unit_tests {
    use super::*;
    use ass_core::{AssEvent, AssTime, parse_ass};
    use std::fmt::Write as _;

    #[test]
    fn w14_on_automation_menu_open_caches_arc_script_across_selection_changes() {
        let raw = "[Script Info]\nScriptType: v4.00+\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,One\nDialogue: 0,0:00:03.00,0:00:04.00,Default,,0,0,0,,Two\n";
        let mut app = EditorApp::new_without_demo_media(parse_ass(raw).value);
        on_automation_menu_open(&mut app);
        let ptr1 = Arc::as_ptr(
            &app.automation
                .cached_script
                .as_ref()
                .expect("cached script after first open")
                .2,
        );

        app.shell.doc.set_selection(Some(1), &[1]);
        on_automation_menu_open(&mut app);
        let ptr2 = Arc::as_ptr(&app.automation.cached_script.as_ref().expect("cached 2").2);
        assert_eq!(
            ptr1, ptr2,
            "unchanged doc commit_id must reuse cached Arc<ScriptFile> across selection validation"
        );

        app.commit_and_sync(
            "edit",
            EditCommand::ModifyEventText {
                index: 0,
                before: "One".to_owned(),
                after: "One!".to_owned(),
            },
            CommitType::TEXT,
        )
        .expect("commit");
        on_automation_menu_open(&mut app);
        let (inst3, cid3, _) = app.automation.cached_script.as_ref().expect("cached 3");
        assert_eq!(*inst3, app.shell.doc.instance_id());
        assert_eq!(*cid3, app.shell.doc.commit_id());
    }

    #[test]
    fn w14_diff_events_trims_matching_prefix_and_suffix() {
        let mut raw = String::from(
            "[Script Info]\nScriptType: v4.00+\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n",
        );
        for i in 0..200 {
            let _ = writeln!(
                raw,
                "Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,Line {i}"
            );
        }
        let before = parse_ass(&raw).value;
        let mut after = before.clone();
        if let Some(ev) = after
            .events_section_mut()
            .and_then(|s| s.get_event_mut(100))
        {
            ev.set_text("Line 100 modified".to_owned());
        }
        after
            .ensure_events_section_mut()
            .push_event(AssEvent::dialogue(
                AssTime::from_cs(200),
                AssTime::from_cs(300),
                "Appended".to_owned(),
            ));

        let mut cmds = Vec::new();
        let mut ct = CommitType::NONE;
        diff_events(&before, &after, &mut cmds, &mut ct);
        assert_eq!(
            cmds.len(),
            2,
            "expected only 1 ModifyEvent + 1 InsertEvents, got {cmds:?}"
        );
        assert!(matches!(
            cmds[0],
            EditCommand::ModifyEvent { index: 100, .. }
        ));
        assert!(
            matches!(cmds[1], EditCommand::InsertEvents(ref v) if v.len() == 1 && v[0].0 == 200)
        );
        assert!(ct.contains(CommitType::TEXT) && ct.contains(CommitType::ORDER));
    }

    #[test]
    fn h04_08_validation_key_includes_instance_and_stale_outcome_is_rejected() {
        let mut app = EditorApp::new_without_demo_media(EditorApp::default_untitled_script());
        on_automation_menu_open(&mut app);
        let key1 = app.automation.last_validation_key.expect("key1");
        app.new_script();
        on_automation_menu_open(&mut app);
        let key2 = app.automation.last_validation_key.expect("key2");
        assert_ne!(
            key1.0, key2.0,
            "new_script must change doc instance_id in last_validation_key"
        );

        let before = app.shell.doc.script().clone();
        let start_cid = app.shell.doc.commit_id();
        app.shell
            .doc
            .amend_text(0, "edit", "User typed while macro ran")
            .expect("amend");
        let outcome = MacroOutcome {
            macro_id: "test_macro".to_owned(),
            macro_name: "test".to_owned(),
            script: before,
            logs: Vec::new(),
            selected_events: None,
            active_event: None,
            progress_title: None,
            progress_task: None,
            summary: String::new(),
        };
        assert!(
            apply_macro_outcome(&mut app, outcome, Some(start_cid)).is_err(),
            "stale macro outcome must not overwrite concurrent user edit"
        );
    }

    #[test]
    fn w23_karaoke_automation_macro_result_protects_draft_but_allows_read_only_result() {
        for case in [
            "script edit",
            "selection change",
            "same selection",
            "read only",
        ] {
            let script = parse_ass(
                "[Script Info]\nScriptType: v4.00+\n\n[Events]\n\
                 Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n\
                 Dialogue: 0,0:00:00.00,0:00:01.00,Default,,0,0,0,karaoke,{\\k100}AB\n\
                 Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,Other\n",
            )
            .value;
            let mut app = EditorApp::new_without_demo_media(script.clone());
            app.shell.doc.set_selection(Some(0), &[0]);
            let event = app.shell.doc.script().events().next().unwrap();
            let mut controller = ui_audio::KaraokeTimingController::from_event(0, event);
            controller.split_at(0, 1).unwrap();
            let revision = controller.draft_revision();
            assert!(revision.is_some());
            app.shell.karaoke = Some(controller);

            let mut out = script.clone();
            if case == "script edit" {
                out.ensure_events_section_mut()
                    .get_event_mut(1)
                    .unwrap()
                    .set_text("Changed");
            }
            let selection = match case {
                "selection change" => Some(vec![1]),
                // An explicit identical selection still requests a full sync.
                "same selection" => Some(vec![0]),
                _ => None,
            };
            let start_commit = app.shell.doc.commit_id();
            let res = apply_macro_outcome(
                &mut app,
                MacroOutcome {
                    macro_id: "synthetic-result".to_owned(),
                    macro_name: "Synthetic result".to_owned(),
                    script: out,
                    logs: Vec::new(),
                    selected_events: selection,
                    active_event: None,
                    progress_title: None,
                    progress_task: None,
                    summary: String::new(),
                },
                Some(start_commit),
            );
            if case == "read only" {
                res.expect("a result that would not change the document is safe");
            } else {
                assert!(
                    res.expect_err("do not overwrite the draft")
                        .to_string()
                        .contains("Commit or discard")
                );
            }
            assert_eq!(app.shell.doc.script(), &script, "{case}");
            assert_eq!(app.shell.doc.selection(), &[0], "{case}");
            assert_eq!(
                app.shell
                    .karaoke
                    .as_ref()
                    .and_then(ui_audio::KaraokeTimingController::draft_revision),
                revision,
                "{case}"
            );
        }
    }

    #[test]
    fn h01_05_autoload_dirs_preserves_builtin_exe_paths() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let extra = tmp.path().join("custom_auto");
        std::fs::create_dir_all(&extra).expect("mkdir");
        let mut app = EditorApp::new_without_demo_media(EditorApp::default_untitled_script());
        app.shell.settings.automation.autoload_dirs = vec![extra.to_string_lossy().into_owned()];
        configure_host_paths_and_policy(&mut app);
        assert!(
            app.automation.host.autoload_dirs().contains(&extra),
            "custom autoload_dir must be included"
        );
        if let Some(exe_auto) = default_exe_automation_dir().map(|p| p.join("autoload")) {
            assert!(
                app.automation.host.autoload_dirs().contains(&exe_auto),
                "built-in exe autoload dir must be preserved when extra dirs are configured"
            );
        }
    }

    #[test]
    fn opus26_opus42_cancel_clears_lua_dialog_and_empty_selection_stays_empty_under_filter() {
        let raw = "[Script Info]\nScriptType: v4.00+\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,alpha one\nDialogue: 0,0:00:03.00,0:00:04.00,Default,,0,0,0,,alpha two\n";
        let mut app = EditorApp::new_without_demo_media(parse_ass(raw).value);

        // Opus #26: cancel_running_macro clears AutomationLuaDialog + active_start_commit_id.
        app.automation.active_start_commit_id = Some(42);
        app.automation.active_doc_instance_id = Some(app.shell.doc.instance_id());
        app.shell.dialogs.open = Some(ActiveDialog::AutomationLuaDialog);
        cancel_running_macro(&mut app);
        assert_eq!(app.shell.dialogs.open, None);
        assert_eq!(app.automation.active_start_commit_id, None);
        assert!(app.automation.active_doc_instance_id.is_none());

        // Opus #42: return {} clears selection cleanly even with Quick Filter active.
        app.shell.grid.filter.open = true;
        app.shell.grid.filter.text = "alpha".to_owned();
        app.sync_ui_from_doc();
        let script_copy = app.shell.doc.script().clone();
        let outcome = MacroOutcome {
            macro_id: "clear_sel".to_owned(),
            macro_name: "Clear Sel".to_owned(),
            script: script_copy,
            logs: Vec::new(),
            selected_events: Some(Vec::new()),
            active_event: None,
            progress_title: None,
            progress_task: None,
            summary: String::new(),
        };
        apply_macro_outcome(&mut app, outcome, None).expect("apply empty sel");
        assert_eq!(app.shell.doc.active_line(), None);
        assert_eq!(app.shell.doc.selection(), [0_usize; 0]);
        assert_eq!(app.shell.grid.model.active_row(), None);
        assert_eq!(app.shell.grid.model.selected_indices(), Vec::<usize>::new());
    }

    fn review_macro_app(body: &str) -> EditorApp {
        let script = parse_ass(
            "[Script Info]\nScriptType: v4.00+\n\n[Events]\n\
             Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n\
             Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,Original\n",
        )
        .value;
        let mut app = EditorApp::new_without_demo_media(script);
        app.shell.doc.set_selection(Some(0), &[0]);
        app.automation.initialized = true;
        app.automation
            .host
            .load_script_source(
                "review.lua",
                &format!(
                    "local function run(subs, sel)\n{body}\nend\n\
             local function val(subs, sel) return subs[sel[1]].text == 'B' end\n\
             aegisub.register_macro('Review', 'test', run, val)"
                ),
            )
            .expect("register");
        sync_ui_state(&mut app);
        app
    }

    #[test]
    fn w19_validator_sees_pending_amend_without_splitting_undo() {
        let mut app = review_macro_app("");
        for (text, enabled) in [("A", false), ("B", true)] {
            app.shell.doc.amend_text(0, "typing", text).expect("type");
            on_automation_menu_open(&mut app);
            let entry = app
                .shell
                .automation_macros
                .iter()
                .find(|m| m.menu_path == "Review")
                .expect("menu");
            assert_eq!(entry.enabled, enabled);
            assert_eq!(app.shell.doc.amended_text_line(), Some((0, text)));
            assert_eq!(
                app.shell
                    .doc
                    .script()
                    .events()
                    .next()
                    .expect("event")
                    .text(),
                "Original"
            );
            let cached = Arc::clone(&app.automation.cached_script.as_ref().expect("snapshot").2);
            on_automation_menu_open(&mut app);
            assert!(Arc::ptr_eq(
                &cached,
                &app.automation.cached_script.as_ref().expect("snapshot").2
            ));
        }
        app.shell.doc.flush_amend().expect("flush");
        app.shell.doc.undo().expect("undo");
        assert_eq!(app.shell.doc.effective_event_text(0), Some("Original"));
        assert!(!app.shell.doc.can_undo());
    }

    fn queued_macro(body: &str) -> EditorApp {
        let mut app = review_macro_app(body);
        let macro_id = &app
            .automation
            .host
            .macros()
            .iter()
            .find(|m| m.name == "Review")
            .expect("macro")
            .macro_id;
        let (tx, rx) = std::sync::mpsc::channel();
        let runner = app
            .automation
            .host
            .start_macro_background(
                macro_id,
                app.shell.doc.script(),
                app.shell.doc.selection(),
                app.shell.doc.active_line(),
                None,
                None,
                None,
                Some(Arc::new(move || {
                    let _ = tx.send(());
                })),
                None,
            )
            .expect("worker");
        app.automation.active_macro_cancel = Some(runner.cancel_flag());
        app.automation.active_doc_instance_id = Some(app.shell.doc.instance_id());
        app.automation.active_start_commit_id = Some(app.shell.doc.commit_id());
        app.automation.active_runner = Some(runner);
        restore_progress_overlay(&mut app);
        rx.recv_timeout(std::time::Duration::from_secs(5))
            .expect("queued event");
        app
    }

    #[test]
    fn w19_cancel_wins_over_queued_macro_success_and_dialog() {
        let edit = "local i = sel[1]; local row = subs[i]; row.text = 'Changed'; subs[i] = row";
        let dialog = "aegisub.dialog.display({{class='label', label='wait', x=0, y=0}}, {'OK'})";
        for body in [edit, dialog] {
            let mut app = queued_macro(body);
            let commit = app.shell.doc.commit_id();
            let original = app.shell.doc.script().clone();
            request_cancel_running_macro(&mut app);
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while app.automation.active_runner.is_some() {
                assert!(
                    std::time::Instant::now() < deadline,
                    "worker did not cancel"
                );
                poll_running_macro(&mut app).expect("cancel");
                assert!(app.shell.dialogs.open.is_none());
                std::thread::yield_now();
            }
            assert!(app.shell.auto_running_macro.is_none());
            assert_eq!(app.shell.doc.commit_id(), commit);
            assert_eq!(app.shell.doc.script(), &original);
            assert_eq!(app.shell.doc.selection(), &[0]);
            assert_eq!(app.shell.doc.active_line(), Some(0));
            assert!(!app.shell.doc.can_undo());
            assert_eq!(
                app.shell.status_message,
                app.shell
                    .catalog
                    .get("status-auto-cancelled")
                    .expect("status")
            );
        }

        let mut app = queued_macro(edit);
        poll_running_macro(&mut app).expect("apply");
        assert_eq!(app.shell.doc.effective_event_text(0), Some("Changed"));
        app.shell.doc.undo().expect("undo");
        assert_eq!(app.shell.doc.effective_event_text(0), Some("Original"));
        assert!(!app.shell.doc.can_undo());
    }

    #[test]
    fn w19_h17_cancel_running_macro_returns_without_blocking_ui_thread() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let lua_path = tmp.path().join("slow_dialog_macro.lua");
        std::fs::write(
            &lua_path,
            "script_name = 'Slow Dialog'\n\
             local function run(subs, sel)\n\
                 aegisub.dialog.display({{class='label', label='wait', x=0, y=0}}, {'OK'})\n\
                 local t = 0\n\
                 for i = 1, 50000000 do\n\
                     t = t + i\n\
                 end\n\
             end\n\
             aegisub.register_macro('Slow Dialog', 'test', run)\n",
        )
        .expect("write lua");

        let mut app = EditorApp::new_without_demo_media(EditorApp::default_untitled_script());
        add_script_path(&mut app, &lua_path).expect("add lua");
        let macro_id = app
            .automation
            .host
            .macros()
            .iter()
            .find(|m| m.name == "Slow Dialog")
            .expect("macro registered")
            .macro_id
            .clone();

        start_macro_by_id(&mut app, &macro_id).expect("start macro");
        // Wait briefly for the worker to enter `aegisub.dialog.display` (or start running).
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while app.shell.dialogs.open != Some(ActiveDialog::AutomationLuaDialog)
            && std::time::Instant::now() < deadline
        {
            poll_running_macro(&mut app).expect("poll");
            std::thread::sleep(std::time::Duration::from_millis(2));
        }

        let t0 = std::time::Instant::now();
        cancel_running_macro(&mut app);
        let elapsed = t0.elapsed();
        assert!(
            elapsed < std::time::Duration::from_millis(50),
            "H-17: cancel_running_macro must not block on BackgroundMacroRunner::drop (took {elapsed:?})"
        );
        assert!(app.automation.active_runner.is_none());
        assert!(app.shell.auto_running_macro.is_none());
    }
}
