//! Value-string helpers: inline-comment stripping, flag tokenization,
//! and multi-value list parsing.

/// Strip inline comments (` ; comment`, ` # comment`, `\t; comment`, or `\t# comment`).
///
/// Tracks single- and double-quoted strings (honoring backslash escapes inside
/// quotes) so `#` and `;` inside quoted values are preserved, and requires
/// preceding horizontal whitespace (`' '` or `'\t'`) so tokens like
/// `#include <foo>` or `https://example.com#v1` are untouched.
pub(super) fn strip_inline_comment(s: &str) -> String {
    let mut quote: Option<char> = None;
    let mut prev_is_ws = false;
    let mut chars = s.char_indices().peekable();

    while let Some((idx, c)) = chars.next() {
        match quote {
            Some(q) => {
                if c == '\\' {
                    // Honor backslash escapes inside quotes (e.g. `\"`, `\'`, `\\`).
                    chars.next();
                } else if c == q {
                    quote = None;
                }
                prev_is_ws = false;
            }
            None => {
                if c == '\\' && matches!(chars.peek(), Some(&(_, '"' | '\''))) {
                    // Bare escaped quote (e.g. `-DFOO=\"Bar\"`) does not open a quoted span.
                    chars.next();
                    prev_is_ws = false;
                } else if c == '"' || c == '\'' {
                    quote = Some(c);
                    prev_is_ws = false;
                } else if prev_is_ws && (c == ';' || c == '#') {
                    return s[..idx].trim().to_string();
                } else {
                    prev_is_ws = c == ' ' || c == '\t';
                }
            }
        }
    }

    s.trim().to_string()
}

/// Parse build flags string into a list.
///
/// Handles:
/// - Space-separated flags: `-DFOO -DBAR`
/// - Multi-line: one flag per line
/// - `-D FLAG` → `-DFLAG` normalization
/// - Preserves arguments for `-include`, `-I`, `-L`, etc.
/// - Consumes the INI shell-quoting layer (FastLED/fbuild#947): quote
///   delimiters group and are stripped, and `\"` (outside single quotes)
///   is an escaped literal `"`. PlatformIO feeds `build_flags` through
///   Python `shlex`, so `-DNAME="\"Demo\""` must emerge here as the
///   single direct-exec argv element `-DNAME="Demo"`. Backslashes not
///   escaping a double quote stay literal (Windows paths) — the one
///   deliberate divergence from POSIX shlex.
pub fn parse_flags(flags_str: &str) -> Vec<String> {
    let result = tokenize_flags(flags_str);

    // Normalize `-D FLAG` → `-DFLAG`
    let mut normalized = Vec::new();
    let mut i = 0;
    while i < result.len() {
        if result[i] == "-D" && i + 1 < result.len() {
            normalized.push(format!("-D{}", result[i + 1]));
            i += 2;
        } else {
            normalized.push(result[i].clone());
            i += 1;
        }
    }

    normalized
}

/// Parse an `upload_flags` / `PLATFORMIO_UPLOAD_FLAGS` string into a list.
///
/// Same shell-quoting tokenizer as [`parse_flags`] but WITHOUT the build-flag
/// `-D FLAG` → `-DFLAG` normalization: for a flasher, `-D` is a standalone
/// option (avrdude: disable automatic chip erase), so `-D -V` must stay two
/// arguments (FastLED/fbuild#2335).
pub fn parse_upload_flags(flags_str: &str) -> Vec<String> {
    tokenize_flags(flags_str)
}

/// Shell-quote-aware tokenizer shared by the flag parsers.
fn tokenize_flags(flags_str: &str) -> Vec<String> {
    let mut result = Vec::new();

    for line in flags_str.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        let mut chars = trimmed.chars().peekable();
        let mut current = String::new();
        let mut in_quotes = false;
        let mut quote_char = ' ';

        while let Some(c) = chars.next() {
            match c {
                '\\' if chars.peek() == Some(&'"') && !(in_quotes && quote_char == '\'') => {
                    chars.next();
                    current.push('"');
                }
                '"' | '\'' if !in_quotes => {
                    in_quotes = true;
                    quote_char = c;
                }
                c if in_quotes && c == quote_char => {
                    in_quotes = false;
                }
                ' ' | '\t' if !in_quotes => {
                    if !current.is_empty() {
                        result.push(current.clone());
                        current.clear();
                    }
                }
                _ => {
                    current.push(c);
                }
            }
        }

        if !current.is_empty() {
            result.push(current);
        }
    }

    result
}

/// Parse library dependencies from a multi-line or comma-separated string.
pub(super) fn parse_lib_deps(deps_str: &str) -> Vec<String> {
    let mut result = Vec::new();

    for line in deps_str.lines() {
        for dep in line.split(',') {
            let trimmed = dep.trim();
            if !trimmed.is_empty() {
                result.push(trimmed.to_string());
            }
        }
    }

    result
}

/// Parse a `PATH`-style list of paths from `PLATFORMIO_LIB_EXTRA_DIRS`.
pub(super) fn parse_path_list(paths_str: &str) -> Vec<String> {
    let separator = fbuild_core::platform::host::path_list_separator();
    let mut result = Vec::new();

    for line in paths_str.lines() {
        for path in line.split(separator) {
            let cleaned = strip_inline_comment(path);
            if !cleaned.is_empty() {
                result.push(cleaned);
            }
        }
    }

    result
}

/// Parse a generic multi-value option from a multi-line or comma-separated string.
pub(super) fn parse_list_values(value: &str) -> Vec<String> {
    let mut result = Vec::new();

    for line in value.lines() {
        for item in line.split(',') {
            let trimmed = item.trim();
            if !trimmed.is_empty() {
                result.push(trimmed.to_string());
            }
        }
    }

    result
}
