//! Command registry, Fluent `en`/`vi` resources, default Aegisub 3.5.1 menus/toolbars, and
//! sub-100ns hotkey lookup engine.
//!
//! Mirrors Aegisub:
//! - `src/command/*.cpp` (`app.cpp`, `audio.cpp`, `edit.cpp`, `subtitle.cpp`, `time.cpp`,
//!   `tool.cpp`, `video.cpp`, `vis_tool.cpp`)
//! - `src/libresrc/default_menu.json` and `src/libresrc/default_hotkey.json`

#![forbid(unsafe_code)]
#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

use aegisub_config::HotkeySettings;
use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::OnceLock;

/// Embedded English Fluent resource (`locales/en.ftl`).
pub const EN_FTL: &str = include_str!("../locales/en.ftl");
/// Embedded Vietnamese Fluent resource (`locales/vi.ftl`).
pub const VI_FTL: &str = include_str!("../locales/vi.ftl");

/// Metadata for one registered command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CommandMeta {
    /// Canonical Aegisub command ID (e.g. `"subtitle/open"`, `"time/snap/scene"`).
    pub id: &'static str,
    /// Fluent message ID for display name.
    pub ftl_name: &'static str,
    /// Fluent message ID for status-bar help text.
    pub ftl_help: &'static str,
    /// Origin Aegisub source file reference.
    pub aegisub_source: &'static str,
}

