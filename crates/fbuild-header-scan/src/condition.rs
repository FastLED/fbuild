//! C/C++ preprocessor `#if` / `#elif` constant-expression evaluator.
//!
//! Evaluates standard integer constant expressions in C operator precedence
//! order (`?:`, `||`, `&&`, `|`, `^`, `&`, `==`/`!=`, `<`/`<=`/`>`/`>=`,
//! `<<`/`>>`, `+`/`-`, `*`/`/`/`%`, and unary `+`/`-`/`~`/`!`) with bounded,
//! cycle-safe recursive expansion of object-like macros.

use std::borrow::Cow;
use std::collections::HashMap;

use crate::scanner::DefinedMacros;

/// Maximum depth of nested object-like macro expansions before conservatively
/// yielding [`ExprVal::Unknown`].
const MAX_MACRO_EXPANSION_DEPTH: usize = 16;

/// Maximum nesting depth for parenthesized/unary/ternary recursion so
/// pathological inputs can never overflow the call stack.
const MAX_EXPR_DEPTH: usize = 64;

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
pub(crate) enum Decision {
    True,
    /// Decidably false from the macros actually available.
    False,
    /// False, and reached without consulting a single macro — `#if 0`.
    ///
    /// Distinguished from [`Decision::False`] because an include inside a
    /// literal-false block cannot be there to be compiled. It is a dependency
    /// declaration: the PlatformIO LDF `#if 0` hint idiom.
    LiteralFalse,
    /// Referenced a macro that is not in the available set, or hit an
    /// undecidable operation (e.g. division by zero), so the branch cannot be
    /// decided.
    Unknown,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum ExprVal {
    Known(i64),
    Unknown,
}

impl ExprVal {
    fn map(self, f: impl FnOnce(i64) -> i64) -> Self {
        match self {
            Self::Known(v) => Self::Known(f(v)),
            Self::Unknown => Self::Unknown,
        }
    }

    fn zip_with(self, rhs: Self, f: impl FnOnce(i64, i64) -> i64) -> Self {
        match (self, rhs) {
            (Self::Known(a), Self::Known(b)) => Self::Known(f(a, b)),
            _ => Self::Unknown,
        }
    }

    fn try_zip_with(self, rhs: Self, f: impl FnOnce(i64, i64) -> Option<i64>) -> Self {
        match (self, rhs) {
            (Self::Known(a), Self::Known(b)) => f(a, b).map_or(Self::Unknown, Self::Known),
            _ => Self::Unknown,
        }
    }
}

struct EvalContext<'a> {
    macros: &'a HashMap<String, String>,
    /// Every macro name `#define`d anywhere in the reachable source corpus.
    ///
    /// This separates "the project never defines this" from "the project
    /// defines this somewhere the walk could not thread to us". Only the second
    /// is undecidable; the first is honestly false.
    defined_somewhere: &'a DefinedMacros,
    /// Object-like macro names currently being expanded (blue-paint cycle guard).
    active_macros: Vec<&'a str>,
    /// Set when the expression consulted any macro at all, which separates
    /// `#if 0` from a guard that happened to evaluate to zero.
    saw_any_macro: bool,
}

pub(crate) fn eval_decision(
    input: &str,
    macros: &HashMap<String, String>,
    defined_somewhere: &DefinedMacros,
) -> Decision {
    if input.trim().is_empty() {
        return Decision::LiteralFalse;
    }
    let mut ctx = EvalContext {
        macros,
        defined_somewhere,
        active_macros: Vec::new(),
        saw_any_macro: false,
    };
    let mut parser = ConditionParser::new(input.as_bytes(), &mut ctx, 0);
    let value = parser.parse_ternary();
    parser.skip_ws();
    if parser.index < parser.input.len() {
        return Decision::Unknown;
    }
    match value {
        ExprVal::Unknown => Decision::Unknown,
        ExprVal::Known(v) if v != 0 => Decision::True,
        ExprVal::Known(_) if ctx.saw_any_macro => Decision::False,
        ExprVal::Known(_) => Decision::LiteralFalse,
    }
}

struct ConditionParser<'src, 'ctx, 'env> {
    input: &'src [u8],
    index: usize,
    ctx: &'ctx mut EvalContext<'env>,
    expr_depth: usize,
}

