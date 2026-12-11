use log_window::{
    LogLevel, LogRecord, RingLogBuffer, build_problem_report_bundle, redact_personal_paths,
};
use settings::AppSettings;

#[test]
fn n13_redact_personal_paths_table() {
    let cases: &[(&str, &str, &str)] = &[
        // (input, expected_output, leaked_token)
        (
            "C:/Users\\Alice\\subs\\a.ass",
            "<REDACTED_USER>\\subs\\a.ass",
            "Alice",
        ),
        (
            "//nas/share/Users\\Alice\\subs\\a.ass",
            "<REDACTED_USER>\\subs\\a.ass",
            "Alice",
        ),
        (
            r"C:\\Users/Alice/subs/a.ass",
            "<REDACTED_USER>/subs/a.ass",
            "Alice",
        ),
        (
            r"\\?\C:\Users\Alice\subs\a.ass",
            r"<REDACTED_USER>\subs\a.ass",
            "Alice",
        ),
        (
            r"\\?\C:/Users\\Alice\\subs\\a.ass",
            r"<REDACTED_USER>\\subs\\a.ass",
            "Alice",
        ),
        (
            r"\\\\?\\C:\\Users\\Alice\\subs\\a.ass",
            r"<REDACTED_USER>\\subs\\a.ass",
            "Alice",
        ),
        (
            r"\\?\UNC\nas\share\Users\Alice\subs\a.ass",
            r"<REDACTED_USER>\subs\a.ass",
            "Alice",
        ),
        (
            r"\\\\?\\UNC\\nas\\share\\USERS\\Alice\\subs\\a.ass",
            r"<REDACTED_USER>\\subs\\a.ass",
            "Alice",
        ),
        (
            concat!(r"d:\uSeRs", r"\first.last\subs\a.ass"),
            r"<REDACTED_USER>\subs\a.ass",
            "first.last",
        ),
        (
            concat!(r"C:\Users", r"\Nguyễn Văn An\subs\a.ass"),
            r"<REDACTED_USER>\subs\a.ass",
            "Nguyễn",
        ),
        (
            concat!(r"C:\Users", r"\田中太郎\subs\a.ass"),
            r"<REDACTED_USER>\subs\a.ass",
            "田中太郎",
        ),
        ("C:/Users\\Alice", "<REDACTED_USER>", "Alice"),
        ("//nas/share/Users\\Alice", "<REDACTED_USER>", "Alice"),
        ("/home/nguyễn", "<REDACTED_USER>", "nguyễn"),
        (
            r#"{"dir":"C:\\Users\\John Doe"}"#,
            r#"{"dir":"<REDACTED_USER>"}"#,
            "Doe",
        ),
        (
            r"C:/Users\Alice\a.ass and //nas/share/Users\\Bob\\b.ass and /home/carol/c.ass",
            r"<REDACTED_USER>\a.ass and <REDACTED_USER>\\b.ass and <REDACTED_USER>/c.ass",
            "Bob",
        ),
    ];

    for &(input, expected, leaked) in cases {
        let out = redact_personal_paths(input);
        assert!(
            !out.contains(leaked),
            "leaked {leaked:?} in redact_personal_paths({input:?}) -> {out:?}"
        );
        assert_eq!(out, expected, "mismatch for input={input:?}");
    }
}