/// All in-scope Aegisub 3.5.1 commands.
pub const COMMANDS: &[CommandMeta] = &[
    CommandMeta {
        id: "app/about",
        ftl_name: "cmd-app-about",
        ftl_help: "cmd-app-about-help",
        aegisub_source: "command/app.cpp",
    },
    CommandMeta {
        id: "app/display/audio_subs",
        ftl_name: "cmd-app-display-audio-subs",
        ftl_help: "cmd-app-display-audio-subs-help",
        aegisub_source: "command/app.cpp",
    },
    CommandMeta {
        id: "app/display/full",
        ftl_name: "cmd-app-display-full",
        ftl_help: "cmd-app-display-full-help",
        aegisub_source: "command/app.cpp",
    },
    CommandMeta {
        id: "app/display/standard",
        ftl_name: "cmd-app-display-standard",
        ftl_help: "cmd-app-display-standard-help",
        aegisub_source: "command/app.cpp",
    },
    CommandMeta {
        id: "app/display/subs",
        ftl_name: "cmd-app-display-subs",
        ftl_help: "cmd-app-display-subs-help",
        aegisub_source: "command/app.cpp",
    },
    CommandMeta {
        id: "app/exit",
        ftl_name: "cmd-app-exit",
        ftl_help: "cmd-app-exit-help",
        aegisub_source: "command/app.cpp",
    },
    CommandMeta {
        id: "app/language",
        ftl_name: "cmd-app-language",
        ftl_help: "cmd-app-language-help",
        aegisub_source: "command/app.cpp",
    },
    CommandMeta {
        id: "app/log",
        ftl_name: "cmd-app-log",
        ftl_help: "cmd-app-log-help",
        aegisub_source: "command/app.cpp",
    },
    CommandMeta {
        id: "app/new_window",
        ftl_name: "cmd-app-new-window",
        ftl_help: "cmd-app-new-window-help",
        aegisub_source: "command/app.cpp",
    },
    CommandMeta {
        id: "app/options",
        ftl_name: "cmd-app-options",
        ftl_help: "cmd-app-options-help",
        aegisub_source: "command/app.cpp",
    },
    CommandMeta {
        id: "app/toggle/global_hotkeys",
        ftl_name: "cmd-app-toggle-global-hotkeys",
        ftl_help: "cmd-app-toggle-global-hotkeys-help",
        aegisub_source: "command/app.cpp",
    },
    CommandMeta {
        id: "app/toggle/toolbar",
        ftl_name: "cmd-app-toggle-toolbar",
        ftl_help: "cmd-app-toggle-toolbar-help",
        aegisub_source: "command/app.cpp",
    },
    CommandMeta {
        id: "audio/close",
        ftl_name: "cmd-audio-close",
        ftl_help: "cmd-audio-close-help",
        aegisub_source: "command/audio.cpp",
    },
    CommandMeta {
        id: "audio/commit",
        ftl_name: "cmd-audio-commit",
        ftl_help: "cmd-audio-commit-help",
        aegisub_source: "command/audio.cpp",
    },
    CommandMeta {
        id: "audio/commit/default",
        ftl_name: "cmd-audio-commit-default",
        ftl_help: "cmd-audio-commit-default-help",
        aegisub_source: "command/audio.cpp",
    },
    CommandMeta {
        id: "audio/commit/next",
        ftl_name: "cmd-audio-commit-next",
        ftl_help: "cmd-audio-commit-next-help",
        aegisub_source: "command/audio.cpp",
    },
    CommandMeta {
        id: "audio/commit/stay",
        ftl_name: "cmd-audio-commit-stay",
        ftl_help: "cmd-audio-commit-stay-help",
        aegisub_source: "command/audio.cpp",
    },
    CommandMeta {
        id: "audio/go_to",
        ftl_name: "cmd-audio-go-to",
        ftl_help: "cmd-audio-go-to-help",
        aegisub_source: "command/audio.cpp",
    },
    CommandMeta {
        id: "audio/karaoke/toggle",
        ftl_name: "cmd-audio-karaoke-toggle",
        ftl_help: "cmd-audio-karaoke-toggle-help",
        aegisub_source: "command/audio.cpp",
    },
    CommandMeta {
        id: "audio/lead_in/add",
        ftl_name: "cmd-audio-lead-in-add",
        ftl_help: "cmd-audio-lead-in-add-help",
        aegisub_source: "command/audio.cpp",
    },
    CommandMeta {
        id: "audio/lead_out/add",
        ftl_name: "cmd-audio-lead-out-add",
        ftl_help: "cmd-audio-lead-out-add-help",
        aegisub_source: "command/audio.cpp",
    },
    CommandMeta {
        id: "audio/open",
        ftl_name: "cmd-audio-open",
        ftl_help: "cmd-audio-open-help",
        aegisub_source: "command/audio.cpp",
    },
    CommandMeta {
        id: "audio/open/blank",
        ftl_name: "cmd-audio-open-blank",
        ftl_help: "cmd-audio-open-blank-help",
        aegisub_source: "command/audio.cpp",
    },
    CommandMeta {
        id: "audio/open/noise",
        ftl_name: "cmd-audio-open-noise",
        ftl_help: "cmd-audio-open-noise-help",
        aegisub_source: "command/audio.cpp",
    },
    CommandMeta {
        id: "audio/open/video",
        ftl_name: "cmd-audio-open-video",
        ftl_help: "cmd-audio-open-video-help",
        aegisub_source: "command/audio.cpp",
    },
    CommandMeta {
        id: "audio/opt/auto_commit",
        ftl_name: "cmd-audio-opt-auto-commit",
        ftl_help: "cmd-audio-opt-auto-commit-help",
        aegisub_source: "command/audio.cpp",
    },
    CommandMeta {
        id: "audio/opt/auto_focus",
        ftl_name: "cmd-audio-opt-auto-focus",
        ftl_help: "cmd-audio-opt-auto-focus-help",
        aegisub_source: "command/audio.cpp",
    },
    CommandMeta {
        id: "audio/opt/auto_goto",
        ftl_name: "cmd-audio-opt-auto-goto",
        ftl_help: "cmd-audio-opt-auto-goto-help",
        aegisub_source: "command/audio.cpp",
    },
    CommandMeta {
        id: "audio/opt/next_line_commit",
        ftl_name: "cmd-audio-opt-next-line-commit",
        ftl_help: "cmd-audio-opt-next-line-commit-help",
        aegisub_source: "command/audio.cpp",
    },
    CommandMeta {
        id: "audio/opt/spectrum",
        ftl_name: "cmd-audio-opt-spectrum",
        ftl_help: "cmd-audio-opt-spectrum-help",
        aegisub_source: "command/audio.cpp",
    },
    CommandMeta {
        id: "audio/opt/vertical_link",
        ftl_name: "cmd-audio-opt-vertical-link",
        ftl_help: "cmd-audio-opt-vertical-link-help",
        aegisub_source: "command/audio.cpp",
    },
    CommandMeta {
        id: "audio/play/line",
        ftl_name: "cmd-audio-play-line",
        ftl_help: "cmd-audio-play-line-help",
        aegisub_source: "command/audio.cpp",
    },
    CommandMeta {
        id: "audio/play/selection",
        ftl_name: "cmd-audio-play-selection",
        ftl_help: "cmd-audio-play-selection-help",
        aegisub_source: "command/audio.cpp",
    },
    CommandMeta {
        id: "audio/play/selection/after",
        ftl_name: "cmd-audio-play-selection-after",
        ftl_help: "cmd-audio-play-selection-after-help",
        aegisub_source: "command/audio.cpp",
    },
    CommandMeta {
        id: "audio/play/selection/before",
        ftl_name: "cmd-audio-play-selection-before",
        ftl_help: "cmd-audio-play-selection-before-help",
        aegisub_source: "command/audio.cpp",
    },
    CommandMeta {
        id: "audio/play/selection/begin",
        ftl_name: "cmd-audio-play-selection-begin",
        ftl_help: "cmd-audio-play-selection-begin-help",
        aegisub_source: "command/audio.cpp",
    },
    CommandMeta {
        id: "audio/play/selection/end",
        ftl_name: "cmd-audio-play-selection-end",
        ftl_help: "cmd-audio-play-selection-end-help",
        aegisub_source: "command/audio.cpp",
    },
    CommandMeta {
        id: "audio/play/to_end",
        ftl_name: "cmd-audio-play-to-end",
        ftl_help: "cmd-audio-play-to-end-help",
        aegisub_source: "command/audio.cpp",
    },
    CommandMeta {
        id: "audio/play/toggle",
        ftl_name: "cmd-audio-play-toggle",
        ftl_help: "cmd-audio-play-toggle-help",
        aegisub_source: "command/audio.cpp",
    },
    CommandMeta {
        id: "audio/save/clip",
        ftl_name: "cmd-audio-save-clip",
        ftl_help: "cmd-audio-save-clip-help",
        aegisub_source: "command/audio.cpp",
    },
    CommandMeta {
        id: "audio/scroll/left",
        ftl_name: "cmd-audio-scroll-left",
        ftl_help: "cmd-audio-scroll-left-help",
        aegisub_source: "command/audio.cpp",
    },
    CommandMeta {
        id: "audio/scroll/right",
        ftl_name: "cmd-audio-scroll-right",
        ftl_help: "cmd-audio-scroll-right-help",
        aegisub_source: "command/audio.cpp",
    },
    CommandMeta {
        id: "audio/stop",
        ftl_name: "cmd-audio-stop",
        ftl_help: "cmd-audio-stop-help",
        aegisub_source: "command/audio.cpp",
    },
    CommandMeta {
        id: "audio/view/zoom/in",
        ftl_name: "cmd-audio-view-zoom-in",
        ftl_help: "cmd-audio-view-zoom-in-help",
        aegisub_source: "command/audio.cpp",
    },
    CommandMeta {
        id: "audio/view/zoom/out",
        ftl_name: "cmd-audio-view-zoom-out",
        ftl_help: "cmd-audio-view-zoom-out-help",
        aegisub_source: "command/audio.cpp",
    },
    CommandMeta {
        id: "edit/color/primary",
        ftl_name: "cmd-edit-color-primary",
        ftl_help: "cmd-edit-color-primary-help",
        aegisub_source: "command/edit.cpp",
    },
    CommandMeta {
        id: "edit/color/secondary",
        ftl_name: "cmd-edit-color-secondary",
        ftl_help: "cmd-edit-color-secondary-help",
        aegisub_source: "command/edit.cpp",
    },
    CommandMeta {
        id: "edit/color/outline",
        ftl_name: "cmd-edit-color-outline",
        ftl_help: "cmd-edit-color-outline-help",
        aegisub_source: "command/edit.cpp",
    },
    CommandMeta {
        id: "edit/color/shadow",
        ftl_name: "cmd-edit-color-shadow",
        ftl_help: "cmd-edit-color-shadow-help",
        aegisub_source: "command/edit.cpp",
    },
    CommandMeta {
        id: "edit/find_replace",
        ftl_name: "cmd-edit-find-replace",
        ftl_help: "cmd-edit-find-replace-help",
        aegisub_source: "command/edit.cpp",
    },
    CommandMeta {
        id: "edit/font",
        ftl_name: "cmd-edit-font",
        ftl_help: "cmd-edit-font-help",
        aegisub_source: "command/edit.cpp",
    },
    CommandMeta {
        id: "edit/line/copy",
        ftl_name: "cmd-edit-line-copy",
        ftl_help: "cmd-edit-line-copy-help",
        aegisub_source: "command/edit.cpp",
    },
    CommandMeta {
        id: "edit/line/cut",
        ftl_name: "cmd-edit-line-cut",
        ftl_help: "cmd-edit-line-cut-help",
        aegisub_source: "command/edit.cpp",
    },
    CommandMeta {
        id: "edit/line/delete",
        ftl_name: "cmd-edit-line-delete",
        ftl_help: "cmd-edit-line-delete-help",
        aegisub_source: "command/edit.cpp",
    },
    CommandMeta {
        id: "edit/line/duplicate",
        ftl_name: "cmd-edit-line-duplicate",
        ftl_help: "cmd-edit-line-duplicate-help",
        aegisub_source: "command/edit.cpp",
    },
    CommandMeta {
        id: "edit/line/duplicate/shift",
        ftl_name: "cmd-edit-line-duplicate-shift",
        ftl_help: "cmd-edit-line-duplicate-shift-help",
        aegisub_source: "command/edit.cpp",
    },
    CommandMeta {
        id: "edit/line/duplicate/shift_back",
        ftl_name: "cmd-edit-line-duplicate-shift-back",
        ftl_help: "cmd-edit-line-duplicate-shift-back-help",
        aegisub_source: "command/edit.cpp",
    },
    CommandMeta {
        id: "edit/line/join/as_karaoke",
        ftl_name: "cmd-edit-line-join-as-karaoke",
        ftl_help: "cmd-edit-line-join-as-karaoke-help",
        aegisub_source: "command/edit.cpp",
    },
    CommandMeta {
        id: "edit/line/join/concatenate",
        ftl_name: "cmd-edit-line-join-concatenate",
        ftl_help: "cmd-edit-line-join-concatenate-help",
        aegisub_source: "command/edit.cpp",
    },
    CommandMeta {
        id: "edit/line/join/keep_first",
        ftl_name: "cmd-edit-line-join-keep-first",
        ftl_help: "cmd-edit-line-join-keep-first-help",
        aegisub_source: "command/edit.cpp",
    },
    CommandMeta {
        id: "edit/line/paste",
        ftl_name: "cmd-edit-line-paste",
        ftl_help: "cmd-edit-line-paste-help",
        aegisub_source: "command/edit.cpp",
    },
    CommandMeta {
        id: "edit/line/paste/over",
        ftl_name: "cmd-edit-line-paste-over",
        ftl_help: "cmd-edit-line-paste-over-help",
        aegisub_source: "command/edit.cpp",
    },
    CommandMeta {
        id: "edit/line/recombine",
        ftl_name: "cmd-edit-line-recombine",
        ftl_help: "cmd-edit-line-recombine-help",
        aegisub_source: "command/edit.cpp",
    },
    CommandMeta {
        id: "edit/line/split/by_karaoke",
        ftl_name: "cmd-edit-line-split-by-karaoke",
        ftl_help: "cmd-edit-line-split-by-karaoke-help",
        aegisub_source: "command/edit.cpp",
    },
    CommandMeta {
        id: "edit/line/split/estimate",
        ftl_name: "cmd-edit-line-split-estimate",
        ftl_help: "cmd-edit-line-split-estimate-help",
        aegisub_source: "command/edit.cpp",
    },
    CommandMeta {
        id: "edit/line/split/preserve",
        ftl_name: "cmd-edit-line-split-preserve",
        ftl_help: "cmd-edit-line-split-preserve-help",
        aegisub_source: "command/edit.cpp",
    },
    CommandMeta {
        id: "edit/line/split/video",
        ftl_name: "cmd-edit-line-split-video",
        ftl_help: "cmd-edit-line-split-video-help",
        aegisub_source: "command/edit.cpp",
    },
    CommandMeta {
        id: "edit/redo",
        ftl_name: "cmd-edit-redo",
        ftl_help: "cmd-edit-redo-help",
        aegisub_source: "command/edit.cpp",
    },
    CommandMeta {
        id: "edit/revert",
        ftl_name: "cmd-edit-revert",
        ftl_help: "cmd-edit-revert-help",
        aegisub_source: "command/edit.cpp",
    },
    CommandMeta {
        id: "edit/style/bold",
        ftl_name: "cmd-edit-style-bold",
        ftl_help: "cmd-edit-style-bold-help",
        aegisub_source: "command/edit.cpp",
    },
    CommandMeta {
        id: "edit/style/italic",
        ftl_name: "cmd-edit-style-italic",
        ftl_help: "cmd-edit-style-italic-help",
        aegisub_source: "command/edit.cpp",
    },
    CommandMeta {
        id: "edit/style/strikeout",
        ftl_name: "cmd-edit-style-strikeout",
        ftl_help: "cmd-edit-style-strikeout-help",
        aegisub_source: "command/edit.cpp",
    },
    CommandMeta {
        id: "edit/style/underline",
        ftl_name: "cmd-edit-style-underline",
        ftl_help: "cmd-edit-style-underline-help",
        aegisub_source: "command/edit.cpp",
    },
    CommandMeta {
        id: "edit/undo",
        ftl_name: "cmd-edit-undo",
        ftl_help: "cmd-edit-undo-help",
        aegisub_source: "command/edit.cpp",
    },
    CommandMeta {
        id: "grid/line/next",
        ftl_name: "cmd-grid-line-next",
        ftl_help: "cmd-grid-line-next-help",
        aegisub_source: "command/grid.cpp",
    },
    CommandMeta {
        id: "grid/line/next/create",
        ftl_name: "cmd-grid-line-next-create",
        ftl_help: "cmd-grid-line-next-create-help",
        aegisub_source: "command/grid.cpp",
    },
    CommandMeta {
        id: "grid/line/prev",
        ftl_name: "cmd-grid-line-prev",
        ftl_help: "cmd-grid-line-prev-help",
        aegisub_source: "command/grid.cpp",
    },
    CommandMeta {
        id: "grid/move/down",
        ftl_name: "cmd-grid-move-down",
        ftl_help: "cmd-grid-move-down-help",
        aegisub_source: "command/grid.cpp",
    },
    CommandMeta {
        id: "grid/move/up",
        ftl_name: "cmd-grid-move-up",
        ftl_help: "cmd-grid-move-up-help",
        aegisub_source: "command/grid.cpp",
    },
    CommandMeta {
        id: "grid/sort/actor",
        ftl_name: "cmd-grid-sort-actor",
        ftl_help: "cmd-grid-sort-actor-help",
        aegisub_source: "command/grid.cpp",
    },
    CommandMeta {
        id: "grid/sort/effect",
        ftl_name: "cmd-grid-sort-effect",
        ftl_help: "cmd-grid-sort-effect-help",
        aegisub_source: "command/grid.cpp",
    },
    CommandMeta {
        id: "grid/sort/end",
        ftl_name: "cmd-grid-sort-end",
        ftl_help: "cmd-grid-sort-end-help",
        aegisub_source: "command/grid.cpp",
    },
    CommandMeta {
        id: "grid/sort/layer",
        ftl_name: "cmd-grid-sort-layer",
        ftl_help: "cmd-grid-sort-layer-help",
        aegisub_source: "command/grid.cpp",
    },
    CommandMeta {
        id: "grid/sort/start",
        ftl_name: "cmd-grid-sort-start",
        ftl_help: "cmd-grid-sort-start-help",
        aegisub_source: "command/grid.cpp",
    },
    CommandMeta {
        id: "grid/sort/style",
        ftl_name: "cmd-grid-sort-style",
        ftl_help: "cmd-grid-sort-style-help",
        aegisub_source: "command/grid.cpp",
    },
    CommandMeta {
        id: "grid/sort/text",
        ftl_name: "cmd-grid-sort-text",
        ftl_help: "cmd-grid-sort-text-help",
        aegisub_source: "command/grid.cpp",
    },
    CommandMeta {
        id: "grid/swap",
        ftl_name: "cmd-grid-swap",
        ftl_help: "cmd-grid-swap-help",
        aegisub_source: "command/grid.cpp",
    },
    CommandMeta {
        id: "grid/tag_cycle_hiding",
        ftl_name: "cmd-grid-tag-cycle-hiding",
        ftl_help: "cmd-grid-tag-cycle-hiding-help",
        aegisub_source: "command/grid.cpp",
    },
    CommandMeta {
        id: "grid/tags/hide",
        ftl_name: "cmd-grid-tags-hide",
        ftl_help: "cmd-grid-tags-hide-help",
        aegisub_source: "command/grid.cpp",
    },
    CommandMeta {
        id: "grid/tags/show",
        ftl_name: "cmd-grid-tags-show",
        ftl_help: "cmd-grid-tags-show-help",
        aegisub_source: "command/grid.cpp",
    },
    CommandMeta {
        id: "grid/tags/simplify",
        ftl_name: "cmd-grid-tags-simplify",
        ftl_help: "cmd-grid-tags-simplify-help",
        aegisub_source: "command/grid.cpp",
    },
    CommandMeta {
        id: "keyframe/close",
        ftl_name: "cmd-keyframe-close",
        ftl_help: "cmd-keyframe-close-help",
        aegisub_source: "command/keyframe.cpp",
    },
    CommandMeta {
        id: "keyframe/open",
        ftl_name: "cmd-keyframe-open",
        ftl_help: "cmd-keyframe-open-help",
        aegisub_source: "command/keyframe.cpp",
    },
    CommandMeta {
        id: "keyframe/save",
        ftl_name: "cmd-keyframe-save",
        ftl_help: "cmd-keyframe-save-help",
        aegisub_source: "command/keyframe.cpp",
    },
    CommandMeta {
        id: "subtitle/find",
        ftl_name: "cmd-subtitle-find",
        ftl_help: "cmd-subtitle-find-help",
        aegisub_source: "command/subtitle.cpp",
    },
    CommandMeta {
        id: "subtitle/find/next",
        ftl_name: "cmd-subtitle-find-next",
        ftl_help: "cmd-subtitle-find-next-help",
        aegisub_source: "command/subtitle.cpp",
    },
    CommandMeta {
        id: "subtitle/insert/after",
        ftl_name: "cmd-subtitle-insert-after",
        ftl_help: "cmd-subtitle-insert-after-help",
        aegisub_source: "command/subtitle.cpp",
    },
    CommandMeta {
        id: "subtitle/insert/after/videotime",
        ftl_name: "cmd-subtitle-insert-after-videotime",
        ftl_help: "cmd-subtitle-insert-after-videotime-help",
        aegisub_source: "command/subtitle.cpp",
    },
    CommandMeta {
        id: "subtitle/insert/before",
        ftl_name: "cmd-subtitle-insert-before",
        ftl_help: "cmd-subtitle-insert-before-help",
        aegisub_source: "command/subtitle.cpp",
    },
    CommandMeta {
        id: "subtitle/insert/before/videotime",
        ftl_name: "cmd-subtitle-insert-before-videotime",
        ftl_help: "cmd-subtitle-insert-before-videotime-help",
        aegisub_source: "command/subtitle.cpp",
    },
    CommandMeta {
        id: "subtitle/new",
        ftl_name: "cmd-subtitle-new",
        ftl_help: "cmd-subtitle-new-help",
        aegisub_source: "command/subtitle.cpp",
    },
    CommandMeta {
        id: "subtitle/open",
        ftl_name: "cmd-subtitle-open",
        ftl_help: "cmd-subtitle-open-help",
        aegisub_source: "command/subtitle.cpp",
    },
    CommandMeta {
        id: "subtitle/open/charset",
        ftl_name: "cmd-subtitle-open-charset",
        ftl_help: "cmd-subtitle-open-charset-help",
        aegisub_source: "command/subtitle.cpp",
    },
    CommandMeta {
        id: "subtitle/open/video",
        ftl_name: "cmd-subtitle-open-video",
        ftl_help: "cmd-subtitle-open-video-help",
        aegisub_source: "command/subtitle.cpp",
    },
    CommandMeta {
        id: "subtitle/properties",
        ftl_name: "cmd-subtitle-properties",
        ftl_help: "cmd-subtitle-properties-help",
        aegisub_source: "command/subtitle.cpp",
    },
    CommandMeta {
        id: "subtitle/save",
        ftl_name: "cmd-subtitle-save",
        ftl_help: "cmd-subtitle-save-help",
        aegisub_source: "command/subtitle.cpp",
    },
    CommandMeta {
        id: "subtitle/save/as",
        ftl_name: "cmd-subtitle-save-as",
        ftl_help: "cmd-subtitle-save-as-help",
        aegisub_source: "command/subtitle.cpp",
    },
    CommandMeta {
        id: "subtitle/select/all",
        ftl_name: "cmd-subtitle-select-all",
        ftl_help: "cmd-subtitle-select-all-help",
        aegisub_source: "command/subtitle.cpp",
    },
    CommandMeta {
        id: "subtitle/select/visible",
        ftl_name: "cmd-subtitle-select-visible",
        ftl_help: "cmd-subtitle-select-visible-help",
        aegisub_source: "command/subtitle.cpp",
    },
    CommandMeta {
        id: "time/add/lead_in",
        ftl_name: "cmd-time-add-lead-in",
        ftl_help: "cmd-time-add-lead-in-help",
        aegisub_source: "command/time.cpp",
    },
    CommandMeta {
        id: "time/add/lead_out",
        ftl_name: "cmd-time-add-lead-out",
        ftl_help: "cmd-time-add-lead-out-help",
        aegisub_source: "command/time.cpp",
    },
    CommandMeta {
        id: "time/continuous/end",
        ftl_name: "cmd-time-continuous-end",
        ftl_help: "cmd-time-continuous-end-help",
        aegisub_source: "command/time.cpp",
    },
    CommandMeta {
        id: "time/continuous/start",
        ftl_name: "cmd-time-continuous-start",
        ftl_help: "cmd-time-continuous-start-help",
        aegisub_source: "command/time.cpp",
    },
    CommandMeta {
        id: "time/frame/current",
        ftl_name: "cmd-time-frame-current",
        ftl_help: "cmd-time-frame-current-help",
        aegisub_source: "command/time.cpp",
    },
    CommandMeta {
        id: "time/length/decrease",
        ftl_name: "cmd-time-length-decrease",
        ftl_help: "cmd-time-length-decrease-help",
        aegisub_source: "command/time.cpp",
    },
    CommandMeta {
        id: "time/length/decrease/shift",
        ftl_name: "cmd-time-length-decrease-shift",
        ftl_help: "cmd-time-length-decrease-shift-help",
        aegisub_source: "command/time.cpp",
    },
    CommandMeta {
        id: "time/length/increase",
        ftl_name: "cmd-time-length-increase",
        ftl_help: "cmd-time-length-increase-help",
        aegisub_source: "command/time.cpp",
    },
    CommandMeta {
        id: "time/length/increase/shift",
        ftl_name: "cmd-time-length-increase-shift",
        ftl_help: "cmd-time-length-increase-shift-help",
        aegisub_source: "command/time.cpp",
    },
    CommandMeta {
        id: "time/next",
        ftl_name: "cmd-time-next",
        ftl_help: "cmd-time-next-help",
        aegisub_source: "command/time.cpp",
    },
    CommandMeta {
        id: "time/prev",
        ftl_name: "cmd-time-prev",
        ftl_help: "cmd-time-prev-help",
        aegisub_source: "command/time.cpp",
    },
    CommandMeta {
        id: "time/shift",
        ftl_name: "cmd-time-shift",
        ftl_help: "cmd-time-shift-help",
        aegisub_source: "command/time.cpp",
    },
    CommandMeta {
        id: "time/snap/end_video",
        ftl_name: "cmd-time-snap-end-video",
        ftl_help: "cmd-time-snap-end-video-help",
        aegisub_source: "command/time.cpp",
    },
    CommandMeta {
        id: "time/snap/scene",
        ftl_name: "cmd-time-snap-scene",
        ftl_help: "cmd-time-snap-scene-help",
        aegisub_source: "command/time.cpp",
    },
    CommandMeta {
        id: "time/snap/start_video",
        ftl_name: "cmd-time-snap-start-video",
        ftl_help: "cmd-time-snap-start-video-help",
        aegisub_source: "command/time.cpp",
    },
    CommandMeta {
        id: "timecode/close",
        ftl_name: "cmd-timecode-close",
        ftl_help: "cmd-timecode-close-help",
        aegisub_source: "command/timecode.cpp",
    },
    CommandMeta {
        id: "timecode/open",
        ftl_name: "cmd-timecode-open",
        ftl_help: "cmd-timecode-open-help",
        aegisub_source: "command/timecode.cpp",
    },
    CommandMeta {
        id: "timecode/save",
        ftl_name: "cmd-timecode-save",
        ftl_help: "cmd-timecode-save-help",
        aegisub_source: "command/timecode.cpp",
    },
    CommandMeta {
        id: "tool/fonts_collector",
        ftl_name: "cmd-tool-fonts-collector",
        ftl_help: "cmd-tool-fonts-collector-help",
        aegisub_source: "command/tool.cpp",
    },
    CommandMeta {
        id: "tool/line/select",
        ftl_name: "cmd-tool-line-select",
        ftl_help: "cmd-tool-line-select-help",
        aegisub_source: "command/tool.cpp",
    },
    CommandMeta {
        id: "tool/resample",
        ftl_name: "cmd-tool-resample",
        ftl_help: "cmd-tool-resample-help",
        aegisub_source: "command/tool.cpp",
    },
    CommandMeta {
        id: "tool/styles_manager",
        ftl_name: "cmd-tool-styles-manager",
        ftl_help: "cmd-tool-styles-manager-help",
        aegisub_source: "command/tool.cpp",
    },
    CommandMeta {
        id: "tool/timing_processor",
        ftl_name: "cmd-tool-timing-processor",
        ftl_help: "cmd-tool-timing-processor-help",
        aegisub_source: "command/tool.cpp",
    },
    CommandMeta {
        id: "video/close",
        ftl_name: "cmd-video-close",
        ftl_help: "cmd-video-close-help",
        aegisub_source: "command/video.cpp",
    },
    CommandMeta {
        id: "video/detach",
        ftl_name: "cmd-video-detach",
        ftl_help: "cmd-video-detach-help",
        aegisub_source: "command/video.cpp",
    },
    CommandMeta {
        id: "video/focus_seek",
        ftl_name: "cmd-video-focus-seek",
        ftl_help: "cmd-video-focus-seek-help",
        aegisub_source: "command/video.cpp",
    },
    CommandMeta {
        id: "video/frame/copy",
        ftl_name: "cmd-video-frame-copy",
        ftl_help: "cmd-video-frame-copy-help",
        aegisub_source: "command/video.cpp",
    },
    CommandMeta {
        id: "video/frame/copy/raw",
        ftl_name: "cmd-video-frame-copy-raw",
        ftl_help: "cmd-video-frame-copy-raw-help",
        aegisub_source: "command/video.cpp",
    },
    CommandMeta {
        id: "video/frame/next",
        ftl_name: "cmd-video-frame-next",
        ftl_help: "cmd-video-frame-next-help",
        aegisub_source: "command/video.cpp",
    },
    CommandMeta {
        id: "video/frame/next/boundary",
        ftl_name: "cmd-video-frame-next-boundary",
        ftl_help: "cmd-video-frame-next-boundary-help",
        aegisub_source: "command/video.cpp",
    },
    CommandMeta {
        id: "video/frame/next/keyframe",
        ftl_name: "cmd-video-frame-next-keyframe",
        ftl_help: "cmd-video-frame-next-keyframe-help",
        aegisub_source: "command/video.cpp",
    },
    CommandMeta {
        id: "video/frame/next/large",
        ftl_name: "cmd-video-frame-next-large",
        ftl_help: "cmd-video-frame-next-large-help",
        aegisub_source: "command/video.cpp",
    },
    CommandMeta {
        id: "video/frame/prev",
        ftl_name: "cmd-video-frame-prev",
        ftl_help: "cmd-video-frame-prev-help",
        aegisub_source: "command/video.cpp",
    },
    CommandMeta {
        id: "video/frame/prev/boundary",
        ftl_name: "cmd-video-frame-prev-boundary",
        ftl_help: "cmd-video-frame-prev-boundary-help",
        aegisub_source: "command/video.cpp",
    },
    CommandMeta {
        id: "video/frame/prev/keyframe",
        ftl_name: "cmd-video-frame-prev-keyframe",
        ftl_help: "cmd-video-frame-prev-keyframe-help",
        aegisub_source: "command/video.cpp",
    },
    CommandMeta {
        id: "video/frame/prev/large",
        ftl_name: "cmd-video-frame-prev-large",
        ftl_help: "cmd-video-frame-prev-large-help",
        aegisub_source: "command/video.cpp",
    },
    CommandMeta {
        id: "video/frame/save",
        ftl_name: "cmd-video-frame-save",
        ftl_help: "cmd-video-frame-save-help",
        aegisub_source: "command/video.cpp",
    },
    CommandMeta {
        id: "video/frame/save/raw",
        ftl_name: "cmd-video-frame-save-raw",
        ftl_help: "cmd-video-frame-save-raw-help",
        aegisub_source: "command/video.cpp",
    },
    CommandMeta {
        id: "video/jump",
        ftl_name: "cmd-video-jump",
        ftl_help: "cmd-video-jump-help",
        aegisub_source: "command/video.cpp",
    },
    CommandMeta {
        id: "video/jump/end",
        ftl_name: "cmd-video-jump-end",
        ftl_help: "cmd-video-jump-end-help",
        aegisub_source: "command/video.cpp",
    },
    CommandMeta {
        id: "video/jump/start",
        ftl_name: "cmd-video-jump-start",
        ftl_help: "cmd-video-jump-start-help",
        aegisub_source: "command/video.cpp",
    },
    CommandMeta {
        id: "video/open",
        ftl_name: "cmd-video-open",
        ftl_help: "cmd-video-open-help",
        aegisub_source: "command/video.cpp",
    },
    CommandMeta {
        id: "video/open/dummy",
        ftl_name: "cmd-video-open-dummy",
        ftl_help: "cmd-video-open-dummy-help",
        aegisub_source: "command/video.cpp",
    },
    CommandMeta {
        id: "video/opt/ar/custom",
        ftl_name: "cmd-video-opt-ar-custom",
        ftl_help: "cmd-video-opt-ar-custom-help",
        aegisub_source: "command/video.cpp",
    },
    CommandMeta {
        id: "video/opt/ar/default",
        ftl_name: "cmd-video-opt-ar-default",
        ftl_help: "cmd-video-opt-ar-default-help",
        aegisub_source: "command/video.cpp",
    },
    CommandMeta {
        id: "video/opt/ar/full",
        ftl_name: "cmd-video-opt-ar-full",
        ftl_help: "cmd-video-opt-ar-full-help",
        aegisub_source: "command/video.cpp",
    },
    CommandMeta {
        id: "video/opt/ar/wide",
        ftl_name: "cmd-video-opt-ar-wide",
        ftl_help: "cmd-video-opt-ar-wide-help",
        aegisub_source: "command/video.cpp",
    },
    CommandMeta {
        id: "video/opt/autoscroll",
        ftl_name: "cmd-video-opt-autoscroll",
        ftl_help: "cmd-video-opt-autoscroll-help",
        aegisub_source: "command/video.cpp",
    },
    CommandMeta {
        id: "video/play",
        ftl_name: "cmd-video-play",
        ftl_help: "cmd-video-play-help",
        aegisub_source: "command/video.cpp",
    },
    CommandMeta {
        id: "video/play/line",
        ftl_name: "cmd-video-play-line",
        ftl_help: "cmd-video-play-line-help",
        aegisub_source: "command/video.cpp",
    },
    CommandMeta {
        id: "video/show_overscan",
        ftl_name: "cmd-video-show-overscan",
        ftl_help: "cmd-video-show-overscan-help",
        aegisub_source: "command/video.cpp",
    },
    CommandMeta {
        id: "video/zoom/100",
        ftl_name: "cmd-video-zoom-100",
        ftl_help: "cmd-video-zoom-100-help",
        aegisub_source: "command/video.cpp",
    },
    CommandMeta {
        id: "video/zoom/200",
        ftl_name: "cmd-video-zoom-200",
        ftl_help: "cmd-video-zoom-200-help",
        aegisub_source: "command/video.cpp",
    },
    CommandMeta {
        id: "video/zoom/50",
        ftl_name: "cmd-video-zoom-50",
        ftl_help: "cmd-video-zoom-50-help",
        aegisub_source: "command/video.cpp",
    },
    CommandMeta {
        id: "video/zoom/in",
        ftl_name: "cmd-video-zoom-in",
        ftl_help: "cmd-video-zoom-in-help",
        aegisub_source: "command/video.cpp",
    },
    CommandMeta {
        id: "video/zoom/out",
        ftl_name: "cmd-video-zoom-out",
        ftl_help: "cmd-video-zoom-out-help",
        aegisub_source: "command/video.cpp",
    },
    CommandMeta {
        id: "tool/visual/clip",
        ftl_name: "cmd-tool-visual-clip",
        ftl_help: "cmd-tool-visual-clip-help",
        aegisub_source: "command/vis_tool.cpp",
    },
    CommandMeta {
        id: "tool/visual/cross",
        ftl_name: "cmd-tool-visual-cross",
        ftl_help: "cmd-tool-visual-cross-help",
        aegisub_source: "command/vis_tool.cpp",
    },
    CommandMeta {
        id: "tool/visual/drag",
        ftl_name: "cmd-tool-visual-drag",
        ftl_help: "cmd-tool-visual-drag-help",
        aegisub_source: "command/vis_tool.cpp",
    },
    CommandMeta {
        id: "tool/visual/rotatexy",
        ftl_name: "cmd-tool-visual-rotatexy",
        ftl_help: "cmd-tool-visual-rotatexy-help",
        aegisub_source: "command/vis_tool.cpp",
    },
    CommandMeta {
        id: "tool/visual/rotatez",
        ftl_name: "cmd-tool-visual-rotatez",
        ftl_help: "cmd-tool-visual-rotatez-help",
        aegisub_source: "command/vis_tool.cpp",
    },
    CommandMeta {
        id: "tool/visual/scale",
        ftl_name: "cmd-tool-visual-scale",
        ftl_help: "cmd-tool-visual-scale-help",
        aegisub_source: "command/vis_tool.cpp",
    },
    CommandMeta {
        id: "tool/visual/vector_clip",
        ftl_name: "cmd-tool-visual-vector-clip",
        ftl_help: "cmd-tool-visual-vector-clip-help",
        aegisub_source: "command/vis_tool.cpp",
    },
    CommandMeta {
        id: "tool/visual/perspective",
        ftl_name: "cmd-tool-visual-perspective",
        ftl_help: "cmd-tool-visual-perspective-help",
        aegisub_source: "visual_tool_perspective.cpp",
    },
    CommandMeta {
        id: "tool/visual/vector_clip/drag",
        ftl_name: "cmd-tool-visual-vclip-drag",
        ftl_help: "cmd-tool-visual-vclip-drag-help",
        aegisub_source: "visual_tool_vector_clip.cpp",
    },
    CommandMeta {
        id: "tool/visual/vector_clip/line",
        ftl_name: "cmd-tool-visual-vclip-line",
        ftl_help: "cmd-tool-visual-vclip-line-help",
        aegisub_source: "visual_tool_vector_clip.cpp",
    },
    CommandMeta {
        id: "tool/visual/vector_clip/bezier",
        ftl_name: "cmd-tool-visual-vclip-bezier",
        ftl_help: "cmd-tool-visual-vclip-bezier-help",
        aegisub_source: "visual_tool_vector_clip.cpp",
    },
    CommandMeta {
        id: "tool/visual/vector_clip/convert",
        ftl_name: "cmd-tool-visual-vclip-convert",
        ftl_help: "cmd-tool-visual-vclip-convert-help",
        aegisub_source: "visual_tool_vector_clip.cpp",
    },
    CommandMeta {
        id: "tool/visual/vector_clip/insert",
        ftl_name: "cmd-tool-visual-vclip-insert",
        ftl_help: "cmd-tool-visual-vclip-insert-help",
        aegisub_source: "visual_tool_vector_clip.cpp",
    },
    CommandMeta {
        id: "tool/visual/vector_clip/delete",
        ftl_name: "cmd-tool-visual-vclip-delete",
        ftl_help: "cmd-tool-visual-vclip-delete-help",
        aegisub_source: "visual_tool_vector_clip.cpp",
    },
    CommandMeta {
        id: "tool/visual/vector_clip/freehand",
        ftl_name: "cmd-tool-visual-vclip-freehand",
        ftl_help: "cmd-tool-visual-vclip-freehand-help",
        aegisub_source: "visual_tool_vector_clip.cpp",
    },
    CommandMeta {
        id: "tool/visual/vector_clip/freehand_smooth",
        ftl_name: "cmd-tool-visual-vclip-freehand-smooth",
        ftl_help: "cmd-tool-visual-vclip-freehand-smooth-help",
        aegisub_source: "visual_tool_vector_clip.cpp",
    },
    CommandMeta {
        id: "grid/fold/create",
        ftl_name: "cmd-grid-fold-create",
        ftl_help: "cmd-grid-fold-create-help",
        aegisub_source: "folding_controller.cpp",
    },
    CommandMeta {
        id: "grid/fold/toggle",
        ftl_name: "cmd-grid-fold-toggle",
        ftl_help: "cmd-grid-fold-toggle-help",
        aegisub_source: "folding_controller.cpp",
    },
    CommandMeta {
        id: "grid/fold/remove",
        ftl_name: "cmd-grid-fold-remove",
        ftl_help: "cmd-grid-fold-remove-help",
        aegisub_source: "folding_controller.cpp",
    },
    CommandMeta {
        id: "grid/fold/expand_all",
        ftl_name: "cmd-grid-fold-expand-all",
        ftl_help: "cmd-grid-fold-expand-all-help",
        aegisub_source: "folding_controller.cpp",
    },
    CommandMeta {
        id: "grid/fold/collapse_all",
        ftl_name: "cmd-grid-fold-collapse-all",
        ftl_help: "cmd-grid-fold-collapse-all-help",
        aegisub_source: "folding_controller.cpp",
    },
    CommandMeta {
        id: "grid/filter/toggle",
        ftl_name: "cmd-grid-filter-toggle",
        ftl_help: "cmd-grid-filter-toggle-help",
        aegisub_source: "hlouis/grid_filter",
    },
    CommandMeta {
        id: "hlouis/select_by_style",
        ftl_name: "cmd-hlouis-select-by-style",
        ftl_help: "cmd-hlouis-select-by-style-help",
        aegisub_source: "hlouis-tools",
    },
    CommandMeta {
        id: "hlouis/select_by_style_dialog",
        ftl_name: "cmd-hlouis-select-by-style-dialog",
        ftl_help: "cmd-hlouis-select-by-style-dialog-help",
        aegisub_source: "hlouis-tools",
    },
    CommandMeta {
        id: "hlouis/clean_whitespace",
        ftl_name: "cmd-hlouis-clean-whitespace",
        ftl_help: "cmd-hlouis-clean-whitespace-help",
        aegisub_source: "hlouis-tools",
    },
    CommandMeta {
        id: "timing/jump_to_next_speech",
        ftl_name: "cmd-timing-jump-to-next-speech",
        ftl_help: "cmd-timing-jump-to-next-speech-help",
        aegisub_source: "hlouis/quick_timing",
    },
];