impl<'src, 'ctx, 'env> ConditionParser<'src, 'ctx, 'env> {
    fn new(input: &'src [u8], ctx: &'ctx mut EvalContext<'env>, expr_depth: usize) -> Self {
        Self {
            input,
            index: 0,
            ctx,
            expr_depth,
        }
    }

    /// Ternary `cond ? then_expr : else_expr` (right-associative).
    fn parse_ternary(&mut self) -> ExprVal {
        let cond = self.parse_or();
        if !self.consume(b"?") {
            return cond;
        }
        if self.expr_depth >= MAX_EXPR_DEPTH {
            return ExprVal::Unknown;
        }
        self.expr_depth += 1;
        let then_val = self.parse_ternary();
        let has_colon = self.consume(b":");
        let else_val = if has_colon {
            self.parse_ternary()
        } else {
            ExprVal::Unknown
        };
        self.expr_depth -= 1;
        if !has_colon {
            return ExprVal::Unknown;
        }
        match cond {
            ExprVal::Known(c) if c != 0 => then_val,
            ExprVal::Known(_) => else_val,
            ExprVal::Unknown => match (then_val, else_val) {
                (ExprVal::Known(a), ExprVal::Known(b)) if a == b => ExprVal::Known(a),
                _ => ExprVal::Unknown,
            },
        }
    }

    /// `||`, where a decidably-true operand settles the result.
    ///
    /// Unknown-ness combines per operand rather than globally, so one unseeable
    /// macro does not poison an expression another term already decided
    /// (FastLED/fbuild#1337).
    fn parse_or(&mut self) -> ExprVal {
        let mut value = self.parse_and();
        while self.consume(b"||") {
            let rhs = self.parse_and();
            value = match (value, rhs) {
                (ExprVal::Known(a), _) if a != 0 => ExprVal::Known(1),
                (_, ExprVal::Known(b)) if b != 0 => ExprVal::Known(1),
                (ExprVal::Known(_), ExprVal::Known(_)) => ExprVal::Known(0),
                _ => ExprVal::Unknown,
            };
        }
        value
    }

    /// `&&`, where a decidably-false operand settles the result.
    fn parse_and(&mut self) -> ExprVal {
        let mut value = self.parse_bit_or();
        while self.consume(b"&&") {
            let rhs = self.parse_bit_or();
            value = match (value, rhs) {
                (ExprVal::Known(0), _) | (_, ExprVal::Known(0)) => ExprVal::Known(0),
                (ExprVal::Known(_), ExprVal::Known(_)) => ExprVal::Known(1),
                _ => ExprVal::Unknown,
            };
        }
        value
    }

    fn parse_bit_or(&mut self) -> ExprVal {
        let mut value = self.parse_bit_xor();
        while self.consume_not_followed_by(b'|', b'|') {
            let rhs = self.parse_bit_xor();
            value = value.zip_with(rhs, |a, b| a | b);
        }
        value
    }

    fn parse_bit_xor(&mut self) -> ExprVal {
        let mut value = self.parse_bit_and();
        while self.consume(b"^") {
            let rhs = self.parse_bit_and();
            value = value.zip_with(rhs, |a, b| a ^ b);
        }
        value
    }

    fn parse_bit_and(&mut self) -> ExprVal {
        let mut value = self.parse_equality();
        while self.consume_not_followed_by(b'&', b'&') {
            let rhs = self.parse_equality();
            value = value.zip_with(rhs, |a, b| a & b);
        }
        value
    }

    fn parse_equality(&mut self) -> ExprVal {
        let mut value = self.parse_relational();
        loop {
            if self.consume(b"==") {
                let rhs = self.parse_relational();
                value = value.zip_with(rhs, |a, b| i64::from(a == b));
            } else if self.consume(b"!=") {
                let rhs = self.parse_relational();
                value = value.zip_with(rhs, |a, b| i64::from(a != b));
            } else {
                return value;
            }
        }
    }

