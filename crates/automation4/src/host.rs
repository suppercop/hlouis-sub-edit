//! Automation 4 host, autoload scanner, sandbox limits, validation, and coroutine execution.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use ass_core::ScriptFile;
use karaskel::{FontTextExtents, TextExtents};
use mlua::chunk::ChunkMode;
use mlua::thread::ThreadStatus;
use mlua::{HookTriggers, Lua, LuaOptions, MultiValue, StdLib, Table, Thread, Value, VmState};

use crate::bundled::BUNDLED_SCRIPTS;
use crate::dialog::{
    LuaDialogResult, LuaDialogSpec, MacroLogEntry, MacroOutcome, MacroStep, encode_dialog_resume,
    parse_dialog_yield_args,
};
use crate::error::AutomationError;
use crate::stdlib::{CancelledSentinel, RuntimeState, install_aegisub_runtime};
use crate::subs::{MAX_SUBS_BATCH, SubsHandle, SubsState};

/// Sandbox execution guardrails enforced by [`AutomationHost`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutomationSandboxPolicy {
    /// Maximum Lua VM memory usage in bytes (default `128 MiB`).
    pub memory_limit_bytes: usize,
    /// Maximum Lua bytecode instruction budget per continuous execution slice (default `50_000_000`).
    pub max_instructions: u64,
    /// Maximum active Lua CPU wall time excluding dialog wait (default `30s`).
    pub max_wall_time: Duration,
    /// Restrict dangerous stdlib (`os.execute`, `io`, `package.loadlib`, off-sandbox `include`).
    pub safe_sandbox: bool,
    /// Trace threshold forwarded for `aegisub.log(level, ...)`.
    pub trace_level: u8,
}

impl Default for AutomationSandboxPolicy {
    fn default() -> Self {
        Self {
            memory_limit_bytes: 128 * 1024 * 1024,
            max_instructions: 50_000_000,
            max_wall_time: Duration::from_secs(30),
            safe_sandbox: true,
            trace_level: 3,
        }
    }
}

/// Optional host video metadata exposed to `aegisub.video_size`, `frame_from_ms`, `keyframes`.
#[derive(Debug, Clone)]
pub struct AutomationVideoContext {
    pub width: u32,
    pub height: u32,
    pub aspect_ratio: f64,
    pub aspect_ratio_type: u32,
    pub fps_num: u32,
    pub fps_den: u32,
    pub frame_times_ms: Vec<i64>,
    pub keyframes: Vec<i64>,
}

#[inline]
fn cfr_ms_from_frame(frame: i64, fps_num: u32, fps_den: u32) -> i64 {
    let num = i128::from(fps_num.max(1));
    let den = i128::from(fps_den.max(1));
    let res = (i128::from(frame) * den * 1000 + num / 2) / num;
    i64::try_from(res).unwrap_or(if res < 0 { i64::MIN } else { i64::MAX })
}

#[inline]
fn cfr_frame_from_ms(ms: i64, fps_num: u32, fps_den: u32) -> i64 {
    if ms < 0 {
        return 0;
    }
    let num = i128::from(fps_num.max(1));
    let den = i128::from(fps_den.max(1));
    let res = ((i128::from(ms) + 1) * num - 1 - num / 2)
        .div_euclid(den * 1000)
        .max(0);
    i64::try_from(res).unwrap_or(i64::MAX)
}

fn nominal_fps_from_frame_times(frame_times_ms: &[i64]) -> (u32, u32) {
    if frame_times_ms.len() >= 2 {
        let first = frame_times_ms[0];
        let last = frame_times_ms[frame_times_ms.len() - 1];
        let span_ms = last.saturating_sub(first).max(1);
        let frames = u128::try_from(frame_times_ms.len() - 1).unwrap_or(1);
        let num = u32::try_from(
            (frames * 1_000_000 / u128::from(span_ms.cast_unsigned()))
                .clamp(1, u128::from(u32::MAX)),
        )
        .unwrap_or(24_000);
        (num, 1_000)
    } else {
        (24_000, 1_001)
    }
}

impl AutomationVideoContext {
    fn effective_fps(&self) -> (u32, u32) {
        if self.fps_num > 0 && self.fps_den > 0 {
            (self.fps_num, self.fps_den)
        } else if self.frame_times_ms.len() >= 2 {
            nominal_fps_from_frame_times(&self.frame_times_ms)
        } else {
            (self.fps_num.max(1), self.fps_den.max(1))
        }
    }

    #[must_use]
    pub fn frame_from_ms(&self, ms: i64) -> i64 {
        if ms < 0 {
            return 0;
        }
        if !self.frame_times_ms.is_empty() {
            let last_idx = self.frame_times_ms.len() - 1;
            let last_t = self.frame_times_ms[last_idx];
            if ms > last_t {
                let (num, den) = self.effective_fps();
                let delta_frames = cfr_frame_from_ms(ms.saturating_sub(last_t), num, den);
                let last_i64 = i64::try_from(last_idx).unwrap_or(i64::MAX);
                return last_i64.saturating_add(delta_frames);
            }
            let idx = self.frame_times_ms.partition_point(|&t| t <= ms);
            return i64::try_from(idx.saturating_sub(1)).unwrap_or(i64::MAX);
        }
        let (num, den) = self.effective_fps();
        cfr_frame_from_ms(ms, num, den)
    }

    #[must_use]
    pub fn ms_from_frame(&self, frame: i64) -> i64 {
        if frame < 0 {
            return 0;
        }
        if !self.frame_times_ms.is_empty() {
            if let Ok(idx) = usize::try_from(frame)
                && let Some(&t) = self.frame_times_ms.get(idx)
            {
                return t;
            }
            let last_idx = self.frame_times_ms.len() - 1;
            let last_t = self.frame_times_ms[last_idx];
            let (num, den) = self.effective_fps();
            let last_i64 = i64::try_from(last_idx).unwrap_or(i64::MAX);
            let delta_frames = frame.saturating_sub(last_i64);
            return last_t.saturating_add(cfr_ms_from_frame(delta_frames, num, den));
        }
        let (num, den) = self.effective_fps();
        cfr_ms_from_frame(frame, num, den)
    }
}

/// Path variables resolved by `aegisub.decode_path(path)`.
#[derive(Debug, Clone, Default)]
pub struct AutomationPathContext {
    pub data_dir: Option<PathBuf>,
    pub user_dir: Option<PathBuf>,
    pub temp_dir: Option<PathBuf>,
    pub local_dir: Option<PathBuf>,
    pub script_path: Option<PathBuf>,
    pub video_path: Option<PathBuf>,
    pub audio_path: Option<PathBuf>,
}

impl AutomationPathContext {
    /// Resolves standard `?data`, `?user`, `?temp`, `?local`, `?script`, `?video`, `?audio` prefixes.
    #[must_use]
    pub fn decode_path(&self, encoded: &str) -> String {
        let base_for = |token: &str| -> Option<PathBuf> {
            match token {
                "?data" => self.data_dir.clone(),
                "?user" => self.user_dir.clone(),
                "?temp" => self.temp_dir.clone().or_else(|| Some(std::env::temp_dir())),
                "?local" => self.local_dir.clone(),
                "?script" => self
                    .script_path
                    .as_deref()
                    .and_then(Path::parent)
                    .map(Path::to_path_buf),
                "?video" => self
                    .video_path
                    .as_deref()
                    .and_then(Path::parent)
                    .map(Path::to_path_buf),
                "?audio" => self
                    .audio_path
                    .as_deref()
                    .and_then(Path::parent)
                    .map(Path::to_path_buf),
                _ => None,
            }
        };
        for prefix in [
            "?data", "?user", "?temp", "?local", "?script", "?video", "?audio",
        ] {
            if encoded == prefix {
                if let Some(dir) = base_for(prefix) {
                    return dir.to_string_lossy().into_owned();
                }
            } else if let Some(rest) = encoded
                .strip_prefix(prefix)
                .and_then(|s| s.strip_prefix('/').or_else(|| s.strip_prefix('\\')))
                && let Some(dir) = base_for(prefix)
            {
                return dir.join(rest).to_string_lossy().into_owned();
            }
        }
        encoded.to_owned()
    }
}

/// Discovered Lua script entry in the Automation Manager.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutomationScriptInfo {
    pub script_id: String,
    pub path: Option<PathBuf>,
    pub filename: String,
    pub name: String,
    pub description: String,
    pub author: String,
    pub version: String,
    pub namespace: String,
    pub is_bundled: bool,
    pub is_autoload: bool,
    pub load_error: Option<String>,
}

/// Registered Lua macro metadata (`aegisub.register_macro`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutomationMacroSpec {
    pub macro_id: String,
    pub script_id: String,
    pub name: String,
    pub description: String,
    pub has_validation: bool,
    pub has_is_active: bool,
}

/// Registered Lua export filter metadata (`aegisub.register_filter`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutomationFilterSpec {
    pub filter_id: String,
    pub script_id: String,
    pub name: String,
    pub description: String,
    pub priority: i32,
}

#[derive(Clone)]
struct ScriptSourceRecord {
    info: AutomationScriptInfo,
    source: String,
    include_dirs: Vec<PathBuf>,
}

/// Default `%APPDATA%\hlouis-sub-edit\automation` / config automation root directory.
#[must_use]
pub fn default_user_automation_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        user_dirs::var_dir("APPDATA").map(|p| p.join("hlouis-sub-edit").join("automation"))
    }
    #[cfg(not(windows))]
    {
        if let Some(xdg) = user_dirs::var_dir("XDG_CONFIG_HOME") {
            return Some(xdg.join("hlouis-sub-edit").join("automation"));
        }
        user_dirs::var_dir("HOME")
            .map(|h| h.join(".config").join("hlouis-sub-edit").join("automation"))
    }
}

/// Default exe-adjacent `automation` directory (`<exe_dir>/automation`).
#[must_use]
pub fn default_exe_automation_dir() -> Option<PathBuf> {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.join("automation")))
}

/// Runtime host context supplied to a macro invocation.
#[derive(Clone, Default)]
pub struct MacroRunContext<'a> {
    pub video: Option<&'a AutomationVideoContext>,
    pub text_extents: Option<Rc<dyn TextExtents>>,
    pub paths: Option<AutomationPathContext>,
    pub cancel_flag: Option<Arc<AtomicBool>>,
}

