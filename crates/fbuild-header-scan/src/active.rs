//! Active-branch preprocessor filtering and lexical directive scanning.
//!
//! Tracks multi-line C/C++ lexical state (`Code`, `BlockComment`,
//! `RawString(delim)`) across logical lines so `#if` / `#ifdef` / `#ifndef` /
//! `#elif` / `#else` / `#endif` / `#define` / `#undef` inside block comments or
//! raw string literals are never parsed as preprocessor directives, while inline
//! block comments before, around, and inside directive lines are handled cleanly.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};

use crate::scanner::{
    is_digit_separator, is_horizontal_ws, parse_raw_string_open, raw_string_close_len,
};

/// Multi-line lexical state carried across logical line boundaries.
///
/// Line comments, regular string literals, and character literals never span an
/// unescaped newline after phase-2 line splicing, so only block comments and
/// C++ raw string literals persist across line boundaries.
#[derive(Debug, Clone, PartialEq, Eq)]
enum LexState {
    Code,
    BlockComment {
        /// Whether only horizontal whitespace and/or block comments preceded
        /// the `/*` that opened this comment on its starting line.
        opened_at_line_start: bool,
    },
    RawString(Vec<u8>),
}

/// Single-pass line-oriented lexical scanner for preprocessor directives.
struct LineLexer {
    state: LexState,
}

enum CodeStep<'a> {
    EndOfLine,
    Directive(Cow<'a, str>),
    StateChanged(usize),
}

impl LineLexer {
    fn new() -> Self {
        Self {
            state: LexState::Code,
        }
    }

    fn state(&self) -> &LexState {
        &self.state
    }

    /// Scan one logical line, updating `self.state` and returning the cleaned
    /// directive body (text after `#`, with inline comments stripped) when the
    /// line contains a real preprocessor directive.
    fn scan_line<'a>(&mut self, line: &'a str) -> Option<Cow<'a, str>> {
        let bytes = line.as_bytes();
        let end = line_content_end(line);
        let mut i = 0usize;
        let mut at_line_start = match &self.state {
            LexState::Code => true,
            LexState::BlockComment {
                opened_at_line_start,
            } => *opened_at_line_start,
            LexState::RawString(_) => false,
        };

        while i < end {
            match &self.state {
                LexState::BlockComment { .. } => {
                    let after = find_block_comment_end(bytes, i, end)?;
                    self.state = LexState::Code;
                    i = after;
                }
                LexState::RawString(delim) => {
                    let after = find_raw_string_end(bytes, i, end, delim)?;
                    self.state = LexState::Code;
                    at_line_start = false;
                    i = after;
                }
                LexState::Code => match self.scan_code_segment(line, i, end, &mut at_line_start) {
                    CodeStep::EndOfLine => return None,
                    CodeStep::Directive(dir) => return Some(dir),
                    CodeStep::StateChanged(next) => i = next,
                },
            }
        }
        None
    }

    fn scan_code_segment<'a>(
        &mut self,
        line: &'a str,
        mut i: usize,
        end: usize,
        at_line_start: &mut bool,
    ) -> CodeStep<'a> {
        let bytes = &line.as_bytes()[..end];
        while i < end {
            let b = bytes[i];
            if b == b'/' && i + 1 < end && bytes[i + 1] == b'/' {
                return CodeStep::EndOfLine;
            }
            if b == b'/' && i + 1 < end && bytes[i + 1] == b'*' {
                self.state = LexState::BlockComment {
                    opened_at_line_start: *at_line_start,
                };
                return CodeStep::StateChanged(i + 2);
            }
            if b == b'#' && *at_line_start {
                return CodeStep::Directive(self.scan_directive_body(line, i + 1, end));
            }
            if let Some(next) = self.try_enter_raw_string(bytes, i) {
                *at_line_start = false;
                return CodeStep::StateChanged(next);
            }
            if let Some(next) = try_skip_quoted(bytes, i, end) {
                *at_line_start = false;
                i = next;
                continue;
            }
            if !is_horizontal_ws(b) {
                *at_line_start = false;
            }
            i += 1;
        }
        CodeStep::EndOfLine
    }

    fn try_enter_raw_string(&mut self, bytes: &[u8], i: usize) -> Option<usize> {
        if !matches!(bytes[i], b'R' | b'L' | b'u' | b'U') {
            return None;
        }
        let (delim, body_start) = parse_raw_string_open(bytes, i)?;
        self.state = LexState::RawString(delim.to_vec());
        Some(body_start)
    }

    fn scan_directive_body<'a>(&mut self, line: &'a str, start: usize, end: usize) -> Cow<'a, str> {
        let bytes = &line.as_bytes()[..end];
        let mut i = start;
        let mut copy_from = start;
        let mut cleaned: Option<String> = None;

        while i < end {
            let b = bytes[i];
            if b == b'/' && i + 1 < end && bytes[i + 1] == b'/' {
                return finish_directive(line, start, copy_from, i, cleaned);
            }
            if b == b'/' && i + 1 < end && bytes[i + 1] == b'*' {
                let mut buf = cleaned.unwrap_or_else(|| String::with_capacity(end - start));
                buf.push_str(&line[copy_from..i]);
                buf.push(' ');
                if let Some(after) = find_block_comment_end(bytes, i + 2, end) {
                    cleaned = Some(buf);
                    i = after;
                    copy_from = after;
                    continue;
                }
                self.state = LexState::BlockComment {
                    opened_at_line_start: false,
                };
                return Cow::Owned(buf);
            }
            if let Some(next) = self.skip_directive_literal(bytes, i, end) {
                i = next;
                continue;
            }
            if !matches!(self.state, LexState::Code) {
                break;
            }
            i += 1;
        }
        finish_directive(line, start, copy_from, end, cleaned)
    }

    fn skip_directive_literal(&mut self, bytes: &[u8], i: usize, end: usize) -> Option<usize> {
        if matches!(bytes[i], b'R' | b'L' | b'u' | b'U') {
            if let Some((delim, body_start)) = parse_raw_string_open(bytes, i) {
                return match find_raw_string_end(bytes, body_start, end, delim) {
                    Some(after) => Some(after),
                    None => {
                        self.state = LexState::RawString(delim.to_vec());
                        None
                    }
                };
            }
        }
        try_skip_quoted(bytes, i, end)
    }
}