#[test]
fn n13_seeded_random_separators_and_json_bundle() {
    let mut seed: u64 = 0x5EED_CAFE_1234_5678;
    let mut next_u32 = || -> u32 {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        u32::try_from((seed >> 16) & 0xFFFF_FFFF).unwrap_or(0)
    };

    let raw_seps = ["/", "\\"];
    let users = [
        "ExAmPlE_User",
        "first.last",
        "John Doe",
        "Nguyễn Văn An",
        "田中太郎",
    ];
    let users_cases = ["Users", "users", "USERS", "uSeRs"];

    for iter in 0..200u64 {
        let user = users[(next_u32() as usize) % users.len()];
        let uword = users_cases[(next_u32() as usize) % users_cases.len()];
        let mut pick_sep = || raw_seps[(next_u32() as usize) % raw_seps.len()];

        let s1 = pick_sep();
        let s2 = pick_sep();
        let mut s3 = pick_sep();
        // Spaced usernames preceded by `\` cannot terminate on `/` without swallowing prose
        // that continues after the profile folder, such as ` in sub/ep01.ass`.
        if user.contains(' ') && s2 == "\\" && s3 == "/" {
            s3 = "\\";
        }
        let form = iter % 5;
        let raw_path = match form {
            0 => format!("C:{s1}{uword}{s2}{user}{s3}subs{s3}ep01.ass"),
            1 => format!("{s1}{s1}nas{s1}share{s2}{uword}{s2}{user}{s3}ep01.ass"),
            2 => format!("\\\\?\\C:{s1}{uword}{s2}{user}{s3}ep01.ass"),
            3 => format!("\\\\?\\UNC{s1}nas{s1}share{s2}{uword}{s2}{user}{s3}ep01.ass"),
            _ => {
                let unix_user = if user.contains(' ') { "nguyễn" } else { user };
                format!("/home/{unix_user}/subs/ep01.ass")
            }
        };

        let check_user = if form == 4 && user.contains(' ') {
            "nguyễn"
        } else {
            user
        };

        let direct = redact_personal_paths(&raw_path);
        assert!(
            !direct.contains(check_user),
            "iter={iter} leaked {check_user:?} in direct={direct:?} from raw={raw_path:?}"
        );

        let mut settings = AppSettings::default();
        settings.paths.autosave_dir = raw_path.clone();
        let buf = RingLogBuffer::new(4);
        buf.push(LogRecord {
            timestamp_ms: 1000 + iter,
            level: LogLevel::Info,
            target: "test".to_owned(),
            message: format!("Opened {raw_path} and {raw_path}"),
        });
        let bundle = build_problem_report_bundle("0.1.0", &settings, &buf, false);
        for part in check_user.split(' ') {
            assert!(
                !bundle.contains(part),
                "iter={iter} leaked {part:?} in bundle for raw={raw_path:?}:\n{bundle}"
            );
        }
    }
}

fn old_find_next_slash(bytes: &[u8], from: usize) -> Option<usize> {
    let mut i = from;
    while i < bytes.len() {
        if bytes[i] == b'/' || bytes[i] == b'\\' {
            return Some(i);
        }
        i += 1;
    }
    None
}

fn old_username_segment_end(bytes: &[u8], is_windows: bool, expected_sep: u8) -> usize {
    let len = bytes.len();
    let mut basic_end = 0usize;
    while basic_end < len {
        if matches!(
            bytes[basic_end],
            b'\\'
                | b'/'
                | b':'
                | b' '
                | b'\t'
                | b'"'
                | b'\''
                | b','
                | b';'
                | b')'
                | b']'
                | b'}'
                | b'\n'
                | b'\r'
        ) {
            break;
        }
        basic_end += 1;
    }
    if !is_windows || basic_end >= len || bytes[basic_end] != b' ' {
        return basic_end;
    }
    let mut k = basic_end + 1;
    while k < len {
        let ch = bytes[k];
        if ch == expected_sep {
            if bytes[k - 1] != b' ' {
                return k;
            }
            return basic_end;
        }
        match ch {
            b'\\' | b'/' => return basic_end,
            b' ' if bytes[k - 1] == b' ' => return basic_end,
            b'\t' | b'"' | b'\'' | b',' | b';' | b'(' | b')' | b'[' | b']' | b'{' | b'}' | b'='
            | b'?' | b'&' | b'\n' | b'\r' | b':' => {
                return basic_end;
            }
            _ => k += 1,
        }
    }
    basic_end
}

fn old_is_unc_segment_byte(b: u8) -> bool {
    !matches!(
        b,
        b'\\'
            | b'/'
            | b' '
            | b'\t'
            | b'\r'
            | b'\n'
            | b'"'
            | b'\''
            | b'<'
            | b'>'
            | b'|'
            | b'*'
            | b'?'
    ) && !b.is_ascii_control()
}