struct ScriptRegInput {
    script_id: String,
    path: Option<PathBuf>,
    filename: String,
    source: String,
    is_bundled: bool,
    is_autoload: bool,
    include_dirs: Vec<PathBuf>,
}

type MacroRegList = Vec<(String, String, bool, bool)>;
type FilterRegList = Vec<(String, String, i32)>;

fn configure_sandbox_vm(
    policy: &AutomationSandboxPolicy,
    runtime: &Rc<RefCell<RuntimeState>>,
) -> Result<(Lua, Table), AutomationError> {
    let lua = if policy.safe_sandbox {
        Lua::new_with(
            StdLib::TABLE | StdLib::STRING | StdLib::MATH | StdLib::OS | StdLib::PACKAGE,
            LuaOptions::default(),
        )?
    } else {
        Lua::new()
    };
    let _ = lua.set_memory_limit(policy.memory_limit_bytes);

    let aegisub_tbl = lua.create_table_with_capacity(0, 16)?;
    lua.globals().raw_set("aegisub", aegisub_tbl.clone())?;
    install_aegisub_runtime(&lua, &aegisub_tbl, runtime)?;

    let hook_interval = u32::try_from(policy.max_instructions.clamp(1, 4_096)).unwrap_or(4_096);
    let hook_step = u64::from(hook_interval);
    let hook_rt = Rc::clone(runtime);
    lua.set_global_hook(
        HookTriggers::new().every_nth_instruction(hook_interval),
        move |_lua, _debug| {
            let mut st = hook_rt.borrow_mut();
            st.instructions_executed = st.instructions_executed.saturating_add(hook_step);
            if st.is_cancelled() {
                st.aborted = true;
                return Err(mlua::Error::external(CancelledSentinel));
            }
            if st.aborted {
                return Err(st.abort_lua_error());
            }
            if st.instructions_executed > st.max_instructions {
                st.aborted = true;
                let msg = format!(
                    "sandbox instruction budget exceeded ({})",
                    st.max_instructions
                );
                st.abort_reason = Some(msg.clone());
                return Err(mlua::Error::RuntimeError(msg));
            }
            if st.total_exec_elapsed() > st.max_wall_time {
                st.aborted = true;
                let msg = format!(
                    "sandbox wall-clock timeout exceeded ({:?})",
                    st.max_wall_time
                );
                st.abort_reason = Some(msg.clone());
                return Err(mlua::Error::RuntimeError(msg));
            }
            Ok(VmState::Continue)
        },
    )?;

    Ok((lua, aegisub_tbl))
}

fn build_script_info_from_globals(
    g: &Table,
    input: &ScriptRegInput,
    load_error: Option<String>,
) -> AutomationScriptInfo {
    let str_global = |k: &str| -> String {
        g.get::<Value>(k)
            .ok()
            .map_or_else(String::new, |v| match v {
                Value::String(s) => s
                    .to_str()
                    .map_or_else(|_| String::new(), |st| st.to_owned()),
                Value::Integer(i) => i.to_string(),
                Value::Number(f) => f.to_string(),
                _ => String::new(),
            })
    };
    let name = {
        let s = str_global("script_name");
        if s.is_empty() {
            input.filename.clone()
        } else {
            s
        }
    };
    AutomationScriptInfo {
        script_id: input.script_id.clone(),
        path: input.path.clone(),
        filename: input.filename.clone(),
        name,
        description: str_global("script_description"),
        author: str_global("script_author"),
        version: str_global("script_version"),
        namespace: str_global("script_namespace"),
        is_bundled: input.is_bundled,
        is_autoload: input.is_autoload,
        load_error,
    }
}

fn make_registration_runtime(
    include_dirs: &[PathBuf],
    policy: &AutomationSandboxPolicy,
) -> Rc<RefCell<RuntimeState>> {
    Rc::new(RefCell::new(RuntimeState {
        logs: Vec::new(),
        log_bytes: 0,
        trace_level: policy.trace_level,
        cancelled: false,
        aborted: false,
        abort_reason: None,
        cancel_flag: Arc::new(AtomicBool::new(false)),
        progress_pct: 0.0,
        progress_task: None,
        progress_title: None,
        progress_sink: None,
        progress_wakeup: None,
        last_wakeup_pct_q4: -1,
        active_execution_ns: 0,
        active_slice_start: None,
        max_wall_time: policy.max_wall_time,
        instructions_executed: 0,
        max_instructions: policy.max_instructions,
        video: None,
        paths: AutomationPathContext {
            data_dir: default_exe_automation_dir(),
            user_dir: default_user_automation_dir(),
            temp_dir: Some(std::env::temp_dir()),
            local_dir: default_user_automation_dir(),
            script_path: None,
            video_path: None,
            audio_path: None,
        },
        allowed_include_dirs: include_dirs.to_vec(),
        loaded_includes: HashSet::new(),
        text_extents: Rc::new(FontTextExtents::new()),
        clipboard: Arc::new(Mutex::new(String::new())),
        safe_sandbox: policy.safe_sandbox,
    }))
}

#[allow(clippy::too_many_lines)]
fn eval_registration(
    input: &ScriptRegInput,
    policy: &AutomationSandboxPolicy,
) -> (
    AutomationScriptInfo,
    Vec<AutomationMacroSpec>,
    Vec<AutomationFilterSpec>,
) {
    let runtime = make_registration_runtime(&input.include_dirs, policy);

    let mut macros = Vec::new();
    let mut filters = Vec::new();

    let Ok((lua, aegisub_tbl)) = configure_sandbox_vm(policy, &runtime) else {
        return (
            AutomationScriptInfo {
                script_id: input.script_id.clone(),
                path: input.path.clone(),
                filename: input.filename.clone(),
                name: input.filename.clone(),
                description: String::new(),
                author: String::new(),
                version: String::new(),
                namespace: String::new(),
                is_bundled: input.is_bundled,
                is_autoload: input.is_autoload,
                load_error: Some("failed to initialize Lua VM".to_owned()),
            },
            macros,
            filters,
        );
    };

    let macro_defs: Rc<RefCell<MacroRegList>> = Rc::new(RefCell::new(Vec::new()));
    let filter_defs: Rc<RefCell<FilterRegList>> = Rc::new(RefCell::new(Vec::new()));

    let macro_sink = Rc::clone(&macro_defs);
    let register_macro_fn = lua.create_function(
        move |_,
              (name, desc, _proc, val_fn, active_fn): (
            String,
            Option<String>,
            Value,
            Option<Value>,
            Option<Value>,
        )| {
            macro_sink.borrow_mut().push((
                name,
                desc.unwrap_or_default(),
                matches!(val_fn, Some(Value::Function(_))),
                matches!(active_fn, Some(Value::Function(_))),
            ));
            Ok(())
        },
    );
    let filter_sink = Rc::clone(&filter_defs);
    let register_filter_fn = lua.create_function(
        move |_,
              (name, desc, prio, _proc, _panel): (
            String,
            Option<String>,
            Option<i32>,
            Value,
            Option<Value>,
        )| {
            filter_sink
                .borrow_mut()
                .push((name, desc.unwrap_or_default(), prio.unwrap_or(0)));
            Ok(())
        },
    );

    if let (Ok(rm), Ok(rf)) = (register_macro_fn, register_filter_fn) {
        let _ = aegisub_tbl.raw_set("register_macro", rm);
        let _ = aegisub_tbl.raw_set("register_filter", rf);
    }

    if policy.safe_sandbox && input.source.as_bytes().starts_with(b"\x1b") {
        return (
            AutomationScriptInfo {
                script_id: input.script_id.clone(),
                path: input.path.clone(),
                filename: input.filename.clone(),
                name: input.filename.clone(),
                description: String::new(),
                author: String::new(),
                version: String::new(),
                namespace: String::new(),
                is_bundled: input.is_bundled,
                is_autoload: input.is_autoload,
                load_error: Some("binary bytecode chunk blocked in sandbox".to_owned()),
            },
            macros,
            filters,
        );
    }

    runtime.borrow_mut().begin_exec_slice();
    let load_res = lua
        .load(&input.source)
        .set_name(&input.filename)
        .set_mode(ChunkMode::Text)
        .exec();
    runtime.borrow_mut().pause_exec_slice();

    let info = build_script_info_from_globals(
        &lua.globals(),
        input,
        load_res.err().map(|e| e.to_string()),
    );
    let script_id = &input.script_id;
    for (idx, (m_name, m_desc, has_validation, has_is_active)) in
        macro_defs.borrow().iter().enumerate()
    {
        macros.push(AutomationMacroSpec {
            macro_id: format!("{script_id}#m{idx}"),
            script_id: script_id.clone(),
            name: m_name.clone(),
            description: m_desc.clone(),
            has_validation: *has_validation,
            has_is_active: *has_is_active,
        });
    }
    for (idx, (f_name, f_desc, prio)) in filter_defs.borrow().iter().enumerate() {
        filters.push(AutomationFilterSpec {
            filter_id: format!("{script_id}#f{idx}"),
            script_id: script_id.clone(),
            name: f_name.clone(),
            description: f_desc.clone(),
            priority: *prio,
        });
    }

    (info, macros, filters)
}

/// Coroutine session running an active Lua macro cleanly across `aegisub.dialog.display` yields.
pub struct MacroSession {
    macro_info: AutomationMacroSpec,
    thread: Thread,
    subs_state: Rc<RefCell<SubsState>>,
    runtime: Rc<RefCell<RuntimeState>>,
    pending_dialog: Option<LuaDialogSpec>,
    initial_subs_ud: Option<mlua::AnyUserData>,
    initial_sel_tbl: Option<Table>,
    initial_act_val: Option<Value>,
    // Keep `lua` LAST so Lua handles (`Thread`, `Table`, `AnyUserData`) drop before `Lua` VM.
    lua: Lua,
}

impl std::fmt::Debug for MacroSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MacroSession")
            .field("macro_info", &self.macro_info)
            .field("pending_dialog", &self.pending_dialog)
            .finish_non_exhaustive()
    }
}