fn finish_directive<'a>(
    line: &'a str,
    start: usize,
    copy_from: usize,
    end: usize,
    cleaned: Option<String>,
) -> Cow<'a, str> {
    match cleaned {
        Some(mut s) => {
            s.push_str(&line[copy_from..end]);
            Cow::Owned(s)
        }
        None => Cow::Borrowed(&line[start..end]),
    }
}

fn line_content_end(line: &str) -> usize {
    let bytes = line.as_bytes();
    let mut end = bytes.len();
    if end > 0 && bytes[end - 1] == b'\n' {
        end -= 1;
    }
    if end > 0 && bytes[end - 1] == b'\r' {
        end -= 1;
    }
    end
}

fn find_block_comment_end(bytes: &[u8], start: usize, end: usize) -> Option<usize> {
    let mut i = start;
    while i + 1 < end {
        if bytes[i] == b'*' && bytes[i + 1] == b'/' {
            return Some(i + 2);
        }
        i += 1;
    }
    None
}

fn find_raw_string_end(bytes: &[u8], start: usize, end: usize, delim: &[u8]) -> Option<usize> {
    let mut i = start;
    while i < end {
        if let Some(close_len) = raw_string_close_len(&bytes[..end], i, delim) {
            return Some(i + close_len);
        }
        i += 1;
    }
    None
}

fn try_skip_quoted(bytes: &[u8], i: usize, end: usize) -> Option<usize> {
    let b = bytes[i];
    if b == b'"' {
        return Some(skip_quoted_literal(bytes, i, end, b'"'));
    }
    if b == b'\'' && !is_digit_separator(bytes, i) {
        return Some(skip_quoted_literal(bytes, i, end, b'\''));
    }
    None
}

