//! Typed errors for Automation 4 Lua macro discovery, validation, and sandboxed execution.

use std::path::PathBuf;
use thiserror::Error;

/// Errors produced by Automation 4 script loading, subtitle bindings, dialogs, or Lua execution.
#[derive(Debug, Error)]
pub enum AutomationError {
    /// Failed reading an Automation script or include module from disk.
    #[error("I/O error at {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    /// Requested `.lua` script file does not exist or has an unexpected extension.
    #[error("Automation script not found: {0}")]
    ScriptNotFound(PathBuf),

    /// Requested macro or export filter ID does not exist.
    #[error("Automation macro not found: {0}")]
    MacroNotFound(String),

    /// Requested export filter ID does not exist.
    #[error("Automation export filter not found: {0}")]
    FilterNotFound(String),

    /// Script parsing or registration contract violation.
    #[error("Invalid Automation 4 script: {0}")]
    InvalidScript(String),

    /// Blocked sandbox escape attempt (e.g. path traversal in `include`/`require`).
    #[error("Sandbox policy violation: {0}")]
    SandboxViolation(String),

    /// Execution exceeded instruction budget, wall-clock timeout, or memory limit.
    #[error("Sandbox resource limit exceeded: {0}")]
    ResourceLimit(String),

    /// Script execution was cancelled by user or `aegisub.cancel()`.
    #[error("Macro execution cancelled")]
    Cancelled,

    /// Malformed `aegisub.dialog.display` control specification or button table.
    #[error("Invalid Automation 4 dialog specification: {0}")]
    InvalidDialogSpec(String),

    /// Invalid subtitle table operation (`subs[i]` / `subs.insert` / `subs.delete`).
    #[error("Subtitle collection error: {0}")]
    SubsError(String),

    /// Error propagated from Lua VM.
    #[error("Lua execution error: {0}")]
    Lua(#[from] mlua::Error),

    /// Error propagated from `ass-core`.
    #[error("ASS model error: {0}")]
    Ass(#[from] ass_core::AssError),
}