/// Menu item entry (either a command ID or a separator).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MenuItem {
    Command(&'static str),
    Separator,
}

/// Top-level menu group (matches Aegisub `default_menu.json`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MenuGroup {
    pub title: &'static str,
    pub items: Vec<MenuItem>,
}

/// Toolbar group of command IDs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolbarGroup {
    pub name: &'static str,
    pub commands: Vec<&'static str>,
}

/// Hotkey dispatch context (mirrors Aegisub `hotkey::Context`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum HotkeyContext {
    Always = 0,
    Default = 1,
    MainFrame = 2,
    SubtitleGrid = 3,
    SubtitleEditBox = 4,
    Audio = 5,
    Video = 6,
    Timing = 7,
    Karaoke = 8,
    StylingAssistant = 9,
}

impl HotkeyContext {
    /// Parses Aegisub `hotkey.json` context names.
    #[must_use]
    pub fn from_aegisub_name(name: &str) -> Option<Self> {
        match name {
            "Always" => Some(Self::Always),
            "Default" => Some(Self::Default),
            "Main Frame" => Some(Self::MainFrame),
            "Subtitle Grid" => Some(Self::SubtitleGrid),
            "Subtitle Edit Box" => Some(Self::SubtitleEditBox),
            "Audio" => Some(Self::Audio),
            "Video" => Some(Self::Video),
            "Timing" => Some(Self::Timing),
            "Karaoke" => Some(Self::Karaoke),
            "Styling Assistant" => Some(Self::StylingAssistant),
            _ => None,
        }
    }