fn skip_quoted_literal(bytes: &[u8], start: usize, end: usize, quote: u8) -> usize {
    let mut i = start + 1;
    while i < end {
        let b = bytes[i];
        if b == b'\\' && i + 1 < end {
            i += 2;
        } else if b == quote {
            return i + 1;
        } else {
            i += 1;
        }
    }
    end
}

/// Every macro name `#define`d in logical source `src`, ignoring block comments
/// and raw string literals while scanning all conditional branches.
pub(crate) fn defined_macro_names_logical(src: &str) -> Vec<String> {
    let mut lexer = LineLexer::new();
    let mut names = Vec::new();
    for line in src.split_inclusive('\n') {
        let Some(directive) = lexer.scan_line(line) else {
            continue;
        };
        let (name, rest) = split_directive(&directive);
        if name != "define" {
            continue;
        }
        let (macro_name, _) = split_directive(rest);
        let macro_name = macro_name.split('(').next().unwrap_or("");
        if !macro_name.is_empty() {
            names.push(macro_name.to_string());
        }
    }
    names
}

#[derive(Clone, Copy)]
struct Conditional {
    /// Whether lines were being kept when this conditional opened.
    parent_scan: bool,
    /// Whether `#define`s were being applied when this conditional opened.
    parent_define: bool,
    /// A branch of this group was decidably taken, so later `#elif`/`#else`
    /// arms are dead. Never set for an undecidable group.
    branch_taken: bool,
    /// The group's condition could not be decided, so every arm is scanned.
    unknown: bool,
}

/// Apply one branch decision to the scan/define state.
///
/// The two states are deliberately separate. Scanning is generous — the
/// scanner's contract is that false positives are acceptable and false
/// negatives are not — while `#define` application stays strict, because a
/// macro picked up from a branch that may not be compiled would go on to
/// decide *other* conditions wrongly.
fn apply_decision(decision: Decision, parent_scan: bool, parent_define: bool) -> (bool, bool) {
    match decision {
        Decision::True => (parent_scan, parent_define),
        // The LDF `#if 0` hint idiom: never compiled, so an include here is a
        // dependency declaration. Scanned, but its defines are not real.
        Decision::LiteralFalse => (parent_scan, false),
        Decision::False => (false, false),
        Decision::Unknown => (parent_scan, false),
    }
}

/// The name of this file's own include guard, if it has the standard shape.
///
/// A header that opens `#ifndef FOO_H` / `#define FOO_H` defines its own guard
/// macro, so `FOO_H` lands in the corpus-wide name set and the guard would
/// read as *undecidable* — which would switch off `#define` application for
/// the entire body of nearly every header in the project, and cascade into
/// every later guard in the same file. The guard is not really undecidable:
/// on the inclusion that matters it is not yet defined, so the body is taken.
fn self_include_guard(src: &str) -> Option<String> {
    let mut lexer = LineLexer::new();
    let mut first_guard: Option<String> = None;
    for line in src.split_inclusive('\n') {
        let Some(directive) = lexer.scan_line(line) else {
            continue;
        };
        let (name, rest) = split_directive(&directive);
        if name.is_empty() {
            continue;
        }
        match &first_guard {
            None => {
                if name != "ifndef" {
                    return None;
                }
                let guard = first_token(rest);
                if guard.is_empty() {
                    return None;
                }
                first_guard = Some(guard.to_string());
            }
            Some(guard) => {
                return if name == "define" && first_token(rest) == guard {
                    first_guard
                } else {
                    None
                };
            }
        }
    }
    None
}

struct ActiveEvaluator<'a> {
    self_guard: Option<String>,
    macros: &'a mut HashMap<String, String>,
    defined_somewhere: &'a HashSet<String>,
    stack: Vec<Conditional>,
    /// Keeps lines for the include scan.
    scan: bool,
    /// Gates `#define` / `#undef` mutation.
    active: bool,
}

impl<'a> ActiveEvaluator<'a> {
    fn new(
        self_guard: Option<String>,
        macros: &'a mut HashMap<String, String>,
        defined_somewhere: &'a HashSet<String>,
    ) -> Self {
        Self {
            self_guard,
            macros,
            defined_somewhere,
            stack: Vec::new(),
            scan: true,
            active: true,
        }
    }