fn parse_lua_selection_return(
    ret_vals: MultiValue,
) -> Result<(Option<Vec<isize>>, Option<isize>), AutomationError> {
    let ret_vec: Vec<Value> = ret_vals.into_iter().collect();
    let parse_isize = |v: &Value| -> Option<isize> {
        match v {
            Value::Integer(n) => isize::try_from(*n).ok(),
            Value::Number(f) if f.is_finite() =>
            {
                #[allow(clippy::cast_possible_truncation)]
                Some(f.trunc() as isize)
            }
            _ => None,
        }
    };
    let lua_sel = if let Some(Value::Table(sel_tbl)) = ret_vec.first() {
        let sel_len = sel_tbl.raw_len();
        if sel_len > MAX_SUBS_BATCH {
            return Err(AutomationError::ResourceLimit(format!(
                "returned selection table length {sel_len} exceeds maximum {MAX_SUBS_BATCH}"
            )));
        }
        let mut items = Vec::with_capacity(sel_len.min(1024));
        for i in 1..=sel_len {
            if let Some(idx) = parse_isize(&sel_tbl.raw_get::<Value>(i)?) {
                items.push(idx);
            }
        }
        Some(items)
    } else {
        None
    };
    let lua_act = ret_vec.get(1).and_then(parse_isize);
    Ok((lua_sel, lua_act))
}

impl MacroSession {
    /// Returns the macro metadata currently running.
    #[must_use]
    pub fn macro_spec(&self) -> &AutomationMacroSpec {
        &self.macro_info
    }

    /// Returns the currently displayed Lua dialog spec if suspended on `aegisub.dialog.display`.
    #[must_use]
    pub fn pending_dialog(&self) -> Option<&LuaDialogSpec> {
        self.pending_dialog.as_ref()
    }

    /// Returns shared cancellation atomic flag for UI Cancel / abort button.
    #[must_use]
    pub fn cancel_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.runtime.borrow().cancel_flag)
    }

    /// Starts executing the macro coroutine until completion, cancellation, or `ShowDialog`.
    pub fn step_initial(mut self) -> Result<(Option<Self>, MacroStep), AutomationError> {
        let mut args = MultiValue::new();
        if let Some(ud) = self.initial_subs_ud.take() {
            args.push_back(Value::UserData(ud));
        }
        if let Some(sel) = self.initial_sel_tbl.take() {
            args.push_back(Value::Table(sel));
        }
        if let Some(act) = self.initial_act_val.take() {
            args.push_back(act);
        }
        self.resume_with(args)
    }

    /// Resumes the suspended macro coroutine with dialog user response (`None` = Esc / `[X]` / cancel).
    pub fn resume_dialog(
        mut self,
        response: Option<&LuaDialogResult>,
    ) -> Result<(Option<Self>, MacroStep), AutomationError> {
        let Some(spec) = self.pending_dialog.take() else {
            return Err(AutomationError::InvalidDialogSpec(
                "macro is not suspended on a dialog".to_owned(),
            ));
        };
        let args = encode_dialog_resume(&self.lua, &spec, response)?;
        self.resume_with(args)
    }

    fn resume_with(
        mut self,
        args: MultiValue,
    ) -> Result<(Option<Self>, MacroStep), AutomationError> {
        self.runtime.borrow_mut().begin_exec_slice();
        let res: mlua::Result<MultiValue> = self.thread.resume(args);
        self.runtime.borrow_mut().pause_exec_slice();

        match res {
            Ok(ret_vals) => {
                if self.thread.status() == ThreadStatus::Resumable {
                    let vals: Vec<Value> = ret_vals.clone().into_iter().collect();
                    let is_dialog = matches!(
                        vals.first(),
                        Some(Value::String(s)) if s.to_str().ok().as_deref() == Some("__hlouis_dialog__")
                    );
                    if is_dialog {
                        let cfg = vals.get(1).cloned().unwrap_or(Value::Nil);
                        let btns = vals.get(2).cloned().unwrap_or(Value::Nil);
                        let ids = vals.get(3).cloned().unwrap_or(Value::Nil);
                        let spec =
                            parse_dialog_yield_args(self.macro_info.name.clone(), cfg, btns, ids)?;
                        self.pending_dialog = Some(spec.clone());
                        return Ok((Some(self), MacroStep::ShowDialog(spec)));
                    }
                    return Err(AutomationError::InvalidScript(
                        "macro called coroutine.yield outside aegisub.dialog.display".to_owned(),
                    ));
                }

                if self.runtime.borrow().is_cancelled() {
                    let logs = std::mem::take(&mut self.runtime.borrow_mut().logs);
                    return Ok((None, MacroStep::Cancelled { logs }));
                }

                let (lua_sel, lua_act) = parse_lua_selection_return(ret_vals)?;

                let Self {
                    macro_info,
                    thread,
                    subs_state,
                    runtime,
                    pending_dialog: _,
                    initial_subs_ud,
                    initial_sel_tbl,
                    initial_act_val,
                    lua,
                } = self;
                drop(initial_subs_ud);
                drop(initial_sel_tbl);
                drop(initial_act_val);
                drop(thread);
                drop(lua);

                let subs_snapshot = Rc::try_unwrap(subs_state)
                    .map_or_else(|rc| rc.borrow().clone(), RefCell::into_inner);
                let (selected_events, active_event) =
                    subs_snapshot.lua_opt_to_events_selection(lua_sel.as_deref(), lua_act);
                let out_script = subs_snapshot.into_script();
                let rt = runtime.borrow();
                let logs = rt.logs.clone();
                let summary = format!("Automation: {}", macro_info.name);
                let outcome = MacroOutcome {
                    macro_id: macro_info.macro_id,
                    macro_name: macro_info.name,
                    script: out_script,
                    selected_events,
                    active_event,
                    logs,
                    progress_title: rt.progress_title.clone(),
                    progress_task: rt.progress_task.clone(),
                    summary,
                };
                Ok((None, MacroStep::Finished(Box::new(outcome))))
            }
            Err(err) => {
                let mapped = {
                    let rt = self.runtime.borrow();
                    map_lua_exec_error(err, &rt)
                };
                if matches!(mapped, AutomationError::Cancelled) {
                    let logs = std::mem::take(&mut self.runtime.borrow_mut().logs);
                    return Ok((None, MacroStep::Cancelled { logs }));
                }
                Err(mapped)
            }
        }
    }
}

fn find_error_cause<T: std::error::Error + 'static>(err: &mlua::Error) -> Option<&T> {
    if let Some(found) = err.downcast_ref::<T>() {
        return Some(found);
    }
    if let mlua::Error::CallbackError { cause, .. } = err {
        return find_error_cause::<T>(cause);
    }
    None
}

fn map_lua_exec_error(err: mlua::Error, runtime: &RuntimeState) -> AutomationError {
    if runtime.is_cancelled() || find_error_cause::<CancelledSentinel>(&err).is_some() {
        return AutomationError::Cancelled;
    }
    if let Some(auto_err) = find_error_cause::<AutomationError>(&err) {
        match auto_err {
            AutomationError::SandboxViolation(s) => {
                return AutomationError::SandboxViolation(s.clone());
            }
            AutomationError::ResourceLimit(s) => return AutomationError::ResourceLimit(s.clone()),
            AutomationError::Cancelled => return AutomationError::Cancelled,
            AutomationError::SubsError(s) => return AutomationError::SubsError(s.clone()),
            AutomationError::InvalidDialogSpec(s) => {
                return AutomationError::InvalidDialogSpec(s.clone());
            }
            AutomationError::InvalidScript(s) => return AutomationError::InvalidScript(s.clone()),
            _ => {}
        }
    }
    let msg = err.to_string();
    if msg.contains("budget exceeded")
        || msg.contains("timeout exceeded")
        || msg.contains("not enough memory")
        || (msg.contains("exceeds") && msg.contains("limit"))
    {
        return AutomationError::ResourceLimit(msg);
    }
    if msg.contains("blocked include") || msg.contains("blocked binary bytecode") {
        return AutomationError::SandboxViolation(msg);
    }
    AutomationError::Lua(err)
}

/// Evaluates an export filter over `script`, returning the modified script and recorded logs.
#[derive(Debug, Clone, PartialEq)]
pub struct FilterOutcome {
    pub filter_name: String,
    pub script: ScriptFile,
    pub logs: Vec<MacroLogEntry>,
}

/// Live snapshot of progress reported by a running Automation 4 macro.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct MacroProgressSnapshot {
    pub title: Option<String>,
    pub task: Option<String>,
    pub progress: Option<f32>,
}

/// Event emitted from a background Automation 4 macro worker thread.
#[derive(Debug)]
pub enum BackgroundMacroEvent {
    /// Macro yielded on `aegisub.dialog.display(...)` and awaits UI input.
    ShowDialog(LuaDialogSpec),
    /// Macro completed cleanly and produced `MacroOutcome`.
    Finished(Box<MacroOutcome>),
    /// Macro was cancelled by `aegisub.cancel()`, Cancel/`[X]`, or external cancel flag.
    Cancelled { logs: Vec<MacroLogEntry> },
    /// Macro execution failed with a formatted error message.
    Error(String),
}

enum BackgroundMacroCmd {
    ResumeDialog(Option<LuaDialogResult>),
    Cancel,
}

/// Thread-safe handle driving an Automation 4 macro coroutine on a dedicated background
/// thread owning the `!Send` Lua VM and platform `TextExtents` implementation.
pub struct BackgroundMacroRunner {
    cancel_flag: Arc<AtomicBool>,
    progress: Arc<Mutex<MacroProgressSnapshot>>,
    event_rx: std::sync::mpsc::Receiver<BackgroundMacroEvent>,
    cmd_tx: std::sync::mpsc::Sender<BackgroundMacroCmd>,
    join_handle: Mutex<Option<std::thread::JoinHandle<()>>>,
}

impl std::fmt::Debug for BackgroundMacroRunner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BackgroundMacroRunner")
            .field(
                "cancel_requested",
                &self.cancel_flag.load(Ordering::Relaxed),
            )
            .finish_non_exhaustive()
    }
}

