//! Pure-Rust Aegisub Automation 4 `.lua` macro & export filter runtime for `hlouis-sub-edit`.
//!
//! Provides sandboxed Lua 5.1 / `LuaJIT` execution, 1-indexed `subs` proxy (`UserData`),
//! coroutine-yielding `aegisub.dialog.display` controls, Aegisub standard modules
//! (`karaskel.lua`, `utils.lua`, `unicode.lua`, `cleantags.lua`, `aegisub.re`,
//! `aegisub.clipboard`), and autoload directory discovery.

#![forbid(unsafe_code)]
#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

#[cfg(all(feature = "lua51", feature = "luajit"))]
compile_error!("Enable only one of `lua51` or `luajit`");

pub mod bundled;
pub mod dialog;
pub mod error;
pub mod host;
mod lua_pattern;
pub mod stdlib;
pub mod subs;

pub use dialog::{
    LuaControlClass, LuaDialogButton, LuaDialogControl, LuaDialogResult, LuaDialogSpec,
    LuaDialogValue, MacroLogEntry, MacroLogLevel, MacroOutcome, MacroStep, format_lua_color,
    parse_lua_alpha, parse_lua_color_rgba, strip_mnemonic_ampersand,
};
pub use error::AutomationError;
pub use host::{
    AutomationFilterSpec, AutomationHost, AutomationMacroSpec, AutomationPathContext,
    AutomationSandboxPolicy, AutomationScriptInfo, AutomationVideoContext, BackgroundMacroEvent,
    BackgroundMacroRunner, FilterOutcome, MacroProgressSnapshot, MacroRunContext, MacroSession,
    TextExtentsFactory, default_exe_automation_dir, default_user_automation_dir,
    reap_join_handle_nonblocking,
};
pub use stdlib::clean_ass_tags;
pub use subs::SubsState;