    fn apply_directive(&mut self, directive: &str) -> bool {
        let (name, rest) = split_directive(directive);
        match name {
            "if" | "ifdef" | "ifndef" => {
                self.handle_open_branch(name, rest);
                false
            }
            "elif" => {
                self.handle_elif(rest);
                false
            }
            "else" => {
                self.handle_else();
                false
            }
            "endif" => {
                self.handle_endif();
                false
            }
            "define" if self.active => {
                let (macro_name, value) = split_directive(rest);
                if !macro_name.is_empty() && !macro_name.contains('(') {
                    self.macros
                        .insert(macro_name.to_string(), first_token(value).to_string());
                }
                false
            }
            "undef" if self.active => {
                self.macros.remove(first_token(rest));
                false
            }
            // A `#define`/`#undef` inside a branch that is only being scanned
            // speculatively must not reach the macro set. The directive line
            // itself is never include-bearing either.
            "define" | "undef" => false,
            _ => self.scan,
        }
    }

    fn handle_open_branch(&mut self, name: &str, rest: &str) {
        let mut decision = match name {
            "if" => eval_decision(rest, self.macros, self.defined_somewhere),
            // A bare `#ifdef X` is undecidable for the same reason `defined(X)`
            // is: the macro set is the command line, not the preprocessor's
            // running state.
            "ifdef" => decide_defined(
                self.macros,
                self.defined_somewhere,
                first_token(rest),
                false,
            ),
            _ => decide_defined(self.macros, self.defined_somewhere, first_token(rest), true),
        };
        // A file's own `#ifndef FOO_H` is taken on the inclusion that matters,
        // whatever the corpus says about `FOO_H`.
        if name == "ifndef"
            && self.self_guard.as_deref() == Some(first_token(rest))
            && !self.macros.contains_key(first_token(rest))
        {
            decision = Decision::True;
        }
        let (next_scan, next_active) = if self.scan {
            apply_decision(decision, self.scan, self.active)
        } else {
            (false, false)
        };
        self.stack.push(Conditional {
            parent_scan: self.scan,
            parent_define: self.active,
            branch_taken: self.scan && decision == Decision::True,
            unknown: self.scan && decision == Decision::Unknown,
        });
        self.scan = next_scan;
        self.active = next_active;
    }

    fn handle_elif(&mut self, rest: &str) {
        let Some(current) = self.stack.last_mut() else {
            return;
        };
        if current.unknown {
            // Undecidable group: every arm is scanned, none contributes defines.
            self.scan = current.parent_scan;
            self.active = false;
        } else if current.branch_taken {
            self.scan = false;
            self.active = false;
        } else {
            let decision = eval_decision(rest, self.macros, self.defined_somewhere);
            let (next_scan, next_active) =
                apply_decision(decision, current.parent_scan, current.parent_define);
            self.scan = next_scan;
            self.active = next_active;
            current.branch_taken |= decision == Decision::True;
            current.unknown |= decision == Decision::Unknown;
        }
    }

    fn handle_else(&mut self) {
        let Some(current) = self.stack.last_mut() else {
            return;
        };
        if current.unknown {
            self.scan = current.parent_scan;
            self.active = false;
        } else {
            self.scan = current.parent_scan && !current.branch_taken;
            self.active = current.parent_define && !current.branch_taken;
            current.branch_taken = true;
        }
    }

    fn handle_endif(&mut self) {
        if let Some(current) = self.stack.pop() {
            self.scan = current.parent_scan;
            self.active = current.parent_define;
        }
    }
}