impl BackgroundMacroRunner {
    /// Shared atomic cancellation flag wired into the background Lua VM hook.
    #[must_use]
    pub fn cancel_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.cancel_flag)
    }

    /// Requests cooperative cancellation of the running macro without blocking.
    pub fn request_cancel(&self) {
        self.cancel_flag.store(true, Ordering::Relaxed);
        let _ = self.cmd_tx.send(BackgroundMacroCmd::Cancel);
    }

    /// Reads the latest progress snapshot (`title`, `task`, normalized `0.0..=1.0` `progress`).
    #[must_use]
    pub fn progress_snapshot(&self) -> MacroProgressSnapshot {
        self.progress
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Returns `true` if the background worker handle has been reaped or the thread has exited.
    #[must_use]
    pub fn is_worker_finished(&self) -> bool {
        self.join_handle
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .is_none_or(std::thread::JoinHandle::is_finished)
    }

    fn reap_finished_handle(&self) {
        let finished_handle = {
            let mut guard = self
                .join_handle
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if guard
                .as_ref()
                .is_some_and(std::thread::JoinHandle::is_finished)
            {
                guard.take()
            } else {
                None
            }
        };
        if let Some(handle) = finished_handle {
            let _ = handle.join();
        }
    }

    /// Polls for the next [`BackgroundMacroEvent`] without blocking the UI thread, reaping
    /// the background worker [`std::thread::JoinHandle`] once the worker completes.
    ///
    /// # Errors
    /// Returns [`std::sync::mpsc::TryRecvError`] when no event is currently queued.
    pub fn try_recv(&self) -> Result<BackgroundMacroEvent, std::sync::mpsc::TryRecvError> {
        let res = self.event_rx.try_recv();
        if matches!(
            &res,
            Ok(BackgroundMacroEvent::Finished(_)
                | BackgroundMacroEvent::Cancelled { .. }
                | BackgroundMacroEvent::Error(_))
                | Err(std::sync::mpsc::TryRecvError::Disconnected)
        ) {
            self.reap_finished_handle();
        }
        res
    }

    /// Sends a user dialog response (`None` = Esc/`[X]`/Cancel button) to resume the coroutine.
    ///
    /// # Errors
    /// Returns [`AutomationError::InvalidDialogSpec`] if the worker thread has already exited.
    pub fn send_dialog_result(
        &self,
        result: Option<LuaDialogResult>,
    ) -> Result<(), AutomationError> {
        self.cmd_tx
            .send(BackgroundMacroCmd::ResumeDialog(result))
            .map_err(|_| {
                AutomationError::InvalidDialogSpec(
                    "background macro worker is no longer running".to_owned(),
                )
            })
    }

    /// Waits for the worker thread to exit (intended for cleanup/tests outside the UI thread).
    pub fn join(self) {
        let handle = self
            .join_handle
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(handle) = handle {
            let _ = handle.join();
        }
    }
}

/// Joins `handle` immediately if the thread has already finished; otherwise hands it off to
/// a single lazily-started background reaper thread so the caller (e.g. UI thread `Drop`)
/// never sleeps or spins while still ensuring the OS thread handle is reaped.
pub fn reap_join_handle_nonblocking(handle: std::thread::JoinHandle<()>) {
    static REAPER_TX: OnceLock<Option<std::sync::mpsc::Sender<std::thread::JoinHandle<()>>>> =
        OnceLock::new();
    if handle.is_finished() {
        let _ = handle.join();
        return;
    }
    let tx = REAPER_TX.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::channel::<std::thread::JoinHandle<()>>();
        let spawned = std::thread::Builder::new()
            .name("auto4-thread-reaper".to_owned())
            .spawn(move || {
                while let Ok(worker) = rx.recv() {
                    let _ = worker.join();
                }
            });
        spawned.ok().map(|_| tx)
    });
    if let Some(tx) = tx {
        let _ = tx.send(handle);
    }
}

impl Drop for BackgroundMacroRunner {
    fn drop(&mut self) {
        self.request_cancel();
        let handle = self
            .join_handle
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(handle) = handle {
            reap_join_handle_nonblocking(handle);
        }
    }
}

/// Factory closure creating a thread-local [`TextExtents`] implementation on the macro worker thread.
pub type TextExtentsFactory = Box<dyn FnOnce() -> Option<Rc<dyn TextExtents>> + Send>;

struct PreparedMacroLaunch {
    macro_spec: AutomationMacroSpec,
    macro_local_idx: usize,
    same_name_ordinal: usize,
    source: String,
    filename: String,
    include_dirs: Vec<PathBuf>,
    policy: AutomationSandboxPolicy,
    clipboard: Arc<Mutex<String>>,
    script: ScriptFile,
    selected_events: Vec<usize>,
    active_event: Option<usize>,
    video: Option<AutomationVideoContext>,
    paths: Option<AutomationPathContext>,
    cancel_flag: Arc<AtomicBool>,
    progress_sink: Arc<Mutex<MacroProgressSnapshot>>,
    wakeup: Option<Arc<dyn Fn() + Send + Sync>>,
    extents_factory: Option<TextExtentsFactory>,
}

static NEXT_HOST_ID: AtomicU64 = AtomicU64::new(1);

struct CachedValidationVm {
    source_len: usize,
    source_hash: u64,
    policy: AutomationSandboxPolicy,
    include_dirs: Vec<PathBuf>,
    runtime: Rc<RefCell<RuntimeState>>,
    val_fns: Vec<(String, Option<mlua::Function>)>,
    // Keep `lua` LAST so Lua function handles drop before the VM.
    lua: Lua,
}

thread_local! {
    static VALIDATION_VM_CACHE: RefCell<HashMap<(u64, String), CachedValidationVm>> =
        RefCell::new(HashMap::new());
}

fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

fn clear_validation_cache_for_host(host_id: u64) {
    VALIDATION_VM_CACHE.with(|cache| {
        cache.borrow_mut().retain(|(hid, _), _| *hid != host_id);
    });
}

fn clear_validation_cache_for_script(host_id: u64, script_id: &str) {
    VALIDATION_VM_CACHE.with(|cache| {
        cache
            .borrow_mut()
            .retain(|(hid, sid), _| !(*hid == host_id && sid == script_id));
    });
}

/// Central host managing discovered Lua Automation 4 scripts, macros, filters, and execution.
pub struct AutomationHost {
    host_id: u64,
    policy: AutomationSandboxPolicy,
    include_bundled: bool,
    autoload_dirs: Vec<PathBuf>,
    include_dirs: Vec<PathBuf>,
    explicit_scripts: Vec<PathBuf>,
    scripts: Vec<ScriptSourceRecord>,
    macros: Vec<AutomationMacroSpec>,
    filters: Vec<AutomationFilterSpec>,
    clipboard: Arc<Mutex<String>>,
    /// Cached validation results keyed by `(macro_id, doc_revision, selection_hash)` or cleared on reload.
    validation_cache: HashMap<String, bool>,
}

impl Drop for AutomationHost {
    fn drop(&mut self) {
        clear_validation_cache_for_host(self.host_id);
    }
}

impl Default for AutomationHost {
    fn default() -> Self {
        Self::new(AutomationSandboxPolicy::default(), true)
    }
}

impl AutomationHost {
    /// Creates a new Automation 4 host with optional bundled example macros.
    #[must_use]
    pub fn new(policy: AutomationSandboxPolicy, include_bundled: bool) -> Self {
        let host_id = NEXT_HOST_ID.fetch_add(1, Ordering::Relaxed);
        let mut host = Self {
            host_id,
            policy,
            include_bundled,
            autoload_dirs: Vec::new(),
            include_dirs: Vec::new(),
            explicit_scripts: Vec::new(),
            scripts: Vec::new(),
            macros: Vec::new(),
            filters: Vec::new(),
            clipboard: Arc::new(Mutex::new(String::new())),
            validation_cache: HashMap::new(),
        };
        if let Some(exe_dir) = default_exe_automation_dir() {
            host.autoload_dirs.push(exe_dir.join("autoload"));
            host.include_dirs.push(exe_dir.join("include"));
        }
        host
    }

    /// Creates a host configured only with default system dirs + bundled scripts and loads immediately.
    #[must_use]
    pub fn new_loaded() -> Self {
        let mut h = Self::default();
        let _ = h.reload_all();
        h
    }

    /// Updates sandbox policy.
    pub fn set_policy(&mut self, policy: AutomationSandboxPolicy) {
        if self.policy != policy {
            self.policy = policy;
            clear_validation_cache_for_host(self.host_id);
        }
    }

    /// Returns active sandbox policy.
    #[must_use]
    pub const fn policy(&self) -> &AutomationSandboxPolicy {
        &self.policy
    }

    /// Replaces user-configured autoload directories cleanly while keeping system dirs if requested.
    pub fn configure_paths(
        &mut self,
        extra_autoload_dirs: Vec<PathBuf>,
        extra_include_dirs: Vec<PathBuf>,
        explicit_scripts: Vec<PathBuf>,
    ) {
        self.autoload_dirs.clear();
        self.include_dirs.clear();
        if let Some(exe_dir) = default_exe_automation_dir() {
            self.autoload_dirs.push(exe_dir.join("autoload"));
            self.include_dirs.push(exe_dir.join("include"));
        }
        for d in extra_autoload_dirs {
            if !self.autoload_dirs.contains(&d) {
                if let Some(parent) = d.parent() {
                    let inc = parent.join("include");
                    if !self.include_dirs.contains(&inc) {
                        self.include_dirs.push(inc);
                    }
                }
                self.autoload_dirs.push(d);
            }
        }
        for d in extra_include_dirs {
            if !self.include_dirs.contains(&d) {
                self.include_dirs.push(d);
            }
        }
        self.explicit_scripts = explicit_scripts;
    }

    /// Replaces ONLY the explicit autoload/include directories (ideal for isolated tests).
    pub fn set_isolated_dirs(
        &mut self,
        autoload_dirs: Vec<PathBuf>,
        include_dirs: Vec<PathBuf>,
        explicit_scripts: Vec<PathBuf>,
    ) {
        self.autoload_dirs = autoload_dirs;
        self.include_dirs = include_dirs;
        self.explicit_scripts = explicit_scripts;
    }