    /// Returns the canonical Aegisub context name.
    #[must_use]
    pub const fn as_aegisub_name(self) -> &'static str {
        match self {
            Self::Always => "Always",
            Self::Default => "Default",
            Self::MainFrame => "Main Frame",
            Self::SubtitleGrid => "Subtitle Grid",
            Self::SubtitleEditBox => "Subtitle Edit Box",
            Self::Audio => "Audio",
            Self::Video => "Video",
            Self::Timing => "Timing",
            Self::Karaoke => "Karaoke",
            Self::StylingAssistant => "Styling Assistant",
        }
    }
}

/// Compact key chord packed into a single `u32` (`(mods << 16) | key_code`) for O(1) lookup.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct KeyChord(u32);

impl KeyChord {
    /// Modifier bitflags.
    pub const CTRL: u8 = 1 << 0;
    pub const SHIFT: u8 = 1 << 1;
    pub const ALT: u8 = 1 << 2;

    /// Constructs a compact [`KeyChord`] from modifier bitmask and raw key code (const).
    #[must_use]
    const fn from_code(mods: u8, code: u16) -> Self {
        let clean_mods = mods & (Self::CTRL | Self::SHIFT | Self::ALT);
        Self(((clean_mods as u32) << 16) | (code as u32))
    }

