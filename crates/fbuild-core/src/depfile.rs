//! GNU Make depfile parsing shared by the compile and library rebuild checks.
//!
//! A GCC `-MMD` depfile looks like:
//!
//! ```text
//! obj/main.o: src/main.c /tmp/My\ Project/inc/cfg.h \
//!  /usr/include/stdio.h
//! ```
//!
//! The quoting rules that matter here are Make's, not the shell's:
//!
//! - `\ ` (and `\` + tab) is an escaped space inside a path,
//! - a trailing `\` before the newline continues the rule on the next line,
//! - `$$` is a literal `$`,
//! - everything after the first rule separator (`:`) is the prerequisite list.
//!
//! Splitting on whitespace *before* unescaping (the pre-#2310 behaviour) can
//! never work: `split_whitespace()` breaks `/tmp/My\ Project/inc/cfg.h` at the
//! escaped space, so the unescape step has nothing left to rejoin and every
//! rebuild of a project living under a path with spaces recompiles from
//! scratch.
//!
//! Backslashes that precede anything else are left alone on purpose: a Windows
//! prerequisite may be spelled `C:\work\inc\a.h`, and GNU Make does not treat
//! `\i` as an escape, so collapsing runs of backslashes would corrupt it.

/// Parse the prerequisite paths out of a GNU Make depfile.
///
/// Returns the prerequisite tokens with Make's escaping already resolved. The
/// rule target (the part before the separator) is skipped; a depfile with no
/// separator at all is tokenized whole, matching the historical behaviour.
pub fn parse_dependencies(contents: &str) -> Vec<String> {
    let start = prerequisites_start(contents);
    tokenize(&contents[start..])
}

/// Byte offset of the first byte after the rule separator (`:`) that is
/// followed by whitespace or the end of input.
fn prerequisites_start(contents: &str) -> usize {
    let bytes = contents.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => {
                // Escaped character: never a separator, and never a target colon.
                i += 2;
                continue;
            }
            b':' if bytes.get(i + 1).is_none_or(u8::is_ascii_whitespace) => {
                return i + 1;
            }
            _ => i += 1,
        }
    }
    0
}

/// Split a prerequisite list into paths, honouring Make's escapes.
fn tokenize(source: &str) -> Vec<String> {
    let mut paths = Vec::new();
    let mut current = String::new();
    let mut chars = source.chars().peekable();

    while let Some(ch) = chars.next() {
        match ch {
            '\\' => {
                let mut backslashes = 1;
                while chars.next_if_eq(&'\\').is_some() {
                    backslashes += 1;
                }
                match chars.peek().copied() {
                    Some(space @ (' ' | '\t')) => {
                        current.extend(std::iter::repeat_n('\\', backslashes / 2));
                        chars.next();
                        if backslashes.is_multiple_of(2) {
                            flush(&mut current, &mut paths);
                        } else {
                            current.push(space);
                        }
                    }
                    Some(escaped @ ('#' | ':')) => {
                        current.extend(std::iter::repeat_n('\\', backslashes - 1));
                        chars.next();
                        current.push(escaped);
                    }
                    Some('\n' | '\r') => {
                        current.extend(std::iter::repeat_n('\\', backslashes - 1));
                        if chars.next() == Some('\r') {
                            chars.next_if_eq(&'\n');
                        }
                        flush(&mut current, &mut paths);
                    }
                    _ => current.extend(std::iter::repeat_n('\\', backslashes)),
                }
            }
            '$' if chars.peek() == Some(&'$') => {
                chars.next();
                current.push('$');
            }
            c if c.is_ascii_whitespace() => flush(&mut current, &mut paths),
            c => current.push(c),
        }
    }

    flush(&mut current, &mut paths);
    paths
}

fn flush(current: &mut String, paths: &mut Vec<String>) {
    if !current.is_empty() {
        paths.push(std::mem::take(current));
    }
}

#[cfg(test)]
#[path = "depfile_tests.rs"]
mod tests;