    fn parse_relational(&mut self) -> ExprVal {
        let mut value = self.parse_shift();
        loop {
            if self.consume(b">=") {
                let rhs = self.parse_shift();
                value = value.zip_with(rhs, |a, b| i64::from(a >= b));
            } else if self.consume(b"<=") {
                let rhs = self.parse_shift();
                value = value.zip_with(rhs, |a, b| i64::from(a <= b));
            } else if self.consume_not_followed_by(b'>', b'>') {
                let rhs = self.parse_shift();
                value = value.zip_with(rhs, |a, b| i64::from(a > b));
            } else if self.consume_not_followed_by(b'<', b'<') {
                let rhs = self.parse_shift();
                value = value.zip_with(rhs, |a, b| i64::from(a < b));
            } else {
                return value;
            }
        }
    }

    fn parse_shift(&mut self) -> ExprVal {
        let mut value = self.parse_additive();
        loop {
            if self.consume(b"<<") {
                let rhs = self.parse_additive();
                value = value.try_zip_with(rhs, safe_shl);
            } else if self.consume(b">>") {
                let rhs = self.parse_additive();
                value = value.try_zip_with(rhs, safe_shr);
            } else {
                return value;
            }
        }
    }

    fn parse_additive(&mut self) -> ExprVal {
        let mut value = self.parse_multiplicative();
        loop {
            if self.consume(b"+") {
                let rhs = self.parse_multiplicative();
                value = value.zip_with(rhs, i64::wrapping_add);
            } else if self.consume(b"-") {
                let rhs = self.parse_multiplicative();
                value = value.zip_with(rhs, i64::wrapping_sub);
            } else {
                return value;
            }
        }
    }

    fn parse_multiplicative(&mut self) -> ExprVal {
        let mut value = self.parse_unary();
        loop {
            if self.consume(b"*") {
                let rhs = self.parse_unary();
                value = value.zip_with(rhs, i64::wrapping_mul);
            } else if self.consume(b"/") {
                let rhs = self.parse_unary();
                value = value.try_zip_with(rhs, i64::checked_div);
            } else if self.consume(b"%") {
                let rhs = self.parse_unary();
                value = value.try_zip_with(rhs, i64::checked_rem);
            } else {
                return value;
            }
        }
    }

    fn parse_unary(&mut self) -> ExprVal {
        if self.expr_depth >= MAX_EXPR_DEPTH {
            return ExprVal::Unknown;
        }
        if self.consume_not_followed_by(b'!', b'=') {
            return self.parse_unary_nested().map(|v| i64::from(v == 0));
        }
        if self.consume(b"~") {
            return self.parse_unary_nested().map(|v| !v);
        }
        if self.consume(b"+") {
            return self.parse_unary_nested();
        }
        if self.consume(b"-") {
            return self.parse_unary_nested().map(i64::wrapping_neg);
        }
        self.parse_primary()
    }

    fn parse_unary_nested(&mut self) -> ExprVal {
        self.expr_depth += 1;
        let val = self.parse_unary();
        self.expr_depth -= 1;
        val
    }

    fn parse_primary(&mut self) -> ExprVal {
        self.skip_ws();
        let Some(&b) = self.input.get(self.index) else {
            return ExprVal::Unknown;
        };
        if b == b'(' {
            return self.parse_parenthesized();
        }
        if b == b'\'' {
            return self.parse_char_literal();
        }
        if b.is_ascii_digit() {
            let tok = self.number_token();
            return parse_number(tok).map_or(ExprVal::Unknown, ExprVal::Known);
        }
        if b.is_ascii_alphabetic() || b == b'_' {
            let tok = self.ident_token();
            return self.eval_identifier(tok);
        }
        ExprVal::Unknown
    }

    fn parse_parenthesized(&mut self) -> ExprVal {
        if self.expr_depth >= MAX_EXPR_DEPTH {
            return ExprVal::Unknown;
        }
        self.index += 1; // consume '('
        self.expr_depth += 1;
        let value = self.parse_ternary();
        self.expr_depth -= 1;
        if !self.consume(b")") {
            return ExprVal::Unknown;
        }
        value
    }