    /// Constructs a compact [`KeyChord`] from modifier bitmask and canonical key name.
    #[must_use]
    pub fn from_parts(mods: u8, key_name: &str) -> Option<Self> {
        let code = encode_key_name(key_name)?;
        Some(Self::from_code(mods, code))
    }

    /// Parses Aegisub modifier strings (`"Ctrl"`, `"Shift"`, `"Alt"`) + key name.
    #[must_use]
    pub fn from_aegisub(modifiers: &[String], key_name: &str) -> Option<Self> {
        let mut mask = 0u8;
        for m in modifiers {
            match m.to_ascii_lowercase().as_str() {
                "ctrl" | "control" => mask |= Self::CTRL,
                "shift" => mask |= Self::SHIFT,
                "alt" => mask |= Self::ALT,
                _ => return None,
            }
        }
        Self::from_parts(mask, key_name)
    }

    /// Formats the chord for English UI display (e.g. `Ctrl+Shift+Numpad 5`).
    #[must_use]
    pub fn display_en(self) -> String {
        self.format_display(false)
    }

    /// Formats the chord for Vietnamese UI display (e.g. `Ctrl+Shift+Phím số 5`).
    #[must_use]
    pub fn display_vi(self) -> String {
        self.format_display(true)
    }

    fn format_display(self, vietnamese: bool) -> String {
        let mods = ((self.0 >> 16) & 0xFF) as u8;
        let code = (self.0 & 0xFFFF) as u16;
        let mut out = String::new();
        if mods & Self::CTRL != 0 {
            out.push_str("Ctrl+");
        }
        if mods & Self::ALT != 0 {
            out.push_str("Alt+");
        }
        if mods & Self::SHIFT != 0 {
            out.push_str("Shift+");
        }
        out.push_str(&decode_key_name(code, vietnamese));
        out
    }
}

fn encode_key_name(name: &str) -> Option<u16> {
    let b = name.as_bytes();
    if b.len() == 1 {
        if !b[0].is_ascii_graphic() {
            return None;
        }
        return Some(u16::from(b[0].to_ascii_uppercase()));
    }
    match name.to_ascii_lowercase().as_str() {
        "space" => Some(256),
        "return" | "enter" => Some(257),
        "escape" | "esc" => Some(258),
        "tab" => Some(259),
        "backspace" | "back" => Some(260),
        "delete" => Some(261),
        "insert" => Some(262),
        "home" => Some(263),
        "end" => Some(264),
        "pageup" | "page_up" | "page up" => Some(265),
        "pagedown" | "page_down" | "page down" => Some(266),
        "left" => Some(267),
        "right" => Some(268),
        "up" => Some(269),
        "down" => Some(270),
        "f1" => Some(281),
        "f2" => Some(282),
        "f3" => Some(283),
        "f4" => Some(284),
        "f5" => Some(285),
        "f6" => Some(286),
        "f7" => Some(287),
        "f8" => Some(288),
        "f9" => Some(289),
        "f10" => Some(290),
        "f11" => Some(291),
        "f12" => Some(292),
        "kp_0" | "numpad0" => Some(300),
        "kp_1" | "numpad1" => Some(301),
        "kp_2" | "numpad2" => Some(302),
        "kp_3" | "numpad3" => Some(303),
        "kp_4" | "numpad4" => Some(304),
        "kp_5" | "numpad5" => Some(305),
        "kp_6" | "numpad6" => Some(306),
        "kp_7" | "numpad7" => Some(307),
        "kp_8" | "numpad8" => Some(308),
        "kp_9" | "numpad9" => Some(309),
        "kp_enter" | "numpadenter" => Some(310),
        "kp_add" | "numpadadd" => Some(311),
        "kp_subtract" | "numpadsubtract" => Some(312),
        "kp_multiply" | "numpadmultiply" => Some(313),
        "kp_divide" | "numpaddivide" => Some(314),
        "kp_decimal" | "numpaddecimal" => Some(315),
        _ => None,
    }
}

fn decode_key_name(code: u16, vietnamese: bool) -> String {
    if (32..127).contains(&code)
        && let Ok(b) = u8::try_from(code)
    {
        return char::from(b).to_string();
    }
    match code {
        256 => (if vietnamese { "Phím cách" } else { "Space" }).to_owned(),
        257 => "Enter".to_owned(),
        258 => "Esc".to_owned(),
        259 => "Tab".to_owned(),
        260 => "Backspace".to_owned(),
        261 => "Delete".to_owned(),
        262 => "Insert".to_owned(),
        263 => "Home".to_owned(),
        264 => "End".to_owned(),
        265 => "PageUp".to_owned(),
        266 => "PageDown".to_owned(),
        267 => (if vietnamese { "Trái" } else { "Left" }).to_owned(),
        268 => (if vietnamese { "Phải" } else { "Right" }).to_owned(),
        269 => (if vietnamese { "Lên" } else { "Up" }).to_owned(),
        270 => (if vietnamese { "Xuống" } else { "Down" }).to_owned(),
        281..=292 => format!("F{}", code - 280),
        300..=309 => {
            if vietnamese {
                format!("Phím số {}", code - 300)
            } else {
                format!("Numpad {}", code - 300)
            }
        }
        310 => (if vietnamese {
            "Phím số Enter"
        } else {
            "Numpad Enter"
        })
        .to_owned(),
        311 => (if vietnamese {
            "Phím số +"
        } else {
            "Numpad +"
        })
        .to_owned(),
        312 => (if vietnamese {
            "Phím số -"
        } else {
            "Numpad -"
        })
        .to_owned(),
        313 => (if vietnamese {
            "Phím số *"
        } else {
            "Numpad *"
        })
        .to_owned(),
        314 => (if vietnamese {
            "Phím số /"
        } else {
            "Numpad /"
        })
        .to_owned(),
        315 => (if vietnamese {
            "Phím số ."
        } else {
            "Numpad ."
        })
        .to_owned(),
        _ => format!("Key({code})"),
    }
}

/// Detected duplicate chord binding within the same context.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HotkeyConflict {
    pub context: HotkeyContext,
    pub chord: KeyChord,
    pub commands: Vec<String>,
}

