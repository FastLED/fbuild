//! Line-oriented C/C++ `#include` scanner.
//!
//! Tokenizes source byte-by-byte while tracking whether we are inside a line
//! comment, block comment, string literal, raw string literal, or character
//! literal. `#include` directives are recognized only in normal code state.
//! [`scan`] preserves the legacy behavior and scans every conditional branch;
//! [`scan_active`] evaluates active branches for LDF selection.
//! Both branches of `#if` / `#ifdef` are scanned (we do not evaluate
//! preprocessor conditionals — false positives are acceptable, false negatives
//! are not) when using `scan`.

use std::collections::{HashMap, HashSet};

use crate::active::{
    active_source, defined_macro_definitions_logical, defined_macro_names_logical,
};
use crate::condition::parse_integer_literal;

/// Whether an include used `<...>` (system / search-path) or `"..."` (quoted /
/// same-directory-first).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum IncludeKind {
    Quoted,
    Angled,
}

/// Position of an `#include` directive within the source. Lines and columns
/// are 1-based.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Span {
    pub line: u32,
    pub col: u32,
}

/// One `#include` directive extracted from source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IncludeRef {
    pub path: String,
    pub kind: IncludeKind,
    pub span: Span,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Code,
    LineComment,
    /// Inside `/* ... */` — remembers whether only whitespace and/or block
    /// comments preceded the `/*` on its starting line, so the comment closes
    /// back into "still at line start in code" (C++ translation phase 3 turns a
    /// comment into a single space). Mirrors `active::LexState`.
    BlockComment {
        opened_at_line_start: bool,
    },
    /// Inside `"..."` — `\` escapes the next byte.
    StringLit,
    /// Inside `'...'` — `\` escapes the next byte.
    CharLit,
    /// Inside `R"DELIM(...)DELIM"` — terminated only by `)DELIM"`.
    RawString,
}

/// Extract every `#include` directive from `src`. Pure function; no I/O.
pub fn scan(src: &str) -> Vec<IncludeRef> {
    let source = LogicalSource::new(src);
    source.restore_spans(scan_logical(&source.text))
}

/// C/C++ phase-two line splicing, shared by textual and active scans so
/// dependency-cache validation observes the same includes as the resolver.
struct LogicalSource<'a> {
    text: std::borrow::Cow<'a, str>,
    original: &'a str,
    // (logical byte offset, cumulative removed bytes), in source order.
    removed: Vec<(usize, usize)>,
}

impl<'a> LogicalSource<'a> {
    fn new(original: &'a str) -> Self {
        if !original.contains("\\\n") && !original.contains("\\\r\n") {
            return Self {
                text: std::borrow::Cow::Borrowed(original),
                original,
                removed: Vec::new(),
            };
        }
        let mut text = String::with_capacity(original.len());
        let mut removed = Vec::new();
        let mut cursor = 0;
        for (offset, _) in original.match_indices('\\') {
            let suffix = &original[offset..];
            let width = if suffix.starts_with("\\\r\n") {
                3
            } else if suffix.starts_with("\\\n") {
                2
            } else {
                continue;
            };
            text.push_str(&original[cursor..offset]);
            cursor = offset + width;
            removed.push((text.len(), cursor - text.len()));
        }
        text.push_str(&original[cursor..]);
        Self {
            text: text.into(),
            original,
            removed,
        }
    }

    fn restore_spans(&self, mut refs: Vec<IncludeRef>) -> Vec<IncludeRef> {
        if self.removed.is_empty() {
            return refs;
        }
        let starts = |text: &str| -> Vec<usize> {
            std::iter::once(0)
                .chain(text.match_indices('\n').map(|(offset, _)| offset + 1))
                .collect()
        };
        let logical_lines = starts(&self.text);
        let original_lines = starts(self.original);
        for reference in &mut refs {
            let logical =
                logical_lines[reference.span.line as usize - 1] + reference.span.col as usize - 1;
            let run = self
                .removed
                .partition_point(|(offset, _)| *offset <= logical);
            let original = logical + if run == 0 { 0 } else { self.removed[run - 1].1 };
            let line = original_lines.partition_point(|offset| *offset <= original) - 1;
            reference.span = Span {
                line: (line + 1) as u32,
                col: (original - original_lines[line] + 1) as u32,
            };
        }
        refs
    }
}

