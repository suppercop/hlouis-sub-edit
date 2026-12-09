//! Verifies complete Aegisub 3.5.1 command coverage in `aegisub-config`.

use aegisub_config::{CommandId, import_hotkey_json};
use std::collections::HashSet;

const IN_SCOPE_COMMANDS: &str =
    include_str!("../../commands/tests/fixtures/aegisub_in_scope_commands.txt");

#[test]
fn every_aegisub_351_in_scope_command_maps_and_round_trips() {
    let mut seen_variants = HashSet::new();
    let mut json_entries = Vec::new();

    for raw_line in IN_SCOPE_COMMANDS.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let id = CommandId::from_aegisub(line)
            .unwrap_or_else(|| panic!("missing CommandId mapping for Aegisub command {line:?}"));
        assert_eq!(
            id.as_str(),
            line,
            "CommandId::as_str() mismatch for {line:?}"
        );
        assert!(
            seen_variants.insert(id),
            "duplicate CommandId variant for {line:?}"
        );
        json_entries.push(format!(r#""{line}": [{{"modifiers": [], "key": "A"}}]"#));
    }

    assert!(
        seen_variants.len() >= 172,
        "expected >= 172 Aegisub 3.5.1 commands, got {}",
        seen_variants.len()
    );

    let json = format!(r#"{{"Default": {{{}}}}}"#, json_entries.join(","));
    let parsed = import_hotkey_json(&json).expect("import all commands");
    assert!(
        parsed.unmapped.is_empty(),
        "unexpected unmapped commands: {:?}",
        parsed.unmapped
    );
    assert_eq!(parsed.by_context["Default"].len(), seen_variants.len());
}

#[test]
fn historical_command_aliases_remain_compatible() {
    assert_eq!(
        CommandId::from_aegisub("subtitle/save_as"),
        Some(CommandId::FileSaveAs)
    );
    assert_eq!(
        CommandId::from_aegisub("tool/style_manager"),
        Some(CommandId::ToolStyleManager)
    );
    assert_eq!(
        CommandId::from_aegisub("edit/line/split/before"),
        Some(CommandId::EditLineSplitBefore)
    );
    assert_eq!(
        CommandId::from_aegisub("edit/line/split/after"),
        Some(CommandId::EditLineSplitAfter)
    );
    assert_eq!(
        CommandId::from_aegisub("edit/line/split/video"),
        Some(CommandId::EditLineSplitByVideo)
    );
    assert_eq!(
        CommandId::from_aegisub("audio/commit/prev"),
        Some(CommandId::AudioCommitPrev)
    );
    assert_eq!(
        CommandId::from_aegisub("automation/lua/custom_macro_xyz"),
        None
    );
}
