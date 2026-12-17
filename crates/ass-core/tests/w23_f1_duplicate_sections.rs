//! W23 F1 regression tests for non-fatal duplicate `[Events]` and `[V4+ Styles]`
//! (`[V4 Styles]`) section-header `ParseWarning`s in `ass-core`.

use ass_core::{parse_ass, parse_ass_bytes, serialize_ass};

#[test]
fn duplicate_events_section_emits_non_fatal_parse_warning_with_line_number() {
    let ass = concat!(
        "[Script Info]\n",      // 1
        "ScriptType: v4.00+\n", // 2
        "\n",                   // 3
        "[V4+ Styles]\n",       // 4
        "Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\n", // 5
        "Style: Default,Arial,20,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1\n", // 6
        "\n",                                                                                // 7
        "[Events]\n",                                                                        // 8
        "Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n", // 9
        "Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,First\n",                         // 10
        "\n",                                                                                // 11
        "[Events]\n",                                                                        // 12
        "Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n", // 13
        "Dialogue: 0,0:00:03.00,0:00:04.00,Default,,0,0,0,,Second\n",                        // 14
    );

    let outcome = parse_ass(ass);
    assert!(
        outcome.warnings.iter().any(|w| {
            let lower = w.message.to_ascii_lowercase();
            w.line == 12 && lower.contains("duplicate") && lower.contains("events")
        }),
        "expected duplicate [Events] warning at line 12, got: {:?}",
        outcome.warnings
    );

    // Non-fatal: parsing still succeeds and active events_section() targets the last [Events].
    let active = outcome
        .value
        .events_section()
        .expect("active events section");
    assert_eq!(active.event_count(), 1);
    assert_eq!(active.get_event(0).expect("event 0").text(), "Second");
    assert_eq!(outcome.value.events().count(), 1);
    assert_eq!(
        outcome
            .value
            .sections
            .iter()
            .filter(|s| matches!(s, ass_core::Section::Events(_)))
            .count(),
        2
    );

    let serialized = serialize_ass(&outcome.value);
    assert_eq!(serialized.matches("[Events]").count(), 2);
}

#[test]
fn duplicate_styles_section_emits_non_fatal_parse_warning_for_v4_plus_and_v4_styles() {
    let dup_v4_plus = concat!(
        "[Script Info]\n",      // 1
        "ScriptType: v4.00+\n", // 2
        "\n",                   // 3
        "[V4+ Styles]\n",       // 4
        "Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\n", // 5
        "Style: Default,Arial,20,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1\n", // 6
        "\n",             // 7
        "[V4+ Styles]\n", // 8
        "Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\n", // 9
        "Style: Alt,Arial,24,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1\n", // 10
        "\n",         // 11
        "[Events]\n", // 12
        "Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n", // 13
        "Dialogue: 0,0:00:01.00,0:00:02.00,Alt,,0,0,0,,Styled\n", // 14
    );

    let outcome = parse_ass(dup_v4_plus);
    assert!(
        outcome.warnings.iter().any(|w| {
            let lower = w.message.to_ascii_lowercase();
            w.line == 8 && lower.contains("duplicate") && lower.contains("styles")
        }),
        "expected duplicate [V4+ Styles] warning at line 8, got: {:?}",
        outcome.warnings
    );

    let active_styles = outcome
        .value
        .styles_section()
        .expect("active styles section");
    assert_eq!(active_styles.style_count(), 1);
    assert_eq!(
        active_styles.styles().next().expect("active style").name(),
        "Alt"
    );

    let mixed_v4 = concat!(
        "[Script Info]\n", // 1
        "\n",              // 2
        "[V4 Styles]\n",   // 3
        "Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, TertiaryColour, BackColour, Bold, Italic, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, AlphaLevel, Encoding\n", // 4
        "Style: Old,Arial,18,16777215,255,0,0,0,0,1,2,2,2,10,10,10,0,1\n", // 5
        "\n",                                                              // 6
        "[V4+ Styles]\n",                                                  // 7
        "Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\n", // 8
        "Style: New,Arial,20,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1\n", // 9
    );

    let mixed_out = parse_ass(mixed_v4);
    assert!(
        mixed_out.warnings.iter().any(|w| {
            let lower = w.message.to_ascii_lowercase();
            w.line == 7 && lower.contains("duplicate") && lower.contains("styles")
        }),
        "expected duplicate styles warning when [V4 Styles] is followed by [V4+ Styles], got: {:?}",
        mixed_out.warnings
    );
}

#[test]
fn duplicate_sections_warn_via_parse_ass_bytes_without_false_positives() {
    let clean = concat!(
        "[Script Info]\n",
        "; [Events]\n",
        "; [V4+ Styles]\n",
        "ScriptType: v4.00+\n",
        "\n",
        "[V4+ Styles]\n",
        "Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\n",
        "Style: Default,Arial,20,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1\n",
        "\n",
        "[Events]\n",
        "Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n",
        "Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,Mention [Events] and [V4+ Styles] in text\n",
    );
    let clean_out = parse_ass(clean);
    assert!(clean_out.warnings.is_empty(), "{:?}", clean_out.warnings);

    let dup_both = concat!(
        "\u{FEFF}[Script Info]\n", // 1
        "ScriptType: v4.00+\n",    // 2
        "[V4+ Styles]\n",          // 3
        "[V4+ Styles]\n",          // 4
        "[Events]\n",              // 5
        "[Events]\n",              // 6
    );
    let (bytes_out, _enc) = parse_ass_bytes(dup_both.as_bytes());
    assert!(
        bytes_out
            .warnings
            .iter()
            .any(|w| w.line == 4 && w.message.to_ascii_lowercase().contains("styles")),
        "missing duplicate styles warning: {:?}",
        bytes_out.warnings
    );
    assert!(
        bytes_out
            .warnings
            .iter()
            .any(|w| w.line == 6 && w.message.to_ascii_lowercase().contains("events")),
        "missing duplicate events warning: {:?}",
        bytes_out.warnings
    );
}