    /// Reads shared sandbox clipboard text.
    #[must_use]
    pub fn clipboard_text(&self) -> String {
        self.clipboard
            .lock()
            .map_or_else(|_| String::new(), |g| g.clone())
    }

    /// Sets shared sandbox clipboard text.
    pub fn set_clipboard_text(&self, text: &str) {
        if let Ok(mut g) = self.clipboard.lock() {
            text.clone_into(&mut *g);
        }
    }

    /// Clears and reloads all bundled, autoload, and explicit `.lua` scripts cleanly.
    pub fn reload_all(&mut self) -> Result<usize, AutomationError> {
        // Stage into cleared vectors while retaining the prior registry so any true
        // autoload `read_dir` / directory-metadata failure restores valid entries intact.
        let prev_scripts = std::mem::take(&mut self.scripts);
        let prev_macros = std::mem::take(&mut self.macros);
        let prev_filters = std::mem::take(&mut self.filters);
        let prev_validation_cache = std::mem::take(&mut self.validation_cache);

        if self.include_bundled {
            let inc_dirs = self.include_dirs.clone();
            for &(script_id, filename, src) in BUNDLED_SCRIPTS {
                self.register_record(ScriptRegInput {
                    script_id: script_id.to_owned(),
                    path: None,
                    filename: filename.to_owned(),
                    source: src.to_owned(),
                    is_bundled: true,
                    is_autoload: true,
                    include_dirs: inc_dirs.clone(),
                });
            }
        }

        let mut seen_paths = HashSet::new();
        let autoloads = self.autoload_dirs.clone();
        for dir in autoloads {
            if let Err(err) = self.scan_autoload_dir(&dir, &mut seen_paths) {
                self.scripts = prev_scripts;
                self.macros = prev_macros;
                self.filters = prev_filters;
                self.validation_cache = prev_validation_cache;
                return Err(err);
            }
        }

        clear_validation_cache_for_host(self.host_id);

        let explicit = self.explicit_scripts.clone();
        for path in explicit {
            let key = fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
            if !seen_paths.insert(key.clone()) {
                continue;
            }
            if let Err(err) = self.load_script_internal(&path, false) {
                let script_id = format!("file://{}", key.display());
                let filename = path
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("script.lua")
                    .to_owned();
                self.register_broken_script(
                    script_id,
                    Some(path),
                    filename,
                    err.to_string(),
                    false,
                );
            }
        }

        Ok(self.scripts.len())
    }

    /// Reloads a single script entry by `script_id` while preserving its autoload classification.
    pub fn reload_script(&mut self, script_id: &str) -> Result<(), AutomationError> {
        let found = self
            .scripts
            .iter()
            .find(|s| s.info.script_id == script_id)
            .map(|s| (s.info.path.clone(), s.info.is_autoload));
        match found {
            Some((Some(path), is_autoload)) => {
                // Evict cached validation VMs across the host because included helper files
                // may have changed without altering the top-level script's source hash.
                clear_validation_cache_for_host(self.host_id);
                if let Err(err) = self.load_script_internal(&path, is_autoload) {
                    let _ = self.remove_script_by_id(script_id);
                    let filename = path
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or("script.lua")
                        .to_owned();
                    self.register_broken_script(
                        script_id.to_owned(),
                        Some(path),
                        filename,
                        err.to_string(),
                        is_autoload,
                    );
                    return Err(err);
                }
                Ok(())
            }
            Some((None, _)) => {
                let _ = self.reload_all()?;
                Ok(())
            }
            None => Err(AutomationError::InvalidScript(format!(
                "unknown script id: {script_id}"
            ))),
        }
    }

    fn scan_autoload_dir(
        &mut self,
        dir: &Path,
        seen_paths: &mut HashSet<PathBuf>,
    ) -> Result<(), AutomationError> {
        match fs::metadata(dir) {
            Ok(meta) if meta.is_dir() => {}
            Ok(_) => {
                return Err(AutomationError::Io {
                    path: dir.to_path_buf(),
                    source: std::io::Error::new(
                        std::io::ErrorKind::NotADirectory,
                        "autoload path is not a directory",
                    ),
                });
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(err) => {
                return Err(AutomationError::Io {
                    path: dir.to_path_buf(),
                    source: err,
                });
            }
        }
        let mut entries = Vec::new();
        let read_dir = fs::read_dir(dir).map_err(|source| AutomationError::Io {
            path: dir.to_path_buf(),
            source,
        })?;
        for entry_res in read_dir {
            let entry = entry_res.map_err(|source| AutomationError::Io {
                path: dir.to_path_buf(),
                source,
            })?;
            let path = entry.path();
            if path.is_file()
                && path
                    .extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|e| e.eq_ignore_ascii_case("lua"))
            {
                entries.push(path);
            }
        }
        entries.sort();
        let mut dirs_for_script = self.include_dirs.clone();
        dirs_for_script.push(dir.to_path_buf());
        if let Some(parent) = dir.parent() {
            dirs_for_script.push(parent.join("include"));
        }
        for path in entries {
            let key = fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
            if !seen_paths.insert(key.clone()) {
                continue;
            }
            let filename = path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("script.lua")
                .to_owned();
            let script_id = format!("file://{}", key.display());
            match fs::read_to_string(&path) {
                Ok(src) => self.register_record(ScriptRegInput {
                    script_id,
                    path: Some(path),
                    filename,
                    source: src,
                    is_bundled: false,
                    is_autoload: true,
                    include_dirs: dirs_for_script.clone(),
                }),
                Err(e) => {
                    self.register_broken_script(
                        script_id,
                        Some(path),
                        filename,
                        e.to_string(),
                        true,
                    );
                }
            }
        }
        Ok(())
    }

    /// Loads (or reloads) a single `.lua` script file from disk into the host.
    pub fn load_script(&mut self, path: &Path) -> Result<AutomationScriptInfo, AutomationError> {
        if !path.is_file() {
            return Err(AutomationError::ScriptNotFound(path.to_path_buf()));
        }
        if !self.explicit_scripts.iter().any(|p| p == path) {
            self.explicit_scripts.push(path.to_path_buf());
        }
        self.load_script_internal(path, false)
    }

    /// Loads and registers an in-memory Lua Automation 4 script (useful for fuzzing and tests).
    ///
    /// # Errors
    /// Returns [`AutomationError::InvalidScript`] if registering the script fails.
    pub fn load_script_source(
        &mut self,
        virtual_name: &str,
        source: &str,
    ) -> Result<AutomationScriptInfo, AutomationError> {
        let script_id = format!("mem://{virtual_name}");
        self.remove_script_by_id(&script_id);
        self.register_record(ScriptRegInput {
            script_id: script_id.clone(),
            path: None,
            filename: virtual_name.to_owned(),
            source: source.to_owned(),
            is_bundled: false,
            is_autoload: false,
            include_dirs: self.include_dirs.clone(),
        });
        self.scripts
            .iter()
            .find(|s| s.info.script_id == script_id)
            .map(|s| s.info.clone())
            .ok_or_else(|| AutomationError::InvalidScript("script failed to register".to_owned()))
    }

