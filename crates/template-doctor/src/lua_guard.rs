//! Guarded `full_moon::parse` wrapper and Lua backtick pre-scanner.
//!
//! `full_moon` 3.0.0 panics (`unreachable!()`) in `Lexer::read_string` on any backtick
//! token outside strings and comments when the `cfxlua`/`luau` features are disabled.
//! This module pre-scans Lua input for unquoted/uncommented backticks and reports them
//! as normal `E_LUA_SYNTAX` diagnostics at the exact 1-based character column without
//! ever passing panicking input to `full_moon::parse`.

pub(crate) fn safe_full_moon_parse(
    code: &str,
    prefix_len: usize,
) -> Result<(), Vec<(usize, String)>> {
    if code.as_bytes().contains(&b'`') {
        let backticks = find_unquoted_backticks(code);
        if !backticks.is_empty() {
            let errs = backticks
                .into_iter()
                .map(|raw_col| {
                    let adj_col = raw_col.saturating_sub(prefix_len).max(1);
                    (adj_col, "unexpected token '`'".to_owned())
                })
                .collect();
            return Err(errs);
        }
    }

    match full_moon::parse(code) {
        Ok(_) => Ok(()),
        Err(errors) => {
            let errs = errors
                .iter()
                .take(2)
                .map(|err| {
                    let err_msg = err.to_string();
                    let raw_col = match err {
                        full_moon::Error::AstError(ae) => ae.token().start_position().character(),
                        full_moon::Error::TokenizerError(te) => te.position().character(),
                    };
                    let adj_col = raw_col.saturating_sub(prefix_len).max(1);
                    (adj_col, err_msg)
                })
                .collect();
            Err(errs)
        }
    }
}

fn match_long_bracket_open(bytes: &[u8], i: usize) -> Option<(usize, usize)> {
    if i >= bytes.len() || bytes[i] != b'[' {
        return None;
    }
    let mut j = i + 1;
    let mut eqs = 0usize;
    while j < bytes.len() && bytes[j] == b'=' {
        eqs += 1;
        j += 1;
    }
    if j < bytes.len() && bytes[j] == b'[' {
        Some((j + 1, eqs))
    } else {
        None
    }
}

fn skip_long_bracket_body(
    bytes: &[u8],
    mut i: usize,
    eqs: usize,
    mut line_start: usize,
) -> (usize, usize) {
    let len = bytes.len();
    while i < len {
        match bytes[i] {
            b'\n' => {
                i += 1;
                line_start = i;
            }
            b'\r' => {
                if i + 1 < len && bytes[i + 1] == b'\n' {
                    i += 2;
                } else {
                    i += 1;
                }
                line_start = i;
            }
            b']' => {
                let mut k = i + 1;
                let mut close_eqs = 0usize;
                while k < len && bytes[k] == b'=' && close_eqs < eqs {
                    close_eqs += 1;
                    k += 1;
                }
                if close_eqs == eqs && k < len && bytes[k] == b']' {
                    return (k + 1, line_start);
                }
                i += 1;
            }
            _ => i += 1,
        }
    }
    (len, line_start)
}

fn find_unquoted_backticks(code: &str) -> Vec<usize> {
    let bytes = code.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    let mut line_start = 0usize;
    let mut cols = Vec::new();

    while i < len {
        match bytes[i] {
            b'\n' => {
                i += 1;
                line_start = i;
            }
            b'\r' => {
                if i + 1 < len && bytes[i + 1] == b'\n' {
                    i += 2;
                } else {
                    i += 1;
                }
                line_start = i;
            }
            b'\'' | b'"' => {
                let q = bytes[i];
                i += 1;
                while i < len {
                    if bytes[i] == b'\\' {
                        i += 1;
                        if i < len {
                            // `full_moon` escapes exactly one char: in `\` + CRLF the `\n` still
                            // ends the string, so treating CRLF as one escape would miss a backtick.
                            let newline = matches!(bytes[i], b'\n' | b'\r');
                            i += 1;
                            if newline {
                                line_start = i;
                            }
                        }
                    } else if bytes[i] == b'\n' || bytes[i] == b'\r' {
                        break;
                    } else if bytes[i] == q {
                        i += 1;
                        break;
                    } else {
                        i += 1;
                    }
                }
            }
            b'[' => {
                if let Some((after_open, eqs)) = match_long_bracket_open(bytes, i) {
                    (i, line_start) = skip_long_bracket_body(bytes, after_open, eqs, line_start);
                } else {
                    i += 1;
                }
            }
            b'-' if i + 1 < len && bytes[i + 1] == b'-' => {
                i += 2;
                if i < len
                    && bytes[i] == b'['
                    && let Some((after_open, eqs)) = match_long_bracket_open(bytes, i)
                {
                    (i, line_start) = skip_long_bracket_body(bytes, after_open, eqs, line_start);
                    continue;
                }
                while i < len && bytes[i] != b'\n' && bytes[i] != b'\r' {
                    i += 1;
                }
            }
            b'`' => {
                let col = code[line_start..i].chars().count() + 1;
                cols.push(col);
                if cols.len() >= 2 {
                    break;
                }
                i += 1;
            }
            _ => i += 1,
        }
    }

    cols
}