/// Filter logical source down to active branches while preserving line numbers,
/// column offsets of kept lines, and lexical state continuity for `scan_logical`.
pub(crate) fn active_source(
    src: &str,
    macros: &mut HashMap<String, String>,
    defined_somewhere: &HashSet<String>,
) -> String {
    let mut eval = ActiveEvaluator::new(self_include_guard(src), macros, defined_somewhere);
    let mut lexer = LineLexer::new();
    let mut out_state = LexState::Code;
    let mut output = String::with_capacity(src.len());

    for line in src.split_inclusive('\n') {
        let directive = lexer.scan_line(line);
        let keep = match directive.as_deref() {
            Some(dir) => eval.apply_directive(dir),
            None => eval.scan,
        };
        let target_state = lexer.state();
        if keep {
            output.push_str(line);
            out_state = target_state.clone();
        } else {
            emit_dropped_line(
                &mut output,
                &mut out_state,
                target_state,
                line.ends_with('\n'),
            );
        }
    }
    output
}

/// Emit a dropped line while keeping `scan_logical`'s lexical state in lockstep
/// with `LineLexer` (so comments or raw strings opened/closed on dropped lines
/// never desync subsequent kept lines).
fn emit_dropped_line(
    output: &mut String,
    out_state: &mut LexState,
    target: &LexState,
    ends_with_newline: bool,
) {
    let same_kind = match (&*out_state, target) {
        (LexState::Code, LexState::Code)
        | (LexState::BlockComment { .. }, LexState::BlockComment { .. }) => true,
        (LexState::RawString(a), LexState::RawString(b)) => a == b,
        _ => false,
    };
    if !same_kind {
        match out_state {
            LexState::Code => {}
            LexState::BlockComment { .. } => output.push_str("*/"),
            LexState::RawString(delim) => {
                output.push(')');
                if let Ok(d) = std::str::from_utf8(delim) {
                    output.push_str(d);
                }
                output.push('"');
            }
        }
        match target {
            LexState::Code => {}
            LexState::BlockComment { .. } => output.push_str("/*"),
            LexState::RawString(delim) => {
                output.push_str("R\"");
                if let Ok(d) = std::str::from_utf8(delim) {
                    output.push_str(d);
                }
                output.push('(');
            }
        }
        *out_state = target.clone();
    }
    if ends_with_newline {
        output.push('\n');
    }
}

/// Decide an `#ifdef` / `#ifndef` against the available macro set.
///
/// Present means decidable. Absent means *unknown*, not false — see
/// [`Decision`].
fn decide_defined(
    macros: &HashMap<String, String>,
    defined_somewhere: &HashSet<String>,
    name: &str,
    negated: bool,
) -> Decision {
    if name.is_empty() {
        return Decision::LiteralFalse;
    }
    if macros.contains_key(name) {
        if negated {
            Decision::False
        } else {
            Decision::True
        }
    } else if defined_somewhere.contains(name) {
        Decision::Unknown
    } else if negated {
        Decision::True
    } else {
        Decision::False
    }
}

fn split_directive(input: &str) -> (&str, &str) {
    let trimmed = input.trim_start();
    let end = trimmed.find(char::is_whitespace).unwrap_or(trimmed.len());
    (&trimmed[..end], trimmed[end..].trim_start())
}

fn first_token(input: &str) -> &str {
    input
        .trim_start()
        .split(|c: char| c.is_whitespace() || matches!(c, '/' | '*'))
        .next()
        .unwrap_or("")
}

/// What a preprocessor condition evaluates to, given an incomplete macro set.
///
/// The third state is the point. `scan_active` is handed the *compiler
/// command line* only — macros a header defines are not threaded through the
/// walk, because the walker visits each file once, in BFS order, with a
/// shared cache, and that is not preprocessor order. So a guard like
/// `#if defined(FL_IS_SAMD21)` is not false; it is *unknown*, and the
/// difference matters: FastLED derives `FL_IS_SAMD21` several headers deep
/// from `-D__SAMD21G18A__`, and treating it as false made an include that is
/// genuinely compiled invisible to library selection
/// (FastLED/fbuild#1371).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Decision {
    True,
    /// Decidably false from the macros actually available.
    False,
    /// False, and reached without consulting a single macro — `#if 0`.
    ///
    /// Distinguished from [`Decision::False`] because an include inside a
    /// literal-false block cannot be there to be compiled. It is a dependency
    /// declaration: the PlatformIO LDF `#if 0` hint idiom.
    LiteralFalse,
    /// Referenced a macro that is not in the available set, so the branch
    /// cannot be decided.
    Unknown,
}