    fn load_script_internal(
        &mut self,
        path: &Path,
        is_autoload: bool,
    ) -> Result<AutomationScriptInfo, AutomationError> {
        let key = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        let script_id = format!("file://{}", key.display());
        self.remove_script_by_id(&script_id);

        let filename = path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("script.lua")
            .to_owned();
        let src = fs::read_to_string(path).map_err(|source| AutomationError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        let mut inc_dirs = self.include_dirs.clone();
        if let Some(parent) = path.parent() {
            inc_dirs.push(parent.to_path_buf());
            if let Some(grand) = parent.parent() {
                inc_dirs.push(grand.join("include"));
            }
        }
        self.register_record(ScriptRegInput {
            script_id: script_id.clone(),
            path: Some(path.to_path_buf()),
            filename,
            source: src,
            is_bundled: false,
            is_autoload,
            include_dirs: inc_dirs,
        });
        self.scripts
            .iter()
            .find(|s| s.info.script_id == script_id)
            .map(|s| s.info.clone())
            .ok_or_else(|| AutomationError::InvalidScript("script failed to register".to_owned()))
    }

    /// Unloads a script by path or script ID cleanly.
    pub fn remove_script(&mut self, script_id_or_path: &str) -> bool {
        let target = Path::new(script_id_or_path);
        let canon = fs::canonicalize(target).ok();
        self.explicit_scripts.retain(|p| {
            p.to_string_lossy() != script_id_or_path
                && canon
                    .as_ref()
                    .is_none_or(|c| fs::canonicalize(p).ok().as_ref() != Some(c))
        });
        self.remove_script_by_id(script_id_or_path)
            || canon
                .as_ref()
                .is_some_and(|c| self.remove_script_by_id(&format!("file://{}", c.display())))
    }

    fn remove_script_by_id(&mut self, script_id: &str) -> bool {
        let before = self.scripts.len();
        self.scripts.retain(|s| s.info.script_id != script_id);
        self.macros.retain(|m| m.script_id != script_id);
        self.filters.retain(|f| f.script_id != script_id);
        self.validation_cache.clear();
        clear_validation_cache_for_script(self.host_id, script_id);
        self.scripts.len() < before
    }

    fn register_record(&mut self, input: ScriptRegInput) {
        let (info, macros, filters) = eval_registration(&input, &self.policy);
        self.scripts.push(ScriptSourceRecord {
            info,
            source: input.source,
            include_dirs: input.include_dirs,
        });
        self.macros.extend(macros);
        self.filters.extend(filters);
    }

    fn register_broken_script(
        &mut self,
        script_id: String,
        path: Option<PathBuf>,
        filename: String,
        err: String,
        is_autoload: bool,
    ) {
        self.scripts.push(ScriptSourceRecord {
            info: AutomationScriptInfo {
                script_id,
                path,
                filename: filename.clone(),
                name: filename,
                description: String::new(),
                author: String::new(),
                version: String::new(),
                namespace: String::new(),
                is_bundled: false,
                is_autoload,
                load_error: Some(err),
            },
            source: String::new(),
            include_dirs: Vec::new(),
        });
    }

    /// Lists all loaded scripts (bundled + autoload + explicit), preserving load order.
    #[must_use]
    pub fn scripts(&self) -> Vec<&AutomationScriptInfo> {
        self.scripts.iter().map(|r| &r.info).collect()
    }

    /// Lists all registered macros across loaded scripts.
    #[must_use]
    pub fn macros(&self) -> &[AutomationMacroSpec] {
        &self.macros
    }

    /// Lists all registered export filters across loaded scripts.
    #[must_use]
    pub fn filters(&self) -> &[AutomationFilterSpec] {
        &self.filters
    }

    /// Lists explicitly loaded (non-autoload) script paths for settings persistence.
    #[must_use]
    pub fn explicit_script_paths(&self) -> &[PathBuf] {
        &self.explicit_scripts
    }

    /// Lists autoload directories currently watched by this host.
    #[must_use]
    pub fn autoload_dirs(&self) -> &[PathBuf] {
        &self.autoload_dirs
    }

    /// Evaluates every macro's optional `validation_function(subs, selected_lines, active_line)`
    /// cleanly (with read-only `subs`) returning a map `macro_id -> enabled`.
    pub fn validate_all_macros(
        &mut self,
        script: &ScriptFile,
        selected_events: &[usize],
        active_event: Option<usize>,
    ) -> HashMap<String, bool> {
        let any_validation = self.scripts.iter().any(|rec| {
            rec.info.load_error.is_none()
                && self
                    .macros
                    .iter()
                    .any(|m| m.script_id == rec.info.script_id && m.has_validation)
        });
        if !any_validation {
            let mut results = HashMap::with_capacity(self.macros.len());
            for rec in &self.scripts {
                let enabled = rec.info.load_error.is_none();
                for m in self
                    .macros
                    .iter()
                    .filter(|m| m.script_id == rec.info.script_id)
                {
                    results.insert(m.macro_id.clone(), enabled);
                }
            }
            self.validation_cache.clone_from(&results);
            return results;
        }
        self.validate_all_macros_shared(Arc::new(script.clone()), selected_events, active_event)
    }

    /// Evaluates macro validations using a shared [`Arc<ScriptFile>`] (zero full-script clone).
    pub fn validate_all_macros_shared(
        &mut self,
        script: Arc<ScriptFile>,
        selected_events: &[usize],
        active_event: Option<usize>,
    ) -> HashMap<String, bool> {
        let mut results = HashMap::with_capacity(self.macros.len());
        let any_validation = self.scripts.iter().any(|rec| {
            rec.info.load_error.is_none()
                && self
                    .macros
                    .iter()
                    .any(|m| m.script_id == rec.info.script_id && m.has_validation)
        });
        if !any_validation {
            for rec in &self.scripts {
                let enabled = rec.info.load_error.is_none();
                for m in self
                    .macros
                    .iter()
                    .filter(|m| m.script_id == rec.info.script_id)
                {
                    results.insert(m.macro_id.clone(), enabled);
                }
            }
            self.validation_cache.clone_from(&results);
            return results;
        }

        let shared_subs = Rc::new(RefCell::new(SubsState::from_shared_script(script)));
        let (lua_sel, lua_act) = shared_subs
            .borrow()
            .events_to_lua_selection(selected_events, active_event);

        for rec in &self.scripts {
            let script_macros: Vec<&AutomationMacroSpec> = self
                .macros
                .iter()
                .filter(|m| m.script_id == rec.info.script_id)
                .collect();
            if script_macros.is_empty() {
                continue;
            }
            if rec.info.load_error.is_some() {
                for m in script_macros {
                    results.insert(m.macro_id.clone(), false);
                }
                continue;
            }
            if !script_macros.iter().any(|m| m.has_validation) {
                for m in script_macros {
                    results.insert(m.macro_id.clone(), true);
                }
                continue;
            }

            let val_map = eval_script_validations_cached(
                self.host_id,
                &rec.info.script_id,
                &rec.source,
                &rec.info.filename,
                &rec.include_dirs,
                &self.policy,
                &shared_subs,
                &lua_sel,
                lua_act,
            );
            for (idx, m) in script_macros.iter().enumerate() {
                let same_name_ordinal = script_macros[..idx]
                    .iter()
                    .filter(|prev| prev.name == m.name)
                    .count();
                let enabled = resolve_named_callback(&val_map, &m.name, idx, same_name_ordinal)
                    .unwrap_or(false);
                results.insert(m.macro_id.clone(), enabled);
            }
        }
        self.validation_cache.clone_from(&results);
        results
    }

    /// Looks up cached validation status (defaults to `true` before validation runs).
    #[must_use]
    pub fn is_macro_enabled(&self, macro_id: &str) -> bool {
        self.validation_cache.get(macro_id).copied().unwrap_or(true)
    }

    fn create_macro_runtime(
        &self,
        include_dirs: &[PathBuf],
        ctx: MacroRunContext<'_>,
    ) -> Rc<RefCell<RuntimeState>> {
        Rc::new(RefCell::new(RuntimeState {
            logs: Vec::new(),
            log_bytes: 0,
            trace_level: self.policy.trace_level,
            cancelled: false,
            aborted: false,
            abort_reason: None,
            cancel_flag: ctx
                .cancel_flag
                .unwrap_or_else(|| Arc::new(AtomicBool::new(false))),
            progress_pct: 0.0,
            progress_task: None,
            progress_title: None,
            progress_sink: None,
            progress_wakeup: None,
            last_wakeup_pct_q4: -1,
            active_execution_ns: 0,
            active_slice_start: None,
            max_wall_time: self.policy.max_wall_time,
            instructions_executed: 0,
            max_instructions: self.policy.max_instructions,
            video: ctx.video.cloned(),
            paths: ctx.paths.unwrap_or_else(|| AutomationPathContext {
                data_dir: default_exe_automation_dir(),
                user_dir: default_user_automation_dir(),
                temp_dir: Some(std::env::temp_dir()),
                local_dir: default_user_automation_dir(),
                script_path: None,
                video_path: None,
                audio_path: None,
            }),
            allowed_include_dirs: include_dirs.to_vec(),
            loaded_includes: HashSet::new(),
            text_extents: ctx
                .text_extents
                .unwrap_or_else(|| Rc::new(FontTextExtents::new())),
            clipboard: Arc::clone(&self.clipboard),
            safe_sandbox: self.policy.safe_sandbox,
        }))
    }

    fn prepare_macro_launch(
        &self,
        macro_id: &str,
    ) -> Result<(&AutomationMacroSpec, &ScriptSourceRecord, usize, usize), AutomationError> {
        let macro_spec = self
            .macros
            .iter()
            .find(|m| m.macro_id == macro_id)
            .ok_or_else(|| AutomationError::MacroNotFound(macro_id.to_owned()))?;
        let script_rec = self
            .scripts
            .iter()
            .find(|s| s.info.script_id == macro_spec.script_id)
            .ok_or_else(|| AutomationError::MacroNotFound(macro_id.to_owned()))?;
        if let Some(ref err) = script_rec.info.load_error {
            return Err(AutomationError::InvalidScript(err.clone()));
        }
        let macro_local_idx = self
            .macros
            .iter()
            .filter(|m| m.script_id == script_rec.info.script_id)
            .position(|m| m.macro_id == macro_id)
            .ok_or_else(|| AutomationError::MacroNotFound(macro_id.to_owned()))?;
        let same_name_ordinal = self
            .macros
            .iter()
            .filter(|m| m.script_id == script_rec.info.script_id)
            .take(macro_local_idx)
            .filter(|m| m.name == macro_spec.name)
            .count();
        Ok((macro_spec, script_rec, macro_local_idx, same_name_ordinal))
    }

    /// Starts running a registered macro coroutine, returning either suspended dialog or final state.
    pub fn start_macro(
        &self,
        macro_id: &str,
        script: &ScriptFile,
        selected_events: &[usize],
        active_event: Option<usize>,
        ctx: MacroRunContext<'_>,
    ) -> Result<MacroSession, AutomationError> {
        let (macro_spec, script_rec, macro_local_idx, same_name_ordinal) =
            self.prepare_macro_launch(macro_id)?;
        let spec_owned = macro_spec.clone();
        let src_owned = script_rec.source.clone();
        let filename_owned = script_rec.info.filename.clone();
        let inc_owned = script_rec.include_dirs.clone();
        let runtime = self.create_macro_runtime(&inc_owned, ctx);
        build_macro_session_from_parts(
            spec_owned,
            macro_local_idx,
            same_name_ordinal,
            &src_owned,
            &filename_owned,
            &self.policy,
            runtime,
            script,
            selected_events,
            active_event,
        )
    }

    /// Starts a registered macro on a dedicated background worker thread that owns the `!Send`
    /// Lua VM and platform `TextExtents` implementation, never blocking the caller/UI thread.
    ///
    /// # Errors
    /// Returns [`AutomationError`] if `macro_id` is unknown, has load errors, or spawning fails.
    #[allow(clippy::too_many_arguments)]
    pub fn start_macro_background(
        &self,
        macro_id: &str,
        script: &ScriptFile,
        selected_events: &[usize],
        active_event: Option<usize>,
        video: Option<AutomationVideoContext>,
        paths: Option<AutomationPathContext>,
        cancel_flag: Option<Arc<AtomicBool>>,
        on_wakeup: Option<Arc<dyn Fn() + Send + Sync>>,
        extents_factory: Option<TextExtentsFactory>,
    ) -> Result<BackgroundMacroRunner, AutomationError> {
        let (macro_spec, script_rec, macro_local_idx, same_name_ordinal) =
            self.prepare_macro_launch(macro_id)?;
        let cancel = cancel_flag.unwrap_or_else(|| Arc::new(AtomicBool::new(false)));
        let progress = Arc::new(Mutex::new(MacroProgressSnapshot {
            title: Some(macro_spec.name.clone()),
            task: None,
            progress: None,
        }));
        let launch = PreparedMacroLaunch {
            macro_spec: macro_spec.clone(),
            macro_local_idx,
            same_name_ordinal,
            source: script_rec.source.clone(),
            filename: script_rec.info.filename.clone(),
            include_dirs: script_rec.include_dirs.clone(),
            policy: self.policy.clone(),
            clipboard: Arc::clone(&self.clipboard),
            script: script.clone(),
            selected_events: selected_events.to_vec(),
            active_event,
            video,
            paths,
            cancel_flag: Arc::clone(&cancel),
            progress_sink: Arc::clone(&progress),
            wakeup: on_wakeup,
            extents_factory,
        };
        let (event_tx, event_rx) = std::sync::mpsc::channel();
        let (cmd_tx, cmd_rx) = std::sync::mpsc::channel();
        let handle = std::thread::Builder::new()
            .name(format!("auto4-{}", macro_spec.name))
            .spawn(move || run_macro_worker(launch, &event_tx, &cmd_rx))
            .map_err(|source| AutomationError::Io {
                path: PathBuf::from("auto4-worker"),
                source,
            })?;
        Ok(BackgroundMacroRunner {
            cancel_flag: cancel,
            progress,
            event_rx,
            cmd_tx,
            join_handle: Mutex::new(Some(handle)),
        })
    }

    /// Runs a registered export filter synchronously over `script`.
    #[allow(clippy::needless_pass_by_value)]
    pub fn run_filter(
        &self,
        filter_id: &str,
        script: &ScriptFile,
        settings: Option<HashMap<String, crate::dialog::LuaDialogValue>>,
    ) -> Result<FilterOutcome, AutomationError> {
        self.run_filter_with_context(
            filter_id,
            script,
            settings.as_ref(),
            MacroRunContext::default(),
        )
    }

    /// Runs a registered export filter synchronously over `script` with caller-supplied
    /// video, font-extents, path, and cancellation context.
    #[allow(clippy::too_many_lines)]
    pub fn run_filter_with_context(
        &self,
        filter_id: &str,
        script: &ScriptFile,
        settings: Option<&HashMap<String, crate::dialog::LuaDialogValue>>,
        ctx: MacroRunContext<'_>,
    ) -> Result<FilterOutcome, AutomationError> {
        let filter_spec = self
            .filters
            .iter()
            .find(|f| f.filter_id == filter_id)
            .cloned()
            .ok_or_else(|| AutomationError::FilterNotFound(filter_id.to_owned()))?;
        let script_rec = self
            .scripts
            .iter()
            .find(|s| s.info.script_id == filter_spec.script_id)
            .ok_or_else(|| AutomationError::FilterNotFound(filter_id.to_owned()))?;
        if let Some(ref err) = script_rec.info.load_error {
            return Err(AutomationError::InvalidScript(err.clone()));
        }
        let local_idx = self
            .filters
            .iter()
            .filter(|f| f.script_id == script_rec.info.script_id)
            .position(|f| f.filter_id == filter_id)
            .ok_or_else(|| AutomationError::FilterNotFound(filter_id.to_owned()))?;
        let same_name_ordinal = self
            .filters
            .iter()
            .filter(|f| f.script_id == script_rec.info.script_id)
            .take(local_idx)
            .filter(|f| f.name == filter_spec.name)
            .count();

        let subs_state = Rc::new(RefCell::new(SubsState::from_script(script)));
        let runtime = self.create_macro_runtime(&script_rec.include_dirs, ctx);

        let (lua, aegisub_tbl) = configure_sandbox_vm(&self.policy, &runtime)?;
        let proc_fns: Rc<RefCell<Vec<(String, mlua::Function)>>> =
            Rc::new(RefCell::new(Vec::new()));
        let pf_c = Rc::clone(&proc_fns);
        aegisub_tbl.raw_set(
            "register_macro",
            lua.create_function(|_, _: mlua::Variadic<Value>| Ok(()))?,
        )?;
        aegisub_tbl.raw_set(
            "register_filter",
            lua.create_function(
                move |_,
                      (name, _desc, _prio, proc_fn, _panel): (
                    String,
                    Option<String>,
                    Option<i32>,
                    mlua::Function,
                    Option<Value>,
                )| {
                    pf_c.borrow_mut().push((name, proc_fn));
                    Ok(())
                },
            )?,
        )?;
        if self.policy.safe_sandbox && script_rec.source.as_bytes().starts_with(b"\x1b") {
            return Err(AutomationError::SandboxViolation(
                "binary bytecode chunk blocked in sandbox".to_owned(),
            ));
        }
        runtime.borrow_mut().begin_exec_slice();
        let load_res = lua
            .load(&script_rec.source)
            .set_name(&script_rec.info.filename)
            .set_mode(ChunkMode::Text)
            .exec();
        runtime.borrow_mut().pause_exec_slice();
        if let Err(err) = load_res {
            return Err(map_lua_exec_error(err, &runtime.borrow()));
        }
        let target_fn = resolve_named_callback(
            &proc_fns.borrow(),
            &filter_spec.name,
            local_idx,
            same_name_ordinal,
        )
        .ok_or_else(|| AutomationError::FilterNotFound(filter_id.to_owned()))?;
        let subs_ud = lua.create_userdata(SubsHandle::new(Rc::clone(&subs_state), false))?;
        let cfg_tbl = lua.create_table()?;
        if let Some(vals) = settings {
            for (k, v) in vals {
                cfg_tbl.raw_set(k.as_str(), v.to_lua(&lua)?)?;
            }
        }
        runtime.borrow_mut().begin_exec_slice();
        let call_res = target_fn.call::<()>((subs_ud, cfg_tbl));
        runtime.borrow_mut().pause_exec_slice();
        if let Err(err) = call_res {
            return Err(map_lua_exec_error(err, &runtime.borrow()));
        }
        if runtime.borrow().is_cancelled() {
            return Err(AutomationError::Cancelled);
        }

        drop(target_fn);
        drop(proc_fns);
        drop(aegisub_tbl);
        drop(lua);

        let logs = runtime.borrow().logs.clone();
        let out_script = Rc::try_unwrap(subs_state)
            .map_or_else(|rc| rc.borrow().clone(), RefCell::into_inner)
            .into_script();
        Ok(FilterOutcome {
            filter_name: filter_spec.name,
            script: out_script,
            logs,
        })
    }
}

fn resolve_named_callback<T: Clone>(
    entries: &[(String, T)],
    target_name: &str,
    local_idx: usize,
    same_name_ordinal: usize,
) -> Option<T> {
    if let Some((name, val)) = entries.get(local_idx)
        && name == target_name
    {
        return Some(val.clone());
    }
    entries
        .iter()
        .filter(|(name, _)| name == target_name)
        .nth(same_name_ordinal)
        .map(|(_, val)| val.clone())
}

type ValidationFnEntry = (String, Option<mlua::Function>);

fn build_validation_vm(
    source: &str,
    filename: &str,
    include_dirs: &[PathBuf],
    policy: &AutomationSandboxPolicy,
    source_hash: u64,
) -> Option<CachedValidationVm> {
    let runtime = Rc::new(RefCell::new(RuntimeState {
        logs: Vec::new(),
        log_bytes: 0,
        trace_level: policy.trace_level,
        cancelled: false,
        aborted: false,
        abort_reason: None,
        cancel_flag: Arc::new(AtomicBool::new(false)),
        progress_pct: 0.0,
        progress_task: None,
        progress_title: None,
        progress_sink: None,
        progress_wakeup: None,
        last_wakeup_pct_q4: -1,
        active_execution_ns: 0,
        active_slice_start: None,
        max_wall_time: policy.max_wall_time,
        instructions_executed: 0,
        max_instructions: policy.max_instructions,
        video: None,
        paths: AutomationPathContext::default(),
        allowed_include_dirs: include_dirs.to_vec(),
        loaded_includes: HashSet::new(),
        text_extents: Rc::new(FontTextExtents::new()),
        clipboard: Arc::new(Mutex::new(String::new())),
        safe_sandbox: policy.safe_sandbox,
    }));
    let (lua, aegisub_tbl) = configure_sandbox_vm(policy, &runtime).ok()?;
    let val_fns: Rc<RefCell<Vec<ValidationFnEntry>>> = Rc::new(RefCell::new(Vec::new()));
    let vf_c = Rc::clone(&val_fns);
    aegisub_tbl
        .raw_set(
            "register_macro",
            lua.create_function(
                move |_,
                      (name, _desc, _proc, val_fn, _act): (
                    String,
                    Option<String>,
                    Value,
                    Option<Value>,
                    Option<Value>,
                )| {
                    let f = match val_fn {
                        Some(Value::Function(func)) => Some(func),
                        _ => None,
                    };
                    vf_c.borrow_mut().push((name, f));
                    Ok(())
                },
            )
            .ok(),
        )
        .ok()?;
    let _ = aegisub_tbl.raw_set(
        "register_filter",
        lua.create_function(|_, _: mlua::Variadic<Value>| Ok(()))
            .ok(),
    );

    runtime.borrow_mut().begin_exec_slice();
    let load_res = lua
        .load(source)
        .set_name(filename)
        .set_mode(ChunkMode::Text)
        .exec();
    runtime.borrow_mut().pause_exec_slice();
    if load_res.is_err() {
        return None;
    }
    let fns = val_fns.borrow().clone();
    drop(val_fns);
    drop(aegisub_tbl);
    Some(CachedValidationVm {
        source_len: source.len(),
        source_hash,
        policy: policy.clone(),
        include_dirs: include_dirs.to_vec(),
        runtime,
        val_fns: fns,
        lua,
    })
}

#[allow(clippy::too_many_arguments)]
fn eval_script_validations_cached(
    host_id: u64,
    script_id: &str,
    source: &str,
    filename: &str,
    include_dirs: &[PathBuf],
    policy: &AutomationSandboxPolicy,
    shared_subs: &Rc<RefCell<SubsState>>,
    sel1: &[usize],
    act1: Option<usize>,
) -> Vec<(String, bool)> {
    if policy.safe_sandbox && source.as_bytes().starts_with(b"\x1b") {
        return Vec::new();
    }
    let source_len = source.len();
    let source_hash = fnv1a_64(source.as_bytes());
    let key = (host_id, script_id.to_owned());

    let mut cached = VALIDATION_VM_CACHE.with(|cache| {
        let mut map = cache.borrow_mut();
        if let Some(entry) = map.get(&key)
            && entry.source_len == source_len
            && entry.source_hash == source_hash
            && entry.policy == *policy
            && entry.include_dirs == include_dirs
        {
            return map.remove(&key);
        }
        map.remove(&key);
        None
    });

    if let Some(ref mut entry) = cached {
        let mut rt = entry.runtime.borrow_mut();
        rt.logs.clear();
        rt.log_bytes = 0;
        rt.cancelled = false;
        rt.aborted = false;
        rt.abort_reason = None;
        rt.active_execution_ns = 0;
        rt.active_slice_start = None;
        rt.instructions_executed = 0;
        rt.max_wall_time = policy.max_wall_time;
        rt.max_instructions = policy.max_instructions;
    } else {
        cached = build_validation_vm(source, filename, include_dirs, policy, source_hash);
    }

    let Some(entry) = cached else {
        return Vec::new();
    };

    let Ok(subs_ud) = entry
        .lua
        .create_userdata(SubsHandle::new(Rc::clone(shared_subs), true))
    else {
        return Vec::new();
    };
    let Ok(sel_tbl) = entry.lua.create_table_with_capacity(sel1.len(), 0) else {
        return Vec::new();
    };
    for (pos, &idx1) in sel1.iter().enumerate() {
        #[allow(clippy::cast_possible_wrap)]
        let _ = sel_tbl.raw_set(pos + 1, idx1 as i64);
    }
    #[allow(clippy::cast_possible_wrap)]
    let act_val = act1.map_or(Value::Nil, |a| Value::Integer(a as i64));

    let mut out = Vec::with_capacity(entry.val_fns.len());
    let mut keep_cached = true;
    for (name, opt_fn) in &entry.val_fns {
        let Some(f) = opt_fn else {
            out.push((name.clone(), true));
            continue;
        };
        entry.runtime.borrow_mut().begin_exec_slice();
        let call_res = f.call::<MultiValue>((subs_ud.clone(), sel_tbl.clone(), act_val.clone()));
        entry.runtime.borrow_mut().pause_exec_slice();
        let ok = if let Ok(mv) = call_res {
            mv.into_iter()
                .next()
                .is_some_and(|v| !matches!(v, Value::Boolean(false) | Value::Nil))
        } else {
            keep_cached = false;
            false
        };
        if entry.runtime.borrow().aborted || entry.runtime.borrow().is_cancelled() {
            keep_cached = false;
        }
        out.push((name.clone(), ok));
    }

    drop(subs_ud);
    drop(sel_tbl);
    if keep_cached {
        VALIDATION_VM_CACHE.with(|cache| {
            cache.borrow_mut().insert(key, entry);
        });
    }
    out
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn build_macro_session_from_parts(
    macro_spec: AutomationMacroSpec,
    macro_local_idx: usize,
    same_name_ordinal: usize,
    source: &str,
    filename: &str,
    policy: &AutomationSandboxPolicy,
    runtime: Rc<RefCell<RuntimeState>>,
    script: &ScriptFile,
    selected_events: &[usize],
    active_event: Option<usize>,
) -> Result<MacroSession, AutomationError> {
    let subs_state = Rc::new(RefCell::new(SubsState::from_script(script)));
    let (lua_sel, lua_act) = subs_state
        .borrow()
        .events_to_lua_selection(selected_events, active_event);

    let (lua, aegisub_tbl) = configure_sandbox_vm(policy, &runtime)?;
    let proc_fns: Rc<RefCell<Vec<(String, mlua::Function)>>> = Rc::new(RefCell::new(Vec::new()));
    let pf_c = Rc::clone(&proc_fns);
    aegisub_tbl.raw_set(
        "register_macro",
        lua.create_function(
            move |_,
                  (name, _desc, proc_fn, _val, _act): (
                String,
                Option<String>,
                mlua::Function,
                Option<Value>,
                Option<Value>,
            )| {
                pf_c.borrow_mut().push((name, proc_fn));
                Ok(())
            },
        )?,
    )?;
    aegisub_tbl.raw_set(
        "register_filter",
        lua.create_function(|_, _: mlua::Variadic<Value>| Ok(()))?,
    )?;

    if policy.safe_sandbox && source.as_bytes().starts_with(b"\x1b") {
        return Err(AutomationError::SandboxViolation(
            "binary bytecode chunk blocked in sandbox".to_owned(),
        ));
    }
    runtime.borrow_mut().begin_exec_slice();
    let load_res = lua
        .load(source)
        .set_name(filename)
        .set_mode(ChunkMode::Text)
        .exec();
    runtime.borrow_mut().pause_exec_slice();
    if let Err(err) = load_res {
        return Err(map_lua_exec_error(err, &runtime.borrow()));
    }

    let macro_id = macro_spec.macro_id.clone();
    let target_fn = resolve_named_callback(
        &proc_fns.borrow(),
        &macro_spec.name,
        macro_local_idx,
        same_name_ordinal,
    )
    .ok_or(AutomationError::MacroNotFound(macro_id))?;

    let subs_ud = lua.create_userdata(SubsHandle::new(Rc::clone(&subs_state), false))?;
    let sel_tbl = lua.create_table_with_capacity(lua_sel.len(), 0)?;
    for (pos, idx1) in lua_sel.into_iter().enumerate() {
        #[allow(clippy::cast_possible_wrap)]
        sel_tbl.raw_set(pos + 1, idx1 as i64)?;
    }
    #[allow(clippy::cast_possible_wrap)]
    let act_val = lua_act.map_or(Value::Nil, |a| Value::Integer(a as i64));
    let thread = lua.create_thread(target_fn)?;

    Ok(MacroSession {
        macro_info: macro_spec,
        thread,
        subs_state,
        runtime,
        pending_dialog: None,
        initial_subs_ud: Some(subs_ud),
        initial_sel_tbl: Some(sel_tbl),
        initial_act_val: Some(act_val),
        lua,
    })
}

fn send_bg_event(
    event_tx: &std::sync::mpsc::Sender<BackgroundMacroEvent>,
    wakeup: Option<&Arc<dyn Fn() + Send + Sync>>,
    ev: BackgroundMacroEvent,
) {
    let _ = event_tx.send(ev);
    if let Some(wake) = wakeup {
        wake();
    }
}

fn drive_macro_worker_loop(
    session: MacroSession,
    event_tx: &std::sync::mpsc::Sender<BackgroundMacroEvent>,
    cmd_rx: &std::sync::mpsc::Receiver<BackgroundMacroCmd>,
    wakeup: Option<&Arc<dyn Fn() + Send + Sync>>,
) {
    let mut step_res = session.step_initial();
    loop {
        match step_res {
            Ok((next_opt, MacroStep::ShowDialog(spec))) => {
                let Some(next) = next_opt else {
                    send_bg_event(
                        event_tx,
                        wakeup,
                        BackgroundMacroEvent::Cancelled { logs: Vec::new() },
                    );
                    break;
                };
                send_bg_event(event_tx, wakeup, BackgroundMacroEvent::ShowDialog(spec));
                match cmd_rx.recv() {
                    Ok(BackgroundMacroCmd::ResumeDialog(resp)) => {
                        step_res = next.resume_dialog(resp.as_ref());
                    }
                    Ok(BackgroundMacroCmd::Cancel) | Err(_) => {
                        let logs = next.runtime.borrow().logs.clone();
                        send_bg_event(event_tx, wakeup, BackgroundMacroEvent::Cancelled { logs });
                        break;
                    }
                }
            }
            Ok((_, MacroStep::Finished(outcome))) => {
                send_bg_event(event_tx, wakeup, BackgroundMacroEvent::Finished(outcome));
                break;
            }
            Ok((_, MacroStep::Cancelled { logs })) => {
                send_bg_event(event_tx, wakeup, BackgroundMacroEvent::Cancelled { logs });
                break;
            }
            Err(err) => {
                send_bg_event(
                    event_tx,
                    wakeup,
                    BackgroundMacroEvent::Error(err.to_string()),
                );
                break;
            }
        }
    }
}

fn run_macro_worker(
    launch: PreparedMacroLaunch,
    event_tx: &std::sync::mpsc::Sender<BackgroundMacroEvent>,
    cmd_rx: &std::sync::mpsc::Receiver<BackgroundMacroCmd>,
) {
    let text_extents = launch
        .extents_factory
        .and_then(|f| f())
        .unwrap_or_else(|| Rc::new(FontTextExtents::new()));
    let paths = launch.paths.unwrap_or_else(|| AutomationPathContext {
        data_dir: default_exe_automation_dir(),
        user_dir: default_user_automation_dir(),
        temp_dir: Some(std::env::temp_dir()),
        local_dir: default_user_automation_dir(),
        script_path: None,
        video_path: None,
        audio_path: None,
    });
    let wakeup = launch.wakeup;
    let runtime = Rc::new(RefCell::new(RuntimeState {
        logs: Vec::new(),
        log_bytes: 0,
        trace_level: launch.policy.trace_level,
        cancelled: false,
        aborted: false,
        abort_reason: None,
        cancel_flag: Arc::clone(&launch.cancel_flag),
        progress_pct: 0.0,
        progress_task: None,
        progress_title: None,
        progress_sink: Some(Arc::clone(&launch.progress_sink)),
        progress_wakeup: wakeup.clone(),
        last_wakeup_pct_q4: -1,
        active_execution_ns: 0,
        active_slice_start: None,
        max_wall_time: launch.policy.max_wall_time,
        instructions_executed: 0,
        max_instructions: launch.policy.max_instructions,
        video: launch.video,
        paths,
        allowed_include_dirs: launch.include_dirs,
        loaded_includes: HashSet::new(),
        text_extents,
        clipboard: launch.clipboard,
        safe_sandbox: launch.policy.safe_sandbox,
    }));
    match build_macro_session_from_parts(
        launch.macro_spec,
        launch.macro_local_idx,
        launch.same_name_ordinal,
        &launch.source,
        &launch.filename,
        &launch.policy,
        runtime,
        &launch.script,
        &launch.selected_events,
        launch.active_event,
    ) {
        Ok(session) => drive_macro_worker_loop(session, event_tx, cmd_rx, wakeup.as_ref()),
        Err(err) => send_bg_event(
            event_tx,
            wakeup.as_ref(),
            BackgroundMacroEvent::Error(err.to_string()),
        ),
    }
}
