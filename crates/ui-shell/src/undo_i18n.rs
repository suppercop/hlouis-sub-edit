//! UI display-layer localization for Undo/Redo history descriptions (`#L1`, `#S6`).
//!
//! Keeps `ass-core`'s undo stack untouched (0 hotpath overhead on `undo_redo_step_20k_lines`
//! and `document_undo_redo_single_line`) while translating known descriptions into the active
//! UI language in menus, toolbar tooltips, and status bar messages.

use i18n_catalog::Catalog;
use std::borrow::Cow;

fn static_undo_key(desc: &str) -> Option<&'static str> {
    match desc {
        "typing" => Some("undo-desc-typing"),
        "edit start time" => Some("undo-desc-edit-start-time"),
        "edit end time" => Some("undo-desc-edit-end-time"),
        "edit duration" => Some("undo-desc-edit-duration"),
        "change style" => Some("undo-desc-change-style"),
        "change actor" => Some("undo-desc-change-actor"),
        "change effect" => Some("undo-desc-change-effect"),
        "change layer" => Some("undo-desc-change-layer"),
        "change margin L" => Some("undo-desc-change-margin-l"),
        "change margin R" => Some("undo-desc-change-margin-r"),
        "change margin V" => Some("undo-desc-change-margin-v"),
        "toggle comment" | "comment" => Some("undo-desc-toggle-comment"),
        "colour_pick" | "colour" => Some("undo-desc-colour-pick"),
        "font" => Some("undo-desc-font"),
        "bold" => Some("undo-desc-bold"),
        "italic" => Some("undo-desc-italic"),
        "underline" => Some("undo-desc-underline"),
        "strikeout" => Some("undo-desc-strikeout"),
        "spell replace" => Some("undo-desc-spell-replace"),
        "cut" => Some("undo-desc-cut-text"),
        "paste" => Some("undo-desc-paste-text"),
        "hard space" => Some("undo-desc-hard-space"),
        "shift enter" => Some("undo-desc-shift-enter"),
        "commit editbox" => Some("undo-desc-edit"),
        "toggle style tag" => Some("undo-desc-toggle-style-tag"),
        "insert before" => Some("undo-desc-insert-before"),
        "insert after" => Some("undo-desc-insert-after"),
        "insert line" => Some("undo-desc-insert-line"),
        "insert line at video time" => Some("undo-desc-insert-at-video"),
        "delete lines" => Some("undo-desc-delete-lines"),
        "cut lines" => Some("undo-desc-cut-lines"),
        "paste lines" => Some("undo-desc-paste-lines"),
        "paste over" => Some("undo-desc-paste-over"),
        "duplicate lines" => Some("undo-desc-duplicate-lines"),
        "duplicate lines and shift forward" => Some("undo-desc-duplicate-shift-fwd"),
        "duplicate lines and shift backward" => Some("undo-desc-duplicate-shift-back"),
        "move lines up" => Some("undo-desc-move-lines-up"),
        "move lines down" => Some("undo-desc-move-lines-down"),
        "swap lines" => Some("undo-desc-swap-lines"),
        "join lines" => Some("undo-desc-join-lines"),
        "join lines (keep first)" => Some("undo-desc-join-keep-first"),
        "join lines (as karaoke)" => Some("undo-desc-join-karaoke"),
        "recombine lines" => Some("undo-desc-recombine-lines"),
        "split line" => Some("undo-desc-split-line"),
        "split line (estimate times)" => Some("undo-desc-split-estimate"),
        "split line (preserve times)" => Some("undo-desc-split-preserve"),
        "split line at video" => Some("undo-desc-split-at-video"),
        "split lines (karaoke)" | "split lines by karaoke" => Some("undo-desc-split-karaoke"),
        "sort lines" | "sort selected lines" => Some("undo-desc-sort-lines"),
        "sort second subtitles" | "sort second subtitle lines" => {
            Some("undo-desc-sort-second-lines")
        }
        "find and replace" => Some("undo-desc-find-replace"),
        _ => static_undo_key_tools(desc),
    }
}