fn eval_decision(
    input: &str,
    macros: &HashMap<String, String>,
    defined_somewhere: &HashSet<String>,
) -> Decision {
    let mut parser = ConditionParser {
        input: input.as_bytes(),
        index: 0,
        macros,
        defined_somewhere,
        saw_unknown_macro: false,
        saw_any_macro: false,
    };
    let value = parser.parse_or();
    if parser.saw_unknown_macro {
        Decision::Unknown
    } else if value != 0 {
        Decision::True
    } else if parser.saw_any_macro {
        Decision::False
    } else {
        Decision::LiteralFalse
    }
}

struct ConditionParser<'a> {
    input: &'a [u8],
    index: usize,
    macros: &'a HashMap<String, String>,
    /// Every macro name `#define`d anywhere in the reachable source corpus.
    ///
    /// This is what separates "the project never defines this" from "the
    /// project defines this somewhere the walk could not thread to us". Only
    /// the second is undecidable; the first is honestly false, and treating
    /// it as unknown would select libraries behind branches that genuinely
    /// never compile.
    defined_somewhere: &'a HashSet<String>,
    /// Set when the expression consulted a macro that is not available, which
    /// makes the whole condition undecidable rather than false.
    saw_unknown_macro: bool,
    /// Set when the expression consulted any macro at all, which separates
    /// `#if 0` from a guard that happened to evaluate to zero.
    saw_any_macro: bool,
}

impl<'a> ConditionParser<'a> {
    /// `||`, where a decidably-true operand settles the result.
    ///
    /// Unknown-ness has to combine per operand rather than globally, or one
    /// unseeable macro poisons an expression another term already decided.
    /// `defined(OPT_IN) && FL_HAS_INCLUDE(<X.h>)` is the case that matters:
    /// when nothing defines `OPT_IN` the guard is *false*, whatever the
    /// undecidable half says, and treating the whole thing as unknown would
    /// select a library the build never compiles (FastLED/fbuild#1337).
    fn parse_or(&mut self) -> i64 {
        let outer = self.saw_unknown_macro;
        self.saw_unknown_macro = false;
        let mut value = self.parse_and();
        let mut unknown = self.saw_unknown_macro;
        while self.consume(b"||") {
            self.saw_unknown_macro = false;
            let rhs = self.parse_and();
            let rhs_unknown = self.saw_unknown_macro;
            let lhs_true = !unknown && value != 0;
            let rhs_true = !rhs_unknown && rhs != 0;
            if lhs_true || rhs_true {
                value = 1;
                unknown = false;
            } else {
                unknown = unknown || rhs_unknown;
                value = i64::from(value != 0 || rhs != 0);
            }
        }
        self.saw_unknown_macro = outer || unknown;
        value
    }

    /// `&&`, where a decidably-false operand settles the result.
    fn parse_and(&mut self) -> i64 {
        let outer = self.saw_unknown_macro;
        self.saw_unknown_macro = false;
        let mut value = self.parse_equality();
        let mut unknown = self.saw_unknown_macro;
        while self.consume(b"&&") {
            self.saw_unknown_macro = false;
            let rhs = self.parse_equality();
            let rhs_unknown = self.saw_unknown_macro;
            let lhs_false = !unknown && value == 0;
            let rhs_false = !rhs_unknown && rhs == 0;
            if lhs_false || rhs_false {
                value = 0;
                unknown = false;
            } else {
                unknown = unknown || rhs_unknown;
                value = i64::from(value != 0 && rhs != 0);
            }
        }
        self.saw_unknown_macro = outer || unknown;
        value
    }

    fn parse_equality(&mut self) -> i64 {
        let mut value = self.parse_comparison();
        loop {
            if self.consume(b"==") {
                value = i64::from(value == self.parse_comparison());
            } else if self.consume(b"!=") {
                value = i64::from(value != self.parse_comparison());
            } else {
                return value;
            }
        }
    }