#[expect(clippy::too_many_lines, reason = "baseline, zackees/ci.yml#229")]
fn scan_logical(src: &str) -> Vec<IncludeRef> {
    let bytes = src.as_bytes();
    let mut out = Vec::new();
    let mut state = State::Code;
    let mut raw_delim: Vec<u8> = Vec::new();
    let mut i = 0usize;
    let mut line: u32 = 1;
    let mut line_start: usize = 0;
    let mut at_line_start_in_code = true;

    while i < bytes.len() {
        let b = bytes[i];

        if b == b'\n' {
            if matches!(
                state,
                State::LineComment | State::CharLit | State::StringLit
            ) {
                state = State::Code;
            }
            line += 1;
            line_start = i + 1;
            at_line_start_in_code = match state {
                State::Code => true,
                State::BlockComment {
                    opened_at_line_start,
                } => opened_at_line_start,
                _ => false,
            };
            i += 1;
            continue;
        }

        match state {
            State::LineComment => {
                i += 1;
            }
            State::BlockComment {
                opened_at_line_start,
            } => {
                if b == b'*' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
                    state = State::Code;
                    at_line_start_in_code = opened_at_line_start;
                    i += 2;
                } else {
                    i += 1;
                }
            }
            State::StringLit => {
                if b == b'\\' && i + 1 < bytes.len() && bytes[i + 1] != b'\n' {
                    i += 2;
                } else if b == b'"' {
                    state = State::Code;
                    i += 1;
                } else {
                    i += 1;
                }
            }
            State::CharLit => {
                if b == b'\\' && i + 1 < bytes.len() && bytes[i + 1] != b'\n' {
                    i += 2;
                } else if b == b'\'' {
                    state = State::Code;
                    i += 1;
                } else {
                    i += 1;
                }
            }
            State::RawString => {
                if let Some(close_len) = raw_string_close_len(bytes, i, &raw_delim) {
                    state = State::Code;
                    raw_delim.clear();
                    i += close_len;
                    continue;
                }
                i += 1;
            }
            State::Code => {
                if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
                    state = State::LineComment;
                    i += 2;
                    at_line_start_in_code = false;
                    continue;
                }
                if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
                    state = State::BlockComment {
                        opened_at_line_start: at_line_start_in_code,
                    };
                    i += 2;
                    continue;
                }
                if matches!(b, b'R' | b'L' | b'u' | b'U') {
                    if let Some((delim, body_start)) = parse_raw_string_open(bytes, i) {
                        raw_delim.clear();
                        raw_delim.extend_from_slice(delim);
                        state = State::RawString;
                        i = body_start;
                        at_line_start_in_code = false;
                        continue;
                    }
                }
                if b == b'"' {
                    state = State::StringLit;
                    i += 1;
                    at_line_start_in_code = false;
                    continue;
                }
                if b == b'\'' && !is_digit_separator(bytes, i) {
                    state = State::CharLit;
                    i += 1;
                    at_line_start_in_code = false;
                    continue;
                }
                if b == b'#' && at_line_start_in_code {
                    if let Some((inc, consumed)) = try_parse_include(bytes, i, line, line_start) {
                        out.push(inc);
                        i += consumed;
                        at_line_start_in_code = false;
                        continue;
                    }
                }
                if !is_horizontal_ws(b) {
                    at_line_start_in_code = false;
                }
                i += 1;
            }
        }
    }

    out
}

/// Extract includes reachable through active preprocessor branches.
///
/// Every macro name the reachable corpus `#define`s, plus the value of those
/// whose every textual definition agrees on one integer literal.
///
/// A *name* alone leaves a guard undecidable: the walker visits each file once
/// in BFS order, which is not preprocessor order, so a header-defined macro
/// cannot be threaded to the guard that reads it (see [`Decision`]). A *value*
/// that every definition agrees on is a different claim — there is no
/// conflicting definition anywhere in the corpus to flip it, so the guard is
/// decidable and the false-positive scan can be pruned (FastLED/fbuild#2426).
/// A name defined with two different bodies stays a name only.
#[derive(Debug, Default, Clone)]
pub struct DefinedMacros {
    names: HashSet<String>,
    literals: HashMap<String, i64>,
}

impl DefinedMacros {
    /// Collect `(name, body)` pairs, keeping only unanimously literal values.
    pub fn from_definitions(defs: impl IntoIterator<Item = (String, String)>) -> Self {
        let mut names = HashSet::new();
        let mut agreed: HashMap<String, Option<i64>> = HashMap::new();
        let mut conflicted: HashSet<String> = HashSet::new();
        for (name, body) in defs {
            let value = parse_integer_literal(&body);
            match agreed.get(&name) {
                None => {
                    agreed.insert(name.clone(), value);
                }
                Some(previous) if *previous == value => {}
                Some(_) => {
                    conflicted.insert(name.clone());
                }
            }
            names.insert(name);
        }
        let literals = agreed
            .into_iter()
            .filter(|(name, _)| !conflicted.contains(name))
            .filter_map(|(name, value)| value.map(|value| (name, value)))
            .collect();
        Self { names, literals }
    }