fn static_undo_key_tools(desc: &str) -> Option<&'static str> {
    match desc {
        "shift times" => Some("undo-desc-shift-times"),
        "shift subtitles to current frame" => Some("undo-desc-shift-current-frame"),
        "timing post-processor" => Some("undo-desc-tpp"),
        "make times continuous" => Some("undo-desc-make-continuous"),
        "snap start to video frame" => Some("undo-desc-snap-start"),
        "snap end to video frame" => Some("undo-desc-snap-end"),
        "snap to video frames" => Some("undo-desc-snap-video"),
        "snap to scene" => Some("undo-desc-snap-scene"),
        "audio timing" => Some("undo-desc-audio-timing"),
        "karaoke timing" => Some("undo-desc-karaoke-timing"),
        "smart timing start" => Some("undo-desc-smart-timing-start"),
        "smart timing end" => Some("undo-desc-smart-timing-end"),
        "adjust line length" => Some("undo-desc-adjust-length"),
        "normalize tone marks" => Some("undo-desc-normalize-tones"),
        "normalize tone marks (selection)" => Some("undo-desc-normalize-tones-sel"),
        "HLouis clean whitespace" => Some("undo-desc-clean-text"),
        "styling assistant" => Some("undo-desc-styling-assistant"),
        "translation assistant" => Some("undo-desc-translation-assistant"),
        "delete line (translation assistant)" => Some("undo-desc-translation-delete"),
        "resample resolution" => Some("undo-desc-resample"),
        "transform framerate" => Some("undo-desc-transform-fps"),
        "update Script Properties" => Some("undo-desc-script-props"),
        "update YCbCr Matrix" => Some("undo-desc-update-ycbcr"),
        "clear YCbCr Matrix" => Some("undo-desc-clear-ycbcr"),
        "update script header to match video" => Some("undo-desc-match-video-header"),
        "Reconcile video timings" => Some("undo-desc-reconcile-timings"),
        "folds" => Some("undo-desc-folds"),
        "attach files" => Some("undo-desc-attach-files"),
        "Copy text from second subtitle" | "Copy text" => Some("undo-desc-copy-second-text"),
        "Use second subtitle timing" => Some("undo-desc-use-second-timing"),
        "Use main timing" => Some("undo-desc-use-main-timing"),
        "Copy style from second subtitle" => Some("undo-desc-copy-style-second"),
        "Copy style from main subtitle" => Some("undo-desc-copy-style-main"),
        "move style up" => Some("undo-desc-move-style-up"),
        "move style down" => Some("undo-desc-move-style-down"),
        "move style to top" => Some("undo-desc-move-style-top"),
        "move style to bottom" => Some("undo-desc-move-style-bottom"),
        "sort styles" => Some("undo-desc-sort-styles"),
        "Karaoke Templater" => Some("undo-desc-karaoke-templater"),
        "Automatic karaoke lead-in" => Some("undo-desc-karaoke-lead-in"),
        "strip karaoke fx" => Some("undo-desc-strip-karaoke-fx"),
        "kanji timer" => Some("undo-desc-kanji-timer"),
        "Template Doctor: fix all safe" | "Template Doctor fix all safe" => {
            Some("undo-desc-doctor-fix-all")
        }
        "Template Doctor: apply fix" => Some("undo-desc-doctor-fix-one"),
        "Clean Tags" => Some("undo-desc-clean-tags"),
        "Strip tags" => Some("undo-desc-strip-tags"),
        "FadeWorks" => Some("undo-desc-fadeworks"),
        "Blur & Glow" => Some("undo-desc-blur-glow"),
        "Clip <-> Shape" => Some("undo-desc-clip-shape"),
        "SVG -> ASS Drawing" => Some("undo-desc-svg-drawing"),
        "align lines to speech" => Some("undo-desc-align-speech"),
        "align subtitle to video" => Some("undo-desc-align-video"),
        "Sign Tracker: apply to subtitles" => Some("undo-desc-sign-tracker"),
        "Apply Motion Data" => Some("undo-desc-apply-motion"),
        "shift times (frames)" | "shift times frames" => Some("undo-desc-shift-times-frames"),
        "Adjust second subtitle timing" => Some("undo-desc-adjust-second-timing"),
        "apply style editor" => Some("undo-desc-apply-style-editor"),
        "mark template" => Some("undo-desc-mark-template"),
        "visual position" => Some("undo-desc-visual-position"),
        "visual move mode" => Some("undo-desc-visual-move-mode"),
        "visual drag" => Some("undo-desc-visual-drag"),
        "visual origin" => Some("undo-desc-visual-origin"),
        "visual rotate Z" => Some("undo-desc-visual-rotate-z"),
        "visual rotate X/Y" => Some("undo-desc-visual-rotate-xy"),
        "visual scale" => Some("undo-desc-visual-scale"),
        "visual rect clip" => Some("undo-desc-visual-rect-clip"),
        "visual inverse rect clip" => Some("undo-desc-visual-inv-rect-clip"),
        "visual vector clip" => Some("undo-desc-visual-vector-clip"),
        "visual inverse vector clip" => Some("undo-desc-visual-inv-vector-clip"),
        "visual multi-line edit" => Some("undo-desc-visual-multi-line"),
        "visual move times" => Some("undo-desc-visual-move-times"),
        "visual perspective" => Some("undo-desc-visual-perspective"),
        "edit" => Some("undo-desc-edit"),
        _ => None,
    }
}

/// Translates a document undo/redo description into the active UI language when recognized,
/// returning `Cow::Borrowed` on static keys (0 heap allocations) or falling back to `desc`.
#[must_use]
pub fn localize_undo_description<'a>(desc: &'a str, catalog: &'a Catalog) -> Cow<'a, str> {
    if let Some(key) = static_undo_key(desc)
        && let Some(localized) = catalog.get(key)
    {
        return Cow::Borrowed(localized);
    }

    // Parameterized style manager/editor descriptions.
    for (prefix, suffix, key, var) in [
        ("edit style '", "'", "undo-desc-edit-style", "name"),
        ("new style '", "'", "undo-desc-new-style", "name"),
        (
            "duplicate style '",
            "'",
            "undo-desc-duplicate-style",
            "name",
        ),
        ("delete style '", "'", "undo-desc-delete-style", "name"),
        (
            "copy style '",
            "' to script",
            "undo-desc-copy-style-script",
            "name",
        ),
        ("import ", " style(s)", "undo-desc-import-styles", "count"),
    ] {
        if let Some(mid) = desc
            .strip_prefix(prefix)
            .and_then(|s| s.strip_suffix(suffix))
        {
            let mut out = String::new();
            if catalog.format_into(key, &[(var, mid)], &mut out) {
                return Cow::Owned(out);
            }
        }
    }

    if let Some(macro_name) = desc.strip_prefix("Automation: ") {
        let mut out = String::new();
        if catalog.format_into(
            "undo-desc-automation-macro",
            &[("name", macro_name)],
            &mut out,
        ) {
            return Cow::Owned(out);
        }
    }

    Cow::Borrowed(desc)
}