type BindingTables = [HashMap<KeyChord, Cow<'static, str>>; 10];

static COMMANDS_BY_ID: OnceLock<HashMap<&'static str, &'static CommandMeta>> = OnceLock::new();
static DEFAULT_EFFECTIVE: OnceLock<[HashMap<KeyChord, &'static str>; 10]> = OnceLock::new();

#[inline]
fn commands_by_id() -> &'static HashMap<&'static str, &'static CommandMeta> {
    COMMANDS_BY_ID.get_or_init(|| {
        let mut by_id = HashMap::with_capacity(COMMANDS.len());
        for meta in COMMANDS {
            by_id.insert(meta.id, meta);
        }
        by_id
    })
}

#[inline]
fn default_effective(
    bindings: &[HashMap<KeyChord, Cow<'static, str>>; 10],
) -> &'static [HashMap<KeyChord, &'static str>; 10] {
    DEFAULT_EFFECTIVE.get_or_init(|| {
        let always_idx = HotkeyContext::Always as usize;
        let default_idx = HotkeyContext::Default as usize;
        std::array::from_fn(|ctx_idx| {
            let mut map = HashMap::new();
            if ctx_idx != always_idx {
                for (&k, v) in &bindings[default_idx] {
                    if let Cow::Borrowed(s) = *v {
                        map.insert(k, s);
                    }
                }
                if ctx_idx != default_idx {
                    for (&k, v) in &bindings[ctx_idx] {
                        if let Cow::Borrowed(s) = *v {
                            map.insert(k, s);
                        }
                    }
                }
            }
            for (&k, v) in &bindings[always_idx] {
                if let Cow::Borrowed(s) = *v {
                    map.insert(k, s);
                }
            }
            map
        })
    })
}

/// Command registry + fast hotkey dispatch engine.
#[derive(Debug, Clone)]
pub struct CommandRegistry {
    /// Flat per-context lookup tables (`10` contexts) indexed by `KeyChord` for sub-50ns dispatch.
    bindings: BindingTables,
    /// Custom effective tables (`Always -> context -> Default`), allocated only after `bind`/`unbind`.
    /// When `None`, `lookup` reads the shared process-wide `DEFAULT_EFFECTIVE` table with zero alloc.
    custom_effective: Option<Box<BindingTables>>,
    /// Tracks multi-bound chords for conflict reporting.
    conflicts: Vec<HotkeyConflict>,
}

impl CommandRegistry {
    /// Builds the default Aegisub 3.5.1 command registry and default hotkey table.
    #[must_use]
    pub fn new_default() -> Self {
        // Pre-size only the contexts that have default bindings; leave empty contexts unallocated.
        const CAPACITIES: [usize; 10] = [
            8,  // Always (6)
            24, // Default (17)
            0,  // MainFrame (0)
            20, // SubtitleGrid (14)
            8,  // SubtitleEditBox (4)
            20, // Audio (16)
            8,  // Video (5)
            0,  // Timing (0)
            0,  // Karaoke (0)
            0,  // StylingAssistant (0)
        ];
        let mut reg = Self {
            bindings: std::array::from_fn(|i| {
                let cap = CAPACITIES[i];
                if cap == 0 {
                    HashMap::new()
                } else {
                    HashMap::with_capacity(cap)
                }
            }),
            custom_effective: None,
            conflicts: Vec::new(),
        };
        reg.load_default_hotkeys();
        let _ = commands_by_id();
        let _ = default_effective(&reg.bindings);
        reg
    }

    /// Looks up command metadata by Aegisub ID.
    #[inline]
    #[must_use]
    pub fn get(&self, id: &str) -> Option<&'static CommandMeta> {
        commands_by_id().get(id).copied()
    }

    /// Registers a hotkey binding in `context`, recording a conflict if the chord was already
    /// mapped to a different command in that same context.
    pub fn bind(&mut self, context: HotkeyContext, chord: KeyChord, command_id: &str) {
        let table = &mut self.bindings[context as usize];
        if let Some(prev) = table.get(&chord)
            && prev.as_ref() != command_id
        {
            if let Some(existing) = self
                .conflicts
                .iter_mut()
                .find(|c| c.context == context && c.chord == chord)
            {
                if !existing.commands.iter().any(|c| c == command_id) {
                    existing.commands.push(command_id.to_owned());
                }
            } else {
                self.conflicts.push(HotkeyConflict {
                    context,
                    chord,
                    commands: vec![prev.as_ref().to_owned(), command_id.to_owned()],
                });
            }
        }
        table.insert(chord, Cow::Owned(command_id.to_owned()));
        self.sync_custom_effective_chord(chord);
    }

    /// Applies user hotkey overrides imported by `aegisub-config`.
    pub fn apply_aegisub_hotkeys(&mut self, hotkeys: &HotkeySettings) {
        let _ = self.apply_aegisub_hotkeys_counted(hotkeys);
    }

    fn apply_aegisub_hotkeys_counted(&mut self, hotkeys: &HotkeySettings) -> usize {
        let mut applied = 0usize;
        for (ctx_name, entries) in &hotkeys.by_context {
            let Some(ctx) = HotkeyContext::from_aegisub_name(ctx_name) else {
                continue;
            };
            for entry in entries {
                for combo in &entry.combos {
                    if let Some(chord) = KeyChord::from_aegisub(&combo.modifiers, &combo.key) {
                        self.bind(ctx, chord, &entry.aegisub_name);
                        applied += 1;
                    }
                }
            }
        }
        applied
    }

    /// Looks up the command ID bound to `chord` strictly in `context` (no fallback).
    #[inline]
    #[must_use]
    pub fn lookup_in_context(&self, context: HotkeyContext, chord: KeyChord) -> Option<&str> {
        self.bindings[context as usize].get(&chord).map(Cow::as_ref)
    }

    /// Looks up the command ID bound to `chord` following Aegisub 3.5.1 `hotkey::Hotkey::Scan`
    /// precedence: `Always` -> active `context` -> `Default`. Zero heap allocations, < 50 ns.
    #[inline]
    #[must_use]
    pub fn lookup(&self, context: HotkeyContext, chord: KeyChord) -> Option<&str> {
        if let Some(ref custom) = self.custom_effective {
            custom[context as usize].get(&chord).map(Cow::as_ref)
        } else {
            default_effective(&self.bindings)[context as usize]
                .get(&chord)
                .copied()
        }
    }

    /// Removes the binding for `chord` in `context` (if any).
    pub fn unbind(&mut self, context: HotkeyContext, chord: KeyChord) -> bool {
        self.conflicts
            .retain(|c| !(c.context == context && c.chord == chord));
        let removed = self.bindings[context as usize].remove(&chord).is_some();
        if removed {
            self.sync_custom_effective_chord(chord);
        }
        removed
    }

    /// Clears all custom bindings and restores the default Aegisub hotkey table.
    pub fn reset_to_defaults(&mut self) {
        for table in &mut self.bindings {
            table.clear();
        }
        self.custom_effective = None;
        self.conflicts.clear();
        self.load_default_hotkeys();
    }

    fn sync_custom_effective_chord(&mut self, chord: KeyChord) {
        let custom = self.custom_effective.get_or_insert_with(|| {
            let always_idx = HotkeyContext::Always as usize;
            let default_idx = HotkeyContext::Default as usize;
            Box::new(std::array::from_fn(|ctx_idx| {
                let mut map = HashMap::new();
                if ctx_idx != always_idx {
                    for (&k, v) in &self.bindings[default_idx] {
                        map.insert(k, v.clone());
                    }
                    if ctx_idx != default_idx {
                        for (&k, v) in &self.bindings[ctx_idx] {
                            map.insert(k, v.clone());
                        }
                    }
                }
                for (&k, v) in &self.bindings[always_idx] {
                    map.insert(k, v.clone());
                }
                map
            }))
        });
        let always = self.bindings[HotkeyContext::Always as usize]
            .get(&chord)
            .cloned();
        let default = self.bindings[HotkeyContext::Default as usize]
            .get(&chord)
            .cloned();
        for (ctx_idx, table) in custom.iter_mut().enumerate() {
            let resolved = if ctx_idx == HotkeyContext::Always as usize {
                always.clone()
            } else if let Some(ref a) = always {
                Some(a.clone())
            } else if let Some(c) = self.bindings[ctx_idx].get(&chord) {
                Some(c.clone())
            } else {
                default.clone()
            };
            if let Some(cmd) = resolved {
                table.insert(chord, cmd);
            } else {
                table.remove(&chord);
            }
        }
    }

    /// Returns all `(KeyChord, command_id)` bindings registered in `context`.
    #[must_use]
    pub fn bindings_for_context(&self, context: HotkeyContext) -> Vec<(KeyChord, String)> {
        self.bindings[context as usize]
            .iter()
            .map(|(k, v)| (*k, v.as_ref().to_owned()))
            .collect()
    }

    /// Returns all detected hotkey conflicts.
    #[must_use]
    pub fn conflicts(&self) -> &[HotkeyConflict] {
        &self.conflicts
    }

    /// Imports an Aegisub 3.5.1 `hotkey.json` payload (including Medusa numpad bindings)
    /// directly into this registry, returning the number of applied bindings.
    ///
    /// # Errors
    /// Propagates [`aegisub_config::ConfigImportError`] on invalid JSON.
    pub fn import_aegisub_hotkey_json(
        &mut self,
        hotkey_json: &str,
    ) -> Result<usize, aegisub_config::ConfigImportError> {
        let parsed = aegisub_config::import_hotkey_json(hotkey_json)?;
        Ok(self.apply_aegisub_hotkeys_counted(&parsed))
    }

    /// Exports all active bindings to a deterministic JSON string grouped by Aegisub context.
    #[must_use]
    pub fn export_hotkeys_json(&self) -> String {
        use std::collections::BTreeMap;
        use std::fmt::Write as _;

        let mut grouped: BTreeMap<&'static str, Vec<(String, &str)>> = BTreeMap::new();
        let ctx_names = [
            "Always",
            "Default",
            "Main Frame",
            "Subtitle Grid",
            "Subtitle Edit Box",
            "Audio",
            "Video",
            "Timing",
            "Karaoke",
            "Styling Assistant",
        ];
        for (idx, map) in self.bindings.iter().enumerate() {
            if map.is_empty() {
                continue;
            }
            let ctx_name = ctx_names[idx];
            let entry = grouped.entry(ctx_name).or_default();
            for (&chord, cmd) in map {
                entry.push((chord.display_en(), cmd.as_ref()));
            }
        }
        let mut out = String::from("{\n");
        for (ci, (ctx_name, mut entries)) in grouped.into_iter().enumerate() {
            entries.sort_by(|a, b| a.0.cmp(&b.0));
            if ci > 0 {
                out.push_str(",\n");
            }
            let _ = writeln!(out, "  \"{}\": {{", escape_json_str(ctx_name));
            for (ei, (chord_str, cmd)) in entries.iter().enumerate() {
                let comma = if ei + 1 < entries.len() { "," } else { "" };
                let _ = writeln!(
                    out,
                    "    \"{}\": \"{}\"{comma}",
                    escape_json_str(chord_str),
                    escape_json_str(cmd)
                );
            }
            out.push_str("  }");
        }
        out.push_str("\n}\n");
        out
    }
}