    /// Names only, for callers that need the undecidable-name set alone.
    pub fn from_names(names: HashSet<String>) -> Self {
        Self {
            names,
            literals: HashMap::new(),
        }
    }

    pub fn contains(&self, name: &str) -> bool {
        self.names.contains(name)
    }

    /// The agreed literal value of `name`, when the whole corpus agrees.
    pub fn literal(&self, name: &str) -> Option<i64> {
        self.literals.get(name).copied()
    }

    pub fn names(&self) -> &HashSet<String> {
        &self.names
    }
}

/// `defines` represents the compiler command line. Macros introduced by an
/// active `#define` in the same file apply to subsequent lines, matching the
/// part of preprocessing relevant to library discovery.
pub fn scan_active(src: &str, defines: &HashMap<String, String>) -> Vec<IncludeRef> {
    scan_active_with_known(src, defines, &DefinedMacros::default())
}

/// [`scan_active`] told which macro names the wider corpus defines.
///
/// `defined_somewhere` is the union of every `#define`d name reachable from
/// the seeds. A guard on a name in that set cannot be decided from the
/// compiler command line alone, so every arm is scanned; a guard on a name
/// nobody defines is honestly false and stays pruned (FastLED/fbuild#1371).
pub fn scan_active_with_known(
    src: &str,
    defines: &HashMap<String, String>,
    defined_somewhere: &DefinedMacros,
) -> Vec<IncludeRef> {
    let source = LogicalSource::new(src);
    let mut macros = defines.clone();
    source.restore_spans(scan_logical(&active_source(
        &source.text,
        &mut macros,
        defined_somewhere,
    )))
}

/// Every macro name this source `#define`s, in any branch.
///
/// Deliberately textual: the point is to know what the corpus *could* define,
/// so conditionals must not filter it. Directives inside block comments and
/// raw string literals are ignored.
/// Every `(name, body)` a source `#define`s, in any branch.
pub fn defined_macro_definitions(src: &str) -> Vec<(String, String)> {
    let source = LogicalSource::new(src);
    defined_macro_definitions_logical(&source.text)
}

pub fn defined_macro_names(src: &str) -> Vec<String> {
    let source = LogicalSource::new(src);
    defined_macro_names_logical(&source.text)
}

/// Return `defines` plus macros declared in active branches of `src`.
///
/// The LDF uses this for sketch translation units so a sketch-local feature
/// define remains visible when its included headers are scanned.
pub fn active_defines(src: &str, defines: &HashMap<String, String>) -> HashMap<String, String> {
    active_defines_with_known(src, defines, &DefinedMacros::default())
}

/// Return active source-local defines while treating macros defined elsewhere
/// in the reachable corpus as undecidable.
pub fn active_defines_with_known(
    src: &str,
    defines: &HashMap<String, String>,
    defined_somewhere: &DefinedMacros,
) -> HashMap<String, String> {
    let source = LogicalSource::new(src);
    let mut macros = defines.clone();
    let _ = active_source(&source.text, &mut macros, defined_somewhere);
    macros
}

pub(crate) fn is_horizontal_ws(b: u8) -> bool {
    b == b' ' || b == b'\t' || b == b'\r'
}

/// Return `true` when `bytes[i]` (`'`) is a C++14 digit separator inside a
/// numeric literal (e.g. `115'200`, `0xFF'00`, `0b1010'0101`, `3.141'592`,
/// `.5'0`, `1e+1'0`) rather than the opening quote of a character literal
/// (including prefixed forms `L'x'`, `u'x'`, `U'x'`, `u8'x'`).
pub(crate) fn is_digit_separator(bytes: &[u8], i: usize) -> bool {
    if i == 0 || i + 1 >= bytes.len() {
        return false;
    }
    if !bytes[i - 1].is_ascii_hexdigit() || !bytes[i + 1].is_ascii_hexdigit() {
        return false;
    }
    // Walk back to the start of the enclosing token/pp-number fragment.
    // Signed exponents (`1e+1'0`, `0x1.fp-1'0`) always begin with a digit
    // right after `+`/`-`, so stopping at `+`/`-` still lands on a digit
    // without misclassifying `size+1'000` as an identifier.
    let mut k = i - 1;
    while k > 0 {
        let prev = bytes[k - 1];
        if prev.is_ascii_alphanumeric() || prev == b'_' || prev == b'\'' || prev == b'.' {
            k -= 1;
        } else {
            break;
        }
    }
    bytes[k].is_ascii_digit() || (bytes[k] == b'.' && k + 1 < i && bytes[k + 1].is_ascii_digit())
}