    fn eval_identifier(&mut self, token: &str) -> ExprVal {
        if token == "defined" {
            return self.eval_defined();
        }
        // `__has_include(<X.h>)` and sibling compiler builtins cannot be
        // settled from a macro set; answering "false" hid real includes
        // (FastLED/fbuild#1337). Undecidable lets the walker resolve headers.
        if is_compiler_builtin(token) {
            self.skip_balanced_parens();
            self.ctx.saw_any_macro = true;
            return ExprVal::Unknown;
        }
        // A function-like macro invocation: consume its argument list so a
        // `<` inside it is not mistaken for a comparison operator.
        self.skip_balanced_parens();
        self.ctx.saw_any_macro = true;
        if let Some((key, body)) = self.ctx.macros.get_key_value(token) {
            return self.eval_macro(key.as_str(), body.as_str());
        }
        // A header-defined macro whose every textual definition in the corpus
        // carries the same integer literal is settled, not undecidable: no
        // conflicting definition exists to flip it. This is what keeps a
        // project-local `#if APP_HAS_WIFI` (defined `0` in an included header)
        // from selecting a library that only compiles on the other variant
        // (FastLED/fbuild#2426).
        if let Some(value) = self.ctx.defined_somewhere.literal(token) {
            return ExprVal::Known(value);
        }
        if self.ctx.defined_somewhere.contains(token) {
            ExprVal::Unknown
        } else {
            ExprVal::Known(0)
        }
    }

    fn eval_defined(&mut self) -> ExprVal {
        let had_paren = self.consume(b"(");
        let name = self.ident_token();
        if had_paren && !self.consume(b")") {
            return ExprVal::Unknown;
        }
        if name.is_empty() {
            return ExprVal::Unknown;
        }
        self.ctx.saw_any_macro = true;
        if self.ctx.macros.contains_key(name) {
            ExprVal::Known(1)
        } else if self.ctx.defined_somewhere.contains(name) {
            ExprVal::Unknown
        } else {
            ExprVal::Known(0)
        }
    }

    fn eval_macro(&mut self, key: &'env str, body: &'env str) -> ExprVal {
        if self.ctx.active_macros.contains(&key) {
            // C preprocessor blue-paint rule: a macro currently being expanded
            // is not re-expanded, and any remaining identifier in `#if` has
            // value 0.
            return ExprVal::Known(0);
        }
        if self.ctx.active_macros.len() >= MAX_MACRO_EXPANSION_DEPTH
            || self.expr_depth >= MAX_EXPR_DEPTH
        {
            return ExprVal::Unknown;
        }
        let trimmed = body.trim();
        if trimmed.is_empty() {
            return if self.ctx.defined_somewhere.contains(key) {
                ExprVal::Unknown
            } else {
                ExprVal::Known(0)
            };
        }
        self.ctx.active_macros.push(key);
        let val = {
            let mut sub = ConditionParser::new(trimmed.as_bytes(), self.ctx, self.expr_depth + 1);
            let result = sub.parse_ternary();
            sub.skip_ws();
            if sub.index < sub.input.len() {
                ExprVal::Unknown
            } else {
                result
            }
        };
        self.ctx.active_macros.pop();
        val
    }