    fn parse_comparison(&mut self) -> i64 {
        let mut value = self.parse_unary();
        loop {
            if self.consume(b">=") {
                value = i64::from(value >= self.parse_unary());
            } else if self.consume(b"<=") {
                value = i64::from(value <= self.parse_unary());
            } else if self.consume(b">") {
                value = i64::from(value > self.parse_unary());
            } else if self.consume(b"<") {
                value = i64::from(value < self.parse_unary());
            } else {
                return value;
            }
        }
    }

    fn parse_unary(&mut self) -> i64 {
        if self.consume(b"!") {
            return i64::from(self.parse_unary() == 0);
        }
        if self.consume(b"(") {
            let value = self.parse_or();
            self.consume(b")");
            return value;
        }
        let token = self.token();
        if token == "defined" {
            self.consume(b"(");
            let name = self.token();
            self.consume(b")");
            self.saw_any_macro = true;
            if !self.macros.contains_key(name) && self.defined_somewhere.contains(name) {
                self.saw_unknown_macro = true;
            }
            return i64::from(self.macros.contains_key(name));
        }
        if let Some(value) = parse_number(token) {
            return value;
        }
        if token.is_empty() {
            return 0;
        }
        // `__has_include(<X.h>)` is a compiler builtin: nothing `#define`s it,
        // so the corpus set can never settle it, and answering "false" is how
        // an include the compiler *does* take became invisible
        // (FastLED/fbuild#1337). Undecidable is the honest answer — the arm is
        // scanned, and the walker's own header resolution then decides, which
        // is the same question `__has_include` asks.
        if token == "__has_include" {
            self.skip_balanced_parens();
            self.saw_any_macro = true;
            self.saw_unknown_macro = true;
            return 0;
        }
        // A function-like macro invocation: consume its argument list so a
        // `<` inside it is not mistaken for a comparison operator.
        self.skip_balanced_parens();
        self.saw_any_macro = true;
        match self.macros.get(token).and_then(|value| parse_number(value)) {
            Some(value) => value,
            None => {
                if self.defined_somewhere.contains(token) {
                    self.saw_unknown_macro = true;
                }
                0
            }
        }
    }

    /// Consume a balanced `( ... )` group if one starts here.
    ///
    /// Used after an identifier so a function-like macro's arguments do not
    /// leak into the expression grammar — `FL_HAS_INCLUDE(<SPI.h>)` would
    /// otherwise leave `<SPI.h>` behind and the `<` would parse as a
    /// less-than.
    fn skip_balanced_parens(&mut self) {
        self.skip_ws();
        if self.index >= self.input.len() || self.input[self.index] != b'(' {
            return;
        }
        let mut depth = 0usize;
        while self.index < self.input.len() {
            match self.input[self.index] {
                b'(' => depth += 1,
                b')' => {
                    depth -= 1;
                    self.index += 1;
                    if depth == 0 {
                        return;
                    }
                    continue;
                }
                _ => {}
            }
            self.index += 1;
        }
    }

    fn consume(&mut self, expected: &[u8]) -> bool {
        self.skip_ws();
        if self.input[self.index..].starts_with(expected) {
            self.index += expected.len();
            true
        } else {
            false
        }
    }

    fn token(&mut self) -> &'a str {
        self.skip_ws();
        let start = self.index;
        while self.index < self.input.len()
            && (self.input[self.index].is_ascii_alphanumeric() || self.input[self.index] == b'_')
        {
            self.index += 1;
        }
        std::str::from_utf8(&self.input[start..self.index]).unwrap_or("")
    }

    fn skip_ws(&mut self) {
        while self.index < self.input.len() && self.input[self.index].is_ascii_whitespace() {
            self.index += 1;
        }
    }
}

fn parse_number(value: &str) -> Option<i64> {
    let value = value.trim_end_matches(['u', 'U', 'l', 'L']);
    if let Some(hex) = value
        .strip_prefix("0x")
        .or_else(|| value.strip_prefix("0X"))
    {
        i64::from_str_radix(hex, 16).ok()
    } else {
        value.parse().ok()
    }
}