fn escape_json_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let _ = std::fmt::Write::write_fmt(&mut out, format_args!("\\u{:04x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out
}

impl CommandRegistry {
    #[allow(clippy::too_many_lines)]
    fn load_default_hotkeys(&mut self) {
        const KEY_SPACE: u16 = 256;
        const KEY_RETURN: u16 = 257;
        const KEY_DELETE: u16 = 261;
        const KEY_LEFT: u16 = 267;
        const KEY_RIGHT: u16 = 268;
        const KEY_UP: u16 = 269;
        const KEY_DOWN: u16 = 270;
        const KEY_F3: u16 = 283;
        const DEFAULTS: &[(HotkeyContext, KeyChord, &str)] = &[
            (
                HotkeyContext::Always,
                KeyChord::from_code(KeyChord::CTRL, b'N' as u16),
                "subtitle/new",
            ),
            (
                HotkeyContext::Always,
                KeyChord::from_code(KeyChord::CTRL, b'O' as u16),
                "subtitle/open",
            ),
            (
                HotkeyContext::Always,
                KeyChord::from_code(KeyChord::CTRL, b'S' as u16),
                "subtitle/save",
            ),
            (
                HotkeyContext::Always,
                KeyChord::from_code(KeyChord::CTRL | KeyChord::SHIFT, b'S' as u16),
                "subtitle/save/as",
            ),
            (
                HotkeyContext::Always,
                KeyChord::from_code(KeyChord::CTRL, b'Q' as u16),
                "app/exit",
            ),
            (
                HotkeyContext::Default,
                KeyChord::from_code(KeyChord::CTRL, b'Z' as u16),
                "edit/undo",
            ),
            (
                HotkeyContext::Default,
                KeyChord::from_code(KeyChord::CTRL, b'Y' as u16),
                "edit/redo",
            ),
            (
                HotkeyContext::Default,
                KeyChord::from_code(KeyChord::CTRL, b'H' as u16),
                "edit/find_replace",
            ),
            (
                HotkeyContext::Default,
                KeyChord::from_code(KeyChord::CTRL, b'I' as u16),
                "time/shift",
            ),
            (
                HotkeyContext::Default,
                KeyChord::from_code(KeyChord::CTRL, KEY_SPACE),
                "video/focus_seek",
            ),
            (
                HotkeyContext::SubtitleGrid,
                KeyChord::from_code(KeyChord::CTRL, b'C' as u16),
                "edit/line/copy",
            ),
            (
                HotkeyContext::SubtitleGrid,
                KeyChord::from_code(KeyChord::CTRL, b'X' as u16),
                "edit/line/cut",
            ),
            (
                HotkeyContext::SubtitleGrid,
                KeyChord::from_code(KeyChord::CTRL, b'V' as u16),
                "edit/line/paste",
            ),
            (
                HotkeyContext::SubtitleGrid,
                KeyChord::from_code(KeyChord::CTRL | KeyChord::SHIFT, b'V' as u16),
                "edit/line/paste/over",
            ),
            (
                HotkeyContext::SubtitleGrid,
                KeyChord::from_code(KeyChord::CTRL, KEY_DELETE),
                "edit/line/delete",
            ),
            (
                HotkeyContext::SubtitleGrid,
                KeyChord::from_code(0, KEY_DELETE),
                "edit/line/delete",
            ),
            (
                HotkeyContext::SubtitleGrid,
                KeyChord::from_code(KeyChord::CTRL, b'A' as u16),
                "subtitle/select/all",
            ),
            (
                HotkeyContext::Always,
                KeyChord::from_code(KeyChord::CTRL, b'F' as u16),
                "edit/find_replace",
            ),
            (
                HotkeyContext::Default,
                KeyChord::from_code(KeyChord::CTRL | KeyChord::SHIFT, b'Z' as u16),
                "edit/redo",
            ),
            (
                HotkeyContext::Default,
                KeyChord::from_code(KeyChord::CTRL, b'G' as u16),
                "video/jump",
            ),
            (
                HotkeyContext::SubtitleGrid,
                KeyChord::from_code(KeyChord::CTRL, b'D' as u16),
                "edit/line/duplicate",
            ),
            (
                HotkeyContext::Audio,
                KeyChord::from_code(0, b'S' as u16),
                "audio/play/selection",
            ),
            (
                HotkeyContext::Audio,
                KeyChord::from_code(0, KEY_SPACE),
                "audio/play/selection",
            ),
            (
                HotkeyContext::Audio,
                KeyChord::from_code(0, b'G' as u16),
                "audio/commit",
            ),
            (
                HotkeyContext::Audio,
                KeyChord::from_code(0, KEY_RETURN),
                "audio/commit",
            ),
            (
                HotkeyContext::Audio,
                KeyChord::from_code(0, b'A' as u16),
                "audio/go_to",
            ),
            (
                HotkeyContext::Video,
                KeyChord::from_code(0, KEY_SPACE),
                "video/play",
            ),
            (
                HotkeyContext::Video,
                KeyChord::from_code(0, KEY_RIGHT),
                "video/frame/next",
            ),
            (
                HotkeyContext::Video,
                KeyChord::from_code(0, KEY_LEFT),
                "video/frame/prev",
            ),
            (
                HotkeyContext::Video,
                KeyChord::from_code(KeyChord::SHIFT, KEY_RIGHT),
                "video/frame/next/keyframe",
            ),
            (
                HotkeyContext::Video,
                KeyChord::from_code(KeyChord::SHIFT, KEY_LEFT),
                "video/frame/prev/keyframe",
            ),
            (
                HotkeyContext::Default,
                KeyChord::from_code(KeyChord::CTRL, b'F' as u16),
                "subtitle/find",
            ),
            (
                HotkeyContext::Default,
                KeyChord::from_code(0, KEY_F3),
                "subtitle/find/next",
            ),
            (
                HotkeyContext::Default,
                KeyChord::from_code(KeyChord::CTRL, b'A' as u16),
                "subtitle/select/all",
            ),
            (
                HotkeyContext::Default,
                KeyChord::from_code(KeyChord::CTRL, b'G' as u16),
                "video/jump",
            ),
            (
                HotkeyContext::Default,
                KeyChord::from_code(KeyChord::CTRL, b'P' as u16),
                "video/play",
            ),
            (
                HotkeyContext::Default,
                KeyChord::from_code(KeyChord::CTRL, b'1' as u16),
                "video/jump/start",
            ),
            (
                HotkeyContext::Default,
                KeyChord::from_code(KeyChord::CTRL, b'2' as u16),
                "video/jump/end",
            ),
            (
                HotkeyContext::Default,
                KeyChord::from_code(KeyChord::CTRL, b'3' as u16),
                "time/snap/start_video",
            ),
            (
                HotkeyContext::Default,
                KeyChord::from_code(KeyChord::CTRL, b'4' as u16),
                "time/snap/end_video",
            ),
            (
                HotkeyContext::Default,
                KeyChord::from_code(KeyChord::CTRL | KeyChord::SHIFT, b'S' as u16),
                "subtitle/save/as",
            ),
            (
                HotkeyContext::SubtitleGrid,
                KeyChord::from_code(KeyChord::ALT, KEY_UP),
                "grid/move/up",
            ),
            (
                HotkeyContext::SubtitleGrid,
                KeyChord::from_code(KeyChord::ALT, KEY_DOWN),
                "grid/move/down",
            ),
            (
                HotkeyContext::SubtitleGrid,
                KeyChord::from_code(KeyChord::CTRL, b'K' as u16),
                "time/snap/scene",
            ),
            (
                HotkeyContext::Audio,
                KeyChord::from_code(0, b'Q' as u16),
                "audio/play/selection/before",
            ),
            (
                HotkeyContext::Audio,
                KeyChord::from_code(0, b'W' as u16),
                "audio/play/selection/after",
            ),
            (
                HotkeyContext::Audio,
                KeyChord::from_code(0, b'E' as u16),
                "audio/play/selection/begin",
            ),
            (
                HotkeyContext::Audio,
                KeyChord::from_code(0, b'D' as u16),
                "audio/play/selection/end",
            ),
            (
                HotkeyContext::Audio,
                KeyChord::from_code(0, b'R' as u16),
                "audio/play/line",
            ),
            (
                HotkeyContext::Audio,
                KeyChord::from_code(0, b'T' as u16),
                "audio/play/to_end",
            ),
            (
                HotkeyContext::Audio,
                KeyChord::from_code(0, b'Z' as u16),
                "time/prev",
            ),
            (
                HotkeyContext::Audio,
                KeyChord::from_code(0, b'X' as u16),
                "time/next",
            ),
            (
                HotkeyContext::Audio,
                KeyChord::from_code(0, b'C' as u16),
                "audio/lead_in/add",
            ),
            (
                HotkeyContext::Audio,
                KeyChord::from_code(0, b'V' as u16),
                "audio/lead_out/add",
            ),
            (
                HotkeyContext::Audio,
                KeyChord::from_code(0, b'H' as u16),
                "audio/stop",
            ),
            (
                HotkeyContext::SubtitleEditBox,
                KeyChord::from_code(KeyChord::CTRL, b'B' as u16),
                "edit/style/bold",
            ),
            (
                HotkeyContext::SubtitleEditBox,
                KeyChord::from_code(KeyChord::CTRL, b'I' as u16),
                "edit/style/italic",
            ),
            (
                HotkeyContext::SubtitleEditBox,
                KeyChord::from_code(KeyChord::CTRL, b'U' as u16),
                "edit/style/underline",
            ),
            (
                HotkeyContext::SubtitleEditBox,
                KeyChord::from_code(KeyChord::CTRL | KeyChord::SHIFT, b'K' as u16),
                "edit/line/split/by_karaoke",
            ),
            (
                HotkeyContext::SubtitleGrid,
                KeyChord::from_code(KeyChord::CTRL | KeyChord::ALT, b'S' as u16),
                "hlouis/select_by_style",
            ),
            (
                HotkeyContext::SubtitleGrid,
                KeyChord::from_code(
                    KeyChord::CTRL | KeyChord::ALT | KeyChord::SHIFT,
                    b'S' as u16,
                ),
                "hlouis/select_by_style_dialog",
            ),
            (
                HotkeyContext::SubtitleGrid,
                KeyChord::from_code(KeyChord::CTRL | KeyChord::ALT, b'W' as u16),
                "hlouis/clean_whitespace",
            ),
            (
                HotkeyContext::SubtitleGrid,
                KeyChord::from_code(KeyChord::CTRL | KeyChord::ALT, b'J' as u16),
                "timing/jump_to_next_speech",
            ),
        ];
        for &(ctx, chord, cmd) in DEFAULTS {
            self.bindings[ctx as usize].insert(chord, Cow::Borrowed(cmd));
        }
    }
}

/// Returns Aegisub's default top-level menu layout (`src/libresrc/default_menu.json`).
#[must_use]
pub fn default_menus() -> Vec<MenuGroup> {
    vec![
        MenuGroup {
            title: "File",
            items: vec![
                MenuItem::Command("subtitle/new"),
                MenuItem::Command("subtitle/open"),
                MenuItem::Command("subtitle/save"),
                MenuItem::Command("subtitle/save/as"),
                MenuItem::Separator,
                MenuItem::Command("subtitle/properties"),
                MenuItem::Separator,
                MenuItem::Command("app/exit"),
            ],
        },
        MenuGroup {
            title: "Edit",
            items: vec![
                MenuItem::Command("edit/undo"),
                MenuItem::Command("edit/redo"),
                MenuItem::Separator,
                MenuItem::Command("edit/line/cut"),
                MenuItem::Command("edit/line/copy"),
                MenuItem::Command("edit/line/paste"),
                MenuItem::Command("edit/line/paste/over"),
                MenuItem::Separator,
                MenuItem::Command("edit/find_replace"),
            ],
        },
        MenuGroup {
            title: "Subtitle",
            items: vec![
                MenuItem::Command("tool/styles_manager"),
                MenuItem::Command("tool/resample"),
                MenuItem::Separator,
                MenuItem::Command("edit/line/duplicate"),
                MenuItem::Command("edit/line/delete"),
                MenuItem::Command("edit/line/split/by_karaoke"),
                MenuItem::Command("edit/line/recombine"),
            ],
        },
        MenuGroup {
            title: "Timing",
            items: vec![
                MenuItem::Command("time/shift"),
                MenuItem::Command("tool/timing_processor"),
                MenuItem::Separator,
                MenuItem::Command("time/snap/scene"),
                MenuItem::Command("time/continuous/start"),
                MenuItem::Command("time/continuous/end"),
                MenuItem::Command("timing/jump_to_next_speech"),
            ],
        },
        MenuGroup {
            title: "Video",
            items: vec![
                MenuItem::Command("video/play"),
                MenuItem::Command("video/frame/prev"),
                MenuItem::Command("video/frame/next"),
                MenuItem::Command("video/frame/prev/keyframe"),
                MenuItem::Command("video/frame/next/keyframe"),
            ],
        },
        MenuGroup {
            title: "Audio",
            items: vec![
                MenuItem::Command("audio/play/selection"),
                MenuItem::Command("audio/commit"),
                MenuItem::Command("audio/go_to"),
            ],
        },
        MenuGroup {
            title: "View",
            items: vec![MenuItem::Command("app/options")],
        },
    ]
}

/// Returns Aegisub's default toolbar groups.
#[must_use]
pub fn default_toolbars() -> Vec<ToolbarGroup> {
    vec![
        ToolbarGroup {
            name: "main",
            commands: vec![
                "subtitle/new",
                "subtitle/open",
                "subtitle/save",
                "edit/undo",
                "edit/redo",
                "tool/styles_manager",
                "subtitle/properties",
                "app/options",
            ],
        },
        ToolbarGroup {
            name: "visual_tools",
            commands: vec![
                "tool/visual/cross",
                "tool/visual/drag",
                "tool/visual/rotatez",
                "tool/visual/rotatexy",
                "tool/visual/scale",
                "tool/visual/clip",
                "tool/visual/vector_clip",
            ],
        },
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registry_lookup_fallback_conflicts_and_ftl_completeness() {
        let mut reg = CommandRegistry::new_default();
        assert!(reg.get("time/snap/scene").is_some());
        assert!(reg.get("video/frame/next/keyframe").is_some());

        // Context-specific lookup
        let space = KeyChord::from_parts(0, "Space").expect("space");
        assert_eq!(reg.lookup(HotkeyContext::Video, space), Some("video/play"));

        // Fallback to Default and Always
        let ctrl_s = KeyChord::from_parts(KeyChord::CTRL, "S").expect("ctrl+s");
        assert_eq!(
            reg.lookup(HotkeyContext::SubtitleGrid, ctrl_s),
            Some("subtitle/save")
        );

        // Conflict detection
        reg.bind(HotkeyContext::Video, space, "audio/play/selection");
        assert_eq!(reg.conflicts().len(), 1);

        // Every registered command's FTL keys exist in both EN_FTL and VI_FTL
        for cmd in COMMANDS {
            assert!(EN_FTL.contains(cmd.ftl_name), "missing EN {}", cmd.ftl_name);
            assert!(VI_FTL.contains(cmd.ftl_name), "missing VI {}", cmd.ftl_name);
            assert!(EN_FTL.contains(cmd.ftl_help), "missing EN {}", cmd.ftl_help);
            assert!(VI_FTL.contains(cmd.ftl_help), "missing VI {}", cmd.ftl_help);
        }
        assert!(default_menus().len() >= 5);
        assert!(default_toolbars().len() >= 2);
    }

    #[test]
    fn all_aegisub_in_scope_commands_fixture_registered() {
        let reg = CommandRegistry::new_default();
        let fixture = include_str!("../tests/fixtures/aegisub_in_scope_commands.txt");
        let mut count = 0usize;
        for line in fixture.lines() {
            let id = line.trim();
            if id.is_empty() || id.starts_with('#') {
                continue;
            }
            assert!(
                reg.get(id).is_some(),
                "missing in-scope Aegisub command from fixture: {id}"
            );
            count += 1;
        }
        assert!(
            count >= 120,
            "expected >= 120 in-scope commands, got {count}"
        );
    }

    #[test]
    fn medusa_numpad_hotkey_json_import_conflicts_display_and_export() {
        let json = r#"{
            "Audio": {
                "audio/play/selection": [{"modifiers": [], "key": "KP_5"}],
                "audio/commit": [{"modifiers": [], "key": "KP_Enter"}],
                "audio/prev": [{"modifiers": ["Ctrl"], "key": "KP_4"}]
            },
            "Styling Assistant": {
                "edit/undo": [{"modifiers": ["Ctrl"], "key": "Z"}]
            }
        }"#;
        let mut reg = CommandRegistry::new_default();
        let count = reg.import_aegisub_hotkey_json(json).expect("import");
        assert!(count >= 2);

        let kp5 = KeyChord::from_parts(0, "KP_5").expect("KP_5");
        assert_eq!(kp5.display_en(), "Numpad 5");
        assert_eq!(kp5.display_vi(), "Phím số 5");
        assert_eq!(
            reg.lookup(HotkeyContext::Audio, kp5),
            Some("audio/play/selection")
        );

        let ctrl_z = KeyChord::from_parts(KeyChord::CTRL, "Z").expect("Ctrl+Z");
        assert_eq!(
            reg.lookup(HotkeyContext::StylingAssistant, ctrl_z),
            Some("edit/undo")
        );

        // Verify export JSON contains both Audio and Styling Assistant sections.
        let exported = reg.export_hotkeys_json();
        assert!(exported.contains("\"Audio\""));
        assert!(exported.contains("\"Styling Assistant\""));
    }

    #[test]
    fn default_hotkeys_match_owner_fixture_and_space_bindings() {
        let fixture = include_str!("../../aegisub-config/tests/fixtures/hotkey.json");
        let parsed = aegisub_config::import_hotkey_json(fixture).expect("parse owner hotkey.json");
        let reg = CommandRegistry::new_default();

        for (ctx_name, entries) in &parsed.by_context {
            let ctx = HotkeyContext::from_aegisub_name(ctx_name)
                .unwrap_or_else(|| panic!("unknown context {ctx_name}"));
            for entry in entries {
                if reg.get(&entry.aegisub_name).is_none() {
                    continue;
                }
                for combo in &entry.combos {
                    let chord = KeyChord::from_aegisub(&combo.modifiers, &combo.key)
                        .unwrap_or_else(|| panic!("invalid combo {combo:?}"));
                    assert_eq!(
                        reg.lookup_in_context(ctx, chord),
                        Some(entry.aegisub_name.as_str()),
                        "default binding mismatch for {ctx_name} {combo:?}"
                    );
                }
            }
        }

        // Audio context: audio/play/selection = S and Space.
        let s = KeyChord::from_parts(0, "S").expect("S");
        let space = KeyChord::from_parts(0, "Space").expect("Space");
        assert_eq!(
            reg.lookup_in_context(HotkeyContext::Audio, s),
            Some("audio/play/selection")
        );
        assert_eq!(
            reg.lookup_in_context(HotkeyContext::Audio, space),
            Some("audio/play/selection")
        );

        // Default context: video/focus_seek = Ctrl-Space.
        let ctrl_space = KeyChord::from_parts(KeyChord::CTRL, "Space").expect("Ctrl+Space");
        assert_eq!(
            reg.lookup_in_context(HotkeyContext::Default, ctrl_space),
            Some("video/focus_seek")
        );
    }

    #[test]
    fn always_precedence_import_count_json_escape_chord_validation_and_conflict_dedup() {
        let mut reg = CommandRegistry::new_default();
        let ctrl_f = KeyChord::from_parts(KeyChord::CTRL, "F").expect("Ctrl+F");
        reg.bind(HotkeyContext::Always, ctrl_f, "cmd/always");
        reg.bind(HotkeyContext::SubtitleGrid, ctrl_f, "cmd/grid");
        assert_eq!(
            reg.lookup(HotkeyContext::SubtitleGrid, ctrl_f),
            Some("cmd/always")
        );

        // Unknown modifier and control-byte key rejected; high modifier bits masked.
        assert!(KeyChord::from_aegisub(&["Meta".into()], "S").is_none());
        assert!(KeyChord::from_parts(0, "\n").is_none());
        assert_eq!(
            KeyChord::from_parts(0xFF, "S"),
            KeyChord::from_parts(KeyChord::CTRL | KeyChord::SHIFT | KeyChord::ALT, "S")
        );

        // Export escapes backslash and quote cleanly.
        reg.bind(
            HotkeyContext::Video,
            KeyChord::from_parts(0, "\\").expect("bs"),
            "cmd/bs",
        );
        reg.bind(
            HotkeyContext::Video,
            KeyChord::from_parts(0, "\"").expect("q"),
            "cmd/q",
        );
        let exported = reg.export_hotkeys_json();
        assert!(exported.contains("\"\\\\\": \"cmd/bs\""));
        assert!(exported.contains("\"\\\"\": \"cmd/q\""));

        // Conflict deduplication on repeated rebinds.
        let mut r2 = CommandRegistry::new_default();
        let k = KeyChord::from_parts(KeyChord::ALT, "Z").expect("Alt+Z");
        r2.bind(HotkeyContext::Video, k, "a");
        r2.bind(HotkeyContext::Video, k, "b");
        r2.bind(HotkeyContext::Video, k, "c");
        r2.bind(HotkeyContext::Video, k, "a");
        let matching: Vec<_> = r2.conflicts().iter().filter(|c| c.chord == k).collect();
        assert_eq!(matching.len(), 1);
        assert_eq!(matching[0].commands, vec!["a", "b", "c"]);
    }
}