fn old_match_unc_users_prefix(bytes: &[u8], start: usize) -> Option<usize> {
    let rem = bytes.get(start..)?;
    if rem.starts_with(br"\\\\") {
        let mut p = start + 4;
        let host_start = p;
        while p < bytes.len() && old_is_unc_segment_byte(bytes[p]) {
            p += 1;
        }
        if p == host_start || bytes.get(p..p + 2).is_none_or(|s| s != br"\\") {
            return None;
        }
        p += 2;
        let share_start = p;
        while p < bytes.len() && old_is_unc_segment_byte(bytes[p]) {
            p += 1;
        }
        if p == share_start || bytes.get(p..p + 2).is_none_or(|s| s != br"\\") {
            return None;
        }
        p += 2;
        if bytes.get(p..p + 5)?.eq_ignore_ascii_case(b"users")
            && bytes.get(p + 5..p + 7).is_some_and(|s| s == br"\\")
        {
            return Some(p + 7);
        }
        return None;
    }
    let is_double_back = rem.starts_with(br"\\") && rem.get(2) != Some(&b'\\');
    let is_double_fwd = rem.starts_with(b"//")
        && rem.get(2) != Some(&b'/')
        && start.checked_sub(1).is_none_or(|prev| bytes[prev] != b':');
    if !is_double_back && !is_double_fwd {
        return None;
    }
    let mut p = start + 2;
    let host_start = p;
    while p < bytes.len() && old_is_unc_segment_byte(bytes[p]) {
        p += 1;
    }
    if p == host_start || !matches!(bytes.get(p), Some(b'\\' | b'/')) {
        return None;
    }
    p += 1;
    let share_start = p;
    while p < bytes.len() && old_is_unc_segment_byte(bytes[p]) {
        p += 1;
    }
    if p == share_start || !matches!(bytes.get(p), Some(b'\\' | b'/')) {
        return None;
    }
    p += 1;
    if bytes.get(p..p + 5)?.eq_ignore_ascii_case(b"users")
        && matches!(bytes.get(p + 5), Some(b'\\' | b'/'))
    {
        return Some(p + 6);
    }
    None
}

fn old_redact_personal_paths(input: &str) -> String {
    let bytes = input.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(len);
    let mut last_copy = 0usize;
    let mut i = 0usize;

    while let Some(slash) = old_find_next_slash(bytes, i) {
        let b = bytes[slash];
        let next = bytes.get(slash + 1).copied().unwrap_or(0);
        if b == next {
            if b == b'\\'
                && slash >= last_copy + 2
                && slash + 9 <= len
                && bytes[slash - 1] == b':'
                && bytes[slash - 2].is_ascii_alphabetic()
                && (bytes[slash + 2] | 0x20) == b'u'
                && bytes[slash + 2..slash + 7].eq_ignore_ascii_case(b"users")
                && bytes[slash + 7] == b'\\'
                && bytes[slash + 8] == b'\\'
            {
                let m_start = slash - 2;
                out.push_str(&input[last_copy..m_start]);
                out.push_str("<REDACTED_USER>");
                let after_start = slash + 9;
                let end_rel = old_username_segment_end(&bytes[after_start..], true, b'\\');
                i = after_start + end_rel;
                last_copy = i;
            } else if let Some(after_start) = old_match_unc_users_prefix(bytes, slash) {
                out.push_str(&input[last_copy..slash]);
                out.push_str("<REDACTED_USER>");
                let end_rel =
                    old_username_segment_end(&bytes[after_start..], true, bytes[after_start - 1]);
                i = after_start + end_rel;
                last_copy = i;
            } else if b == b'\\'
                && slash + 9 <= len
                && (bytes[slash + 2] | 0x20) == b'u'
                && bytes[slash + 2..slash + 7].eq_ignore_ascii_case(b"users")
                && bytes[slash + 7] == b'\\'
                && bytes[slash + 8] == b'\\'
            {
                out.push_str(&input[last_copy..slash]);
                out.push_str("<REDACTED_USER>");
                let after_start = slash + 9;
                let end_rel = old_username_segment_end(&bytes[after_start..], true, b'\\');
                i = after_start + end_rel;
                last_copy = i;
            } else {
                i = slash + 1;
            }
        } else if (next | 0x20) == b'u'
            && slash + 7 <= len
            && bytes[slash + 1..slash + 6].eq_ignore_ascii_case(b"users")
        {
            let has_drive = slash >= last_copy + 2
                && bytes[slash - 1] == b':'
                && bytes[slash - 2].is_ascii_alphabetic();
            let sep_ok = if b == b'\\' || has_drive {
                bytes[slash + 6] == b'\\' || bytes[slash + 6] == b'/'
            } else {
                bytes[slash + 6] == b'/'
            };
            if sep_ok {
                let m_start = if has_drive { slash - 2 } else { slash };
                out.push_str(&input[last_copy..m_start]);
                out.push_str("<REDACTED_USER>");
                let after_start = slash + 7;
                let end_rel = old_username_segment_end(
                    &bytes[after_start..],
                    has_drive || b == b'\\',
                    bytes[slash + 6],
                );
                i = after_start + end_rel;
                last_copy = i;
            } else {
                i = slash + 1;
            }
        } else if b == b'/'
            && next == b'h'
            && slash + 6 <= len
            && &bytes[slash..slash + 6] == b"/home/"
        {
            out.push_str(&input[last_copy..slash]);
            out.push_str("<REDACTED_USER>");
            let after_start = slash + 6;
            let end_rel = old_username_segment_end(&bytes[after_start..], false, b'/');
            i = after_start + end_rel;
            last_copy = i;
        } else {
            i = slash + 1;
        }
    }
    out.push_str(&input[last_copy..]);
    out
}

