//! Built-in practical Automation 4 Lua macro scripts installed by default.

/// Built-in example script specification `(virtual_id, display_name, lua_source)`.
pub(crate) const BUNDLED_SCRIPTS: &[(&str, &str, &str)] = &[
    (
        "builtin://add_fade.lua",
        "add_fade.lua",
        r#"
script_name = "Add Fade..."
script_description = "Adds an ASS \\fad(in, out) override tag to selected dialogue lines."
script_author = "hlouis-sub-edit"
script_version = "1.0.0"

local function run_add_fade(subs, sel)
    local cfg = {
        { class = "label", x = 0, y = 0, width = 1, height = 1, label = "Fade In (ms):" },
        { class = "intedit", name = "fade_in", x = 1, y = 0, width = 1, height = 1, value = 300, min = 0, max = 60000 },
        { class = "label", x = 0, y = 1, width = 1, height = 1, label = "Fade Out (ms):" },
        { class = "intedit", name = "fade_out", x = 1, y = 1, width = 1, height = 1, value = 300, min = 0, max = 60000 },
        { class = "checkbox", name = "skip_comments", x = 0, y = 2, width = 2, height = 1, label = "Skip commented lines", value = true },
    }
    local btn, res = aegisub.dialog.display(cfg, {"&Apply", "&Cancel"}, { ok = "&Apply", cancel = "&Cancel" })
    if not btn then
        aegisub.cancel()
        return
    end
    local tag = string.format("{\\fad(%d,%d)}", res.fade_in or 0, res.fade_out or 0)
    local count = 0
    for _, idx in ipairs(sel) do
        local line = subs[idx]
        if line and line.class == "dialogue" and (not res.skip_comments or not line.comment) then
            line.text = tag .. line.text
            subs[idx] = line
            count = count + 1
        end
    end
    aegisub.log("Added %s to %d line(s).", tag, count)
end

local function has_selection(subs, sel)
    return #sel > 0
end

aegisub.register_macro("Examples/Add Fade...", script_description, run_add_fade, has_selection)
"#,
    ),
    (
        "builtin://shift_dialogue_time.lua",
        "shift_dialogue_time.lua",
        r#"
script_name = "Shift Dialogue Time..."
script_description = "Shifts start/end timestamps of selected lines by milliseconds."
script_author = "hlouis-sub-edit"
script_version = "1.0.0"

local function run_shift(subs, sel)
    local cfg = {
        { class = "label", x = 0, y = 0, width = 1, height = 1, label = "Offset (ms):" },
        { class = "intedit", name = "offset_ms", x = 1, y = 0, width = 1, height = 1, value = 100, min = -3600000, max = 3600000 },
        { class = "label", x = 0, y = 1, width = 1, height = 1, label = "Target:" },
        { class = "dropdown", name = "target", x = 1, y = 1, width = 1, height = 1, items = {"Both", "Start Only", "End Only"}, value = "Both" },
    }
    local btn, res = aegisub.dialog.display(cfg, {"&Shift", "&Cancel"}, { ok = "&Shift", cancel = "&Cancel" })
    if not btn then
        aegisub.cancel()
        return
    end
    local delta = res.offset_ms or 0
    local changed = 0
    for _, idx in ipairs(sel) do
        local line = subs[idx]
        if line and line.class == "dialogue" then
            if res.target == "Both" or res.target == "Start Only" then
                line.start_time = math.max(0, line.start_time + delta)
            end
            if res.target == "Both" or res.target == "End Only" then
                line.end_time = math.max(0, line.end_time + delta)
            end
            subs[idx] = line
            changed = changed + 1
        end
    end
    aegisub.log("Shifted %d line(s) by %d ms (%s).", changed, delta, tostring(res.target))
end

aegisub.register_macro("Examples/Shift Dialogue Time...", script_description, run_shift, function(_, sel) return #sel > 0 end)
"#,
    ),
    (
        "builtin://strip_tags.lua",
        "strip_tags.lua",
        r#"
script_name = "Strip Override Tags"
script_description = "Removes ASS {...} override blocks from selected lines."
script_author = "hlouis-sub-edit"
script_version = "1.0.0"

local function run_strip(subs, sel)
    local changed = 0
    for _, idx in ipairs(sel) do
        local line = subs[idx]
        if line and line.class == "dialogue" then
            local stripped = line.text:gsub("{[^}]*}", "")
            if stripped ~= line.text then
                line.text = stripped
                subs[idx] = line
                changed = changed + 1
            end
        end
    end
    aegisub.log("Stripped tags from %d line(s).", changed)
end

aegisub.register_macro("Examples/Strip Override Tags", script_description, run_strip, function(_, sel) return #sel > 0 end)
"#,
    ),
];
