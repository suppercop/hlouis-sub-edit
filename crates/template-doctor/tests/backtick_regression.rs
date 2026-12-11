use template_doctor::{Severity, fix_all_safe, lint_script};

fn script_from_lines(events: &[(&str, &str, &str)]) -> ass_core::ScriptFile {
    let mut ass = String::from(
        "[Script Info]\nScriptType: v4.00+\nPlayResX: 1920\nPlayResY: 1080\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n",
    );
    for (kind, effect, text) in events {
        ass.push_str(kind);
        ass.push_str(": 0,0:00:00.00,0:00:00.00,Default,,0,0,0,");
        ass.push_str(effect);
        ass.push(',');
        ass.push_str(text);
        ass.push('\n');
    }
    ass_core::parse_ass(&ass).value
}

#[test]
fn backtick_in_code_and_inline_expr_does_not_panic_and_reports_diagnostic() {
    for (idx, code, expected_col) in [
        (0, "x = `a`", 5),
        (1, "`", 1),
        (2, "return (`)", 9),
        (3, "a.`b`", 3),
    ] {
        let s = script_from_lines(&[("Comment", "code once", code)]);
        let diags = lint_script(&s);
        let syntax_diag = diags
            .iter()
            .find(|d| d.code == "E_LUA_SYNTAX" && d.severity == Severity::Error);
        assert!(
            syntax_diag.is_some(),
            "case {idx} ({code:?}) should emit E_LUA_SYNTAX, got {diags:?}"
        );
        assert_eq!(
            syntax_diag.map(|d| d.column),
            Some(expected_col),
            "case {idx} ({code:?}) column mismatch"
        );
        let _ = fix_all_safe(&s);
    }

    // Inline expression `!expr!`
    let inline = script_from_lines(&[("Comment", "template syl", r"{\pos(!`!,10)}hi")]);
    let diags = lint_script(&inline);
    assert!(
        diags.iter().any(|d| d.code == "E_LUA_SYNTAX"),
        "inline expr with backtick should emit E_LUA_SYNTAX, got {diags:?}"
    );
}

#[test]
fn backtick_inside_strings_and_comments_is_valid_lua() {
    let s = script_from_lines(&[
        (
            "Comment",
            "code once",
            r#"a = "`"; b = '`'; c = [[`]]; d = [=[`]=]"#,
        ),
        ("Comment", "code once", r#"e = "esc\"`"; f = 'esc\'`'"#),
        ("Comment", "code once", "-- comment with ` backtick"),
        ("Comment", "code once", "--[[ long comment ` ]] x = 1"),
        ("Comment", "code once", "--[=[ long comment ` ]=] y = 2"),
    ]);
    let diags = lint_script(&s);
    assert!(
        !diags.iter().any(|d| d.code == "E_LUA_SYNTAX"),
        "backticks inside strings/comments must not trigger E_LUA_SYNTAX: {diags:?}"
    );
}

#[test]
fn unclosed_string_followed_by_backtick_does_not_panic() {
    let s = script_from_lines(&[
        ("Comment", "code once", "x = \"unclosed"),
        ("Comment", "code once", "y = `a`"),
    ]);
    let diags = lint_script(&s);
    assert!(
        diags
            .iter()
            .any(|d| d.line_index == 1 && d.code == "E_LUA_SYNTAX"),
        "unclosed string followed by backtick should emit E_LUA_SYNTAX: {diags:?}"
    );
}

#[test]
fn vietnamese_and_cjk_before_backtick_reports_char_column() {
    let s = script_from_lines(&[("Comment", "code once", r#"x = "Xin chào 漢字" .. `a`"#)]);
    let diags = lint_script(&s);
    let d = diags
        .iter()
        .find(|d| d.code == "E_LUA_SYNTAX")
        .expect("should report E_LUA_SYNTAX");
    assert_eq!(d.column, 22, "expected 1-based char column 22, got {d:?}");
}

#[test]
fn mixed_good_and_bad_code_lines_report_only_bad_line() {
    let s = script_from_lines(&[
        ("Comment", "code once", "good_a = 1 + 2"),
        ("Comment", "code once", "bad_b = `oops`"),
        ("Comment", "code once", "good_c = 'ok `'"),
    ]);
    let diags = lint_script(&s);
    let syntax_lines: Vec<usize> = diags
        .iter()
        .filter(|d| d.code == "E_LUA_SYNTAX")
        .map(|d| d.line_index)
        .collect();
    assert!(
        !syntax_lines.is_empty() && syntax_lines.iter().all(|&l| l == 1),
        "only line 1 should have E_LUA_SYNTAX: {diags:?}"
    );
}