#[test]
fn n13_fix1_prefixes_and_separator_runs_and_old_parity() {
    let direct_cases: &[(&str, &str)] = &[
        ("error:/home/zoe/a.ass", "zoe"),
        ("path:/home/zoe", "zoe"),
        ("C:/home/zoe/a.ass", "zoe"),
        (r"C:\\\\Users\\\\zoe\\\\a.ass", "zoe"),
        (r"\\\\\\\\nas\\\\share\\\\Users\\\\zoe\\\\a", "zoe"),
        ("C://Users//zoe//a", "zoe"),
        (concat!(r"C:\Users", r"\/zoe/a"), "zoe"),
    ];
    for &(input, token) in direct_cases {
        let out = redact_personal_paths(input);
        assert!(
            !out.contains(token),
            "leaked {token:?} in redact_personal_paths({input:?}) -> {out:?}"
        );
    }

    assert_eq!(
        redact_personal_paths("error:/home/zoe/a.ass"),
        "error:<REDACTED_USER>/a.ass"
    );
    assert_eq!(
        redact_personal_paths("path:/home/zoe"),
        "path:<REDACTED_USER>"
    );
    assert_eq!(
        redact_personal_paths("C:/home/zoe/a.ass"),
        "C:<REDACTED_USER>/a.ass"
    );

    let mut seed: u64 = 0xBEEF_F00D_9876_5432;
    let mut next_u32 = || -> u32 {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        u32::try_from((seed >> 16) & 0xFFFF_FFFF).unwrap_or(0)
    };

    let prefixes = ["", "error:", "path=", "\"", "(", "file://"];
    let users = ["zoe", "ExAmPlE_User", "first.last", "nguyễn", "田中"];
    let uwords = ["Users", "users", "USERS", "uSeRs"];

    for iter in 0..400u64 {
        let mut make_sep_run = |min_len: usize, max_len: usize| -> String {
            let len = min_len + (next_u32() as usize) % (max_len - min_len + 1);
            let mut s = String::with_capacity(len);
            for _ in 0..len {
                s.push(if (next_u32() & 1) == 0 { '/' } else { '\\' });
            }
            s
        };
        let s1 = make_sep_run(1, 8);
        let s2 = make_sep_run(1, 8);
        let s3 = make_sep_run(1, 8);
        let lead2 = make_sep_run(2, 8);
        drop(make_sep_run);

        let prefix = prefixes[(next_u32() as usize) % prefixes.len()];
        let user = users[(next_u32() as usize) % users.len()];
        let uword = uwords[(next_u32() as usize) % uwords.len()];

        let raw_path = match iter % 5 {
            0 => format!("{prefix}C:{s1}{uword}{s2}{user}{s3}subs{s3}a.ass"),
            1 => format!("{prefix}{lead2}nas{s1}share{s2}{uword}{s2}{user}{s3}a.ass"),
            2 => format!("{prefix}\\\\?\\C:{s1}{uword}{s2}{user}{s3}a.ass"),
            3 => format!("{prefix}\\\\?\\UNC{s1}nas{s1}share{s2}{uword}{s2}{user}{s3}a.ass"),
            _ => format!(
                "{prefix}/{}home/{}{user}/a.ass",
                "/".repeat((next_u32() as usize) % 4),
                "/".repeat((next_u32() as usize) % 4)
            ),
        };

        let out = redact_personal_paths(&raw_path);
        assert!(
            !out.contains(user),
            "iter={iter} leaked {user:?} in out={out:?} for raw={raw_path:?}"
        );

        let old_out = old_redact_personal_paths(&raw_path);
        if !old_out.contains(user) {
            assert!(
                !out.contains(user),
                "iter={iter} old hid {user:?} but new leaked for raw={raw_path:?}"
            );
        }

        // Also test {:?} followed by serde_json escaping
        let dbg_str = format!("{prefix}{raw_path:?}");
        let mut settings = AppSettings::default();
        settings.paths.autosave_dir = dbg_str;
        let buf = RingLogBuffer::new(2);
        buf.push(LogRecord {
            timestamp_ms: 2000 + iter,
            level: LogLevel::Info,
            target: "test".to_owned(),
            message: format!("Escaped {}", settings.paths.autosave_dir),
        });
        let bundle = build_problem_report_bundle("0.1.0", &settings, &buf, false);
        assert!(
            !bundle.contains(user),
            "iter={iter} leaked {user:?} in bundle for raw={raw_path:?}:\n{bundle}"
        );
    }
}