    fn parse_char_literal(&mut self) -> ExprVal {
        // Consume opening '\''.
        self.index += 1;
        let Some(&b) = self.input.get(self.index) else {
            return ExprVal::Unknown;
        };
        let ch = if b == b'\\' {
            self.index += 1;
            let Some(&esc) = self.input.get(self.index) else {
                return ExprVal::Unknown;
            };
            self.index += 1;
            match esc {
                b'n' => b'\n',
                b'r' => b'\r',
                b't' => b'\t',
                b'0' => b'\0',
                b'\\' => b'\\',
                b'\'' => b'\'',
                b'"' => b'"',
                _ => return ExprVal::Unknown,
            }
        } else if b == b'\'' {
            return ExprVal::Unknown;
        } else {
            self.index += 1;
            b
        };
        if self.input.get(self.index) == Some(&b'\'') {
            self.index += 1;
            ExprVal::Known(i64::from(ch))
        } else {
            ExprVal::Unknown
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
        if self.input.get(self.index) != Some(&b'(') {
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
                quote @ (b'"' | b'\'') => {
                    self.index += 1;
                    while self.index < self.input.len() {
                        let b = self.input[self.index];
                        if b == b'\\' && self.index + 1 < self.input.len() {
                            self.index += 2;
                        } else if b == quote {
                            self.index += 1;
                            break;
                        } else {
                            self.index += 1;
                        }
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

    /// Consume a single byte `expected` only when the next byte is NOT `forbidden`.
    fn consume_not_followed_by(&mut self, expected: u8, forbidden: u8) -> bool {
        self.skip_ws();
        if self.input.get(self.index) == Some(&expected)
            && self.input.get(self.index + 1) != Some(&forbidden)
        {
            self.index += 1;
            true
        } else {
            false
        }
    }

    fn ident_token(&mut self) -> &'src str {
        self.skip_ws();
        let Some(&first) = self.input.get(self.index) else {
            return "";
        };
        if !first.is_ascii_alphabetic() && first != b'_' {
            return "";
        }
        let start = self.index;
        self.index += 1;
        while self.index < self.input.len()
            && (self.input[self.index].is_ascii_alphanumeric() || self.input[self.index] == b'_')
        {
            self.index += 1;
        }
        std::str::from_utf8(&self.input[start..self.index]).unwrap_or("")
    }

    fn number_token(&mut self) -> &'src str {
        self.skip_ws();
        let start = self.index;
        while self.index < self.input.len() {
            let b = self.input[self.index];
            if b.is_ascii_alphanumeric()
                || (b == b'\''
                    && self
                        .input
                        .get(self.index + 1)
                        .is_some_and(u8::is_ascii_alphanumeric))
            {
                self.index += 1;
            } else {
                break;
            }
        }
        std::str::from_utf8(&self.input[start..self.index]).unwrap_or("")
    }

    fn skip_ws(&mut self) {
        while self.index < self.input.len() && self.input[self.index].is_ascii_whitespace() {
            self.index += 1;
        }
    }
}

fn is_compiler_builtin(token: &str) -> bool {
    matches!(
        token,
        "__has_include"
            | "__has_include_next"
            | "__has_builtin"
            | "__has_feature"
            | "__has_extension"
            | "__has_attribute"
            | "__has_cpp_attribute"
    )
}

fn safe_shl(lhs: i64, rhs: i64) -> Option<i64> {
    let shift = u32::try_from(rhs).ok()?;
    lhs.checked_shl(shift)
}

fn safe_shr(lhs: i64, rhs: i64) -> Option<i64> {
    let shift = u32::try_from(rhs).ok()?;
    lhs.checked_shr(shift)
}

/// Parse a whole `#define` body as one integer literal, if it is one.
///
/// Deliberately strict: a body with any operator, identifier or extra token is
/// not a literal, so it contributes no settled value. Surrounding parentheses
/// are stripped because `#define X (0)` is the same value as `#define X 0`.
pub(crate) fn parse_integer_literal(raw: &str) -> Option<i64> {
    let mut text = raw.trim();
    while let Some(inner) = text
        .strip_prefix('(')
        .and_then(|rest| rest.strip_suffix(')'))
    {
        text = inner.trim();
    }
    if text.is_empty() || text.split_whitespace().count() != 1 {
        return None;
    }
    parse_number(text)
}

fn parse_number(raw: &str) -> Option<i64> {
    let cleaned: Cow<'_, str> = if raw.contains('\'') {
        Cow::Owned(raw.replace('\'', ""))
    } else {
        Cow::Borrowed(raw)
    };
    let value = cleaned.trim_end_matches(['u', 'U', 'l', 'L']);
    if value.is_empty() {
        return None;
    }
    let parsed = if let Some(hex) = value
        .strip_prefix("0x")
        .or_else(|| value.strip_prefix("0X"))
    {
        u64::from_str_radix(hex, 16).ok()?
    } else if let Some(bin) = value
        .strip_prefix("0b")
        .or_else(|| value.strip_prefix("0B"))
    {
        u64::from_str_radix(bin, 2).ok()?
    } else if value.starts_with('0') && value.len() > 1 {
        u64::from_str_radix(&value[1..], 8).ok()?
    } else {
        value.parse::<u64>().ok()?
    };
    Some(parsed as i64)
}

#[cfg(test)]
#[path = "condition_tests.rs"]
mod tests;