/// Recognise `R"`, `LR"`, `uR"`, `UR"`, `u8R"` raw-string openers at `bytes[i]`.
///
/// Returns `Some((delim, body_start))` where `delim` is the delimiter slice
/// between `"` and `(` and `body_start` is the index immediately after `(`.
pub(crate) fn parse_raw_string_open(bytes: &[u8], i: usize) -> Option<(&[u8], usize)> {
    if i >= bytes.len() {
        return None;
    }
    let prev_is_ident_continuation =
        i > 0 && (bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_');
    if prev_is_ident_continuation {
        return None;
    }
    let mut j = i;
    if bytes[j] == b'u' && j + 1 < bytes.len() && bytes[j + 1] == b'8' {
        j += 2;
    } else if matches!(bytes[j], b'L' | b'u' | b'U') {
        j += 1;
    }
    if j >= bytes.len() || bytes[j] != b'R' {
        return None;
    }
    j += 1;
    if j >= bytes.len() || bytes[j] != b'"' {
        return None;
    }
    let after_quote = j + 1;
    let mut k = after_quote;
    while k < bytes.len() && bytes[k] != b'(' && bytes[k] != b'\n' && bytes[k] != b'"' {
        k += 1;
    }
    if k < bytes.len() && bytes[k] == b'(' {
        Some((&bytes[after_quote..k], k + 1))
    } else {
        None
    }
}

/// If `bytes[i..]` begins with `)delim"`, return its total byte length.
pub(crate) fn raw_string_close_len(bytes: &[u8], i: usize, delim: &[u8]) -> Option<usize> {
    if bytes.get(i) != Some(&b')') {
        return None;
    }
    let close_len = delim.len() + 2;
    if i + close_len <= bytes.len()
        && &bytes[i + 1..i + 1 + delim.len()] == delim
        && bytes[i + close_len - 1] == b'"'
    {
        Some(close_len)
    } else {
        None
    }
}

/// Skip horizontal whitespace and single-line `/* ... */` comments.
///
/// C++ translation phase 3 replaces a comment with a single space, so
/// `# /* c */ include <x.h>` and `#include /* c */ <x.h>` are valid directives
/// (FastLED/fbuild#2350). A comment containing a newline is deliberately not
/// skipped: this scanner tracks `line`/`line_start` in its caller and a
/// directive never spans a logical line.
fn skip_directive_blanks(bytes: &[u8], mut p: usize) -> usize {
    loop {
        while p < bytes.len() && is_horizontal_ws(bytes[p]) {
            p += 1;
        }
        if p + 1 >= bytes.len() || bytes[p] != b'/' || bytes[p + 1] != b'*' {
            return p;
        }
        let mut k = p + 2;
        let mut after_close = None;
        while k + 1 < bytes.len() {
            if bytes[k] == b'\n' {
                return p;
            }
            if bytes[k] == b'*' && bytes[k + 1] == b'/' {
                after_close = Some(k + 2);
                break;
            }
            k += 1;
        }
        match after_close {
            Some(after) => p = after,
            None => return p,
        }
    }
}

/// Try to parse a `#include` directive starting at `bytes[hash_pos] = '#'`.
/// Returns `(IncludeRef, bytes_consumed_from_hash_pos)` or `None` if this is
/// some other preprocessor directive.
fn try_parse_include(
    bytes: &[u8],
    hash_pos: usize,
    line: u32,
    line_start: usize,
) -> Option<(IncludeRef, usize)> {
    let mut p = skip_directive_blanks(bytes, hash_pos + 1);
    if p + 7 > bytes.len() || &bytes[p..p + 7] != b"include" {
        return None;
    }
    p = skip_directive_blanks(bytes, p + 7);
    if p >= bytes.len() {
        return None;
    }
    let (open, close, kind) = match bytes[p] {
        b'<' => (b'<', b'>', IncludeKind::Angled),
        b'"' => (b'"', b'"', IncludeKind::Quoted),
        _ => return None,
    };
    let _ = open;
    p += 1;
    let path_start = p;
    while p < bytes.len() && bytes[p] != close && bytes[p] != b'\n' {
        p += 1;
    }
    if p >= bytes.len() || bytes[p] != close {
        return None;
    }
    let path = match std::str::from_utf8(&bytes[path_start..p]) {
        Ok(s) => s.to_string(),
        Err(_) => return None,
    };
    p += 1;
    let col = (hash_pos - line_start + 1) as u32;
    Some((
        IncludeRef {
            path,
            kind,
            span: Span { line, col },
        },
        p - hash_pos,
    ))
}

#[cfg(test)]
#[path = "scanner_tests.rs"]
mod tests;
