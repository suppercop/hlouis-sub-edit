//! Built-in `HLouisSub` Automation suite descriptors displayed in Automation Manager.

/// Built-in Automation script specification `(virtual_id, display_name, lua_source)`.
pub(crate) const BUNDLED_SCRIPTS: &[(&str, &str, &str)] = &[
    (
        "builtin://karaoke_templater.lua",
        "karaoke_templater.lua",
        r#"
script_name = "Karaoke Templater"
script_description = "Applies karaoke template and code lines immediately in one atomic undo step."
script_author = "HLouisSub"
script_version = "1.0.0"

aegisub.register_macro("Karaoke Templater", script_description, function() end)
"#,
    ),
    (
        "builtin://auto_leadin.lua",
        "auto_leadin.lua",
        r#"
script_name = "Automatic Karaoke Lead-in"
script_description = "Connects consecutive selected subtitle lines with automatic \\k lead-in timing."
script_author = "HLouisSub"
script_version = "1.0.0"

aegisub.register_macro("Automatic Karaoke Lead-in", script_description, function() end)
"#,
    ),
    (
        "builtin://template_doctor.lua",
        "template_doctor.lua",
        r#"
script_name = "Template Doctor"
script_description = "Inspects karaoke templates and override syntax with safe one-click fixes."
script_author = "HLouisSub"
script_version = "1.0.0"

aegisub.register_macro("Template Doctor", script_description, function() end)
"#,
    ),
    (
        "builtin://clean_tags.lua",
        "clean_tags.lua",
        r#"
script_name = "Clean Tags"
script_description = "Merges adjacent override blocks and deduplicates redundant ASS tags."
script_author = "HLouisSub"
script_version = "1.0.0"

aegisub.register_macro("Clean Tags", script_description, function() end)
"#,
    ),
    (
        "builtin://select_overlaps.lua",
        "select_overlaps.lua",
        r#"
script_name = "Select Overlaps"
script_description = "Selects all dialogue lines with overlapping timestamps accurately."
script_author = "HLouisSub"
script_version = "1.0.0"

aegisub.register_macro("Select Overlaps", script_description, function() end)
"#,
    ),
    (
        "builtin://strip_tags.lua",
        "strip_tags.lua",
        r#"
script_name = "Strip Tags"
script_description = "Removes ASS {...} override tag blocks while preserving text and line breaks."
script_author = "HLouisSub"
script_version = "1.0.0"

aegisub.register_macro("Strip Tags", script_description, function() end)
"#,
    ),
    (
        "builtin://fadeworks.lua",
        "fadeworks.lua",
        r#"
script_name = "FadeWorks"
script_description = "Applies ms/frame \\fad, \\fade, and smooth multi-line \\alpha interpolation."
script_author = "HLouisSub"
script_version = "1.0.0"

aegisub.register_macro("FadeWorks", script_description, function() end)
"#,
    ),
    (
        "builtin://blur_glow.lua",
        "blur_glow.lua",
        r#"
script_name = "Blur & Glow"
script_description = "Splits borders, adds single/double glow halos, and samples video blur sigma."
script_author = "HLouisSub"
script_version = "1.0.0"

aegisub.register_macro("Blur & Glow", script_description, function() end)
"#,
    ),
    (
        "builtin://motion_tracker.lua",
        "motion_tracker.lua",
        r#"
script_name = "Motion Data Tracker"
script_description = "Tracks video signs natively or applies Mocha / After Effects corner-pin data."
script_author = "HLouisSub"
script_version = "1.0.0"

aegisub.register_macro("Motion Data Tracker", script_description, function() end)
"#,
    ),
    (
        "builtin://clip_shape.lua",
        "clip_shape.lua",
        r#"
script_name = "Clip <-> Shape"
script_description = "Converts rectangular or vector \\clip/\\iclip tags to \\p drawings and back."
script_author = "HLouisSub"
script_version = "1.0.0"

aegisub.register_macro("Clip <-> Shape", script_description, function() end)
"#,
    ),
    (
        "builtin://svg_import.lua",
        "svg_import.lua",
        r#"
script_name = "SVG -> ASS Drawing"
script_description = "Imports SVG paths, shapes, transforms, and colors into ASS vector drawings."
script_author = "HLouisSub"
script_version = "1.0.0"

aegisub.register_macro("SVG -> ASS Drawing", script_description, function() end)
"#,
    ),
];
