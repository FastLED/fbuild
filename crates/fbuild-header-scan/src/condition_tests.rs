//! Unit tests for `#if` constant-expression evaluation and macro expansion.

use std::collections::{HashMap, HashSet};

use crate::condition::{Decision, eval_decision};
use crate::{DefinedMacros, active_defines, scan_active, scan_active_with_known};

fn paths(src: &str, defines: &HashMap<String, String>) -> Vec<String> {
    scan_active(src, defines)
        .into_iter()
        .map(|r| r.path)
        .collect()
}

fn paths_with_known(src: &str, defines: &HashMap<String, String>, known: &[&str]) -> Vec<String> {
    let known_set: HashSet<String> = known.iter().map(|s| (*s).to_string()).collect();
    scan_active_with_known(src, defines, &DefinedMacros::from_names(known_set))
        .into_iter()
        .map(|r| r.path)
        .collect()
}

#[test]
fn idf_version_shift_and_bitwise_or_macro_expression() {
    let src = "\
#define VER ((5 << 16) | (1 << 8))
#if VER >= ((5 << 16) | 0x100)
#include <idf5.h>
#else
#include <old.h>
#endif
";
    assert_eq!(paths(src, &HashMap::new()), vec!["idf5.h"]);

    let src_false = "\
#define VER ((5 << 16) | (1 << 8))
#if VER >= ((5 << 16) | 0x200)
#include <too_new.h>
#else
#include <idf51.h>
#endif
";
    assert_eq!(paths(src_false, &HashMap::new()), vec!["idf51.h"]);
}

#[test]
fn macro_alias_chain_with_arithmetic_and_bitwise_not() {
    let src = "\
#define A (1)
#define B A
#if B && (1 + 2 == 3) && (~0 != 0)
#include <ok.h>
#else
#include <bad.h>
#endif
";
    assert_eq!(paths(src, &HashMap::new()), vec!["ok.h"]);
}

#[test]
fn arduino_division_version_expression() {
    let src = "\
#if (ARDUINO / 100) >= 108
#include <modern.h>
#else
#include <legacy.h>
#endif
";
    let mut defines = HashMap::new();
    defines.insert("ARDUINO".to_string(), "10819".to_string());
    assert_eq!(paths(src, &defines), vec!["modern.h"]);

    defines.insert("ARDUINO".to_string(), "10500".to_string());
    assert_eq!(paths(src, &defines), vec!["legacy.h"]);
}

#[test]
fn ternary_operator_evaluation_and_right_associativity() {
    let src = "\
#if (1 ? 2 : 0) == 2
#include <t1.h>
#else
#include <dead1.h>
#endif
#if (0 ? 2 : 3) == 3
#include <t2.h>
#else
#include <dead2.h>
#endif
#if (0 ? 1 : 0 ? 2 : 3) == 3
#include <t3.h>
#else
#include <dead3.h>
#endif
#define FLAG 0
#if (FLAG ? 1 : 2) == 1
#include <dead4.h>
#else
#include <t4.h>
#endif
";
    assert_eq!(
        paths(src, &HashMap::new()),
        vec!["t1.h", "t2.h", "t3.h", "t4.h"]
    );
}

#[test]
fn arithmetic_bitwise_and_unary_operator_precedence() {
    let src = "\
#define X 1
#if X && (2 + 3 * 4 == 14) && (17 % 5 == 2) && (20 / 3 == 6) && (10 - 3 - 2 == 5)
#include <arith.h>
#else
#include <bad_arith.h>
#endif
#if X && (1 << 2 + 1 == 8) && (32 >> 1 + 1 == 8)
#include <shift.h>
#else
#include <bad_shift.h>
#endif
#if X && ((2 & 2 == 2) == 0) && ((1 | 2 ^ 3 & 1) == 3)
#include <bit_prec.h>
#else
#include <bad_bit_prec.h>
#endif
#if X && (+5 == 5) && (-5 + 8 == 3) && (--5 == 5) && (~0 == -1) && (~0x0F == -16) && (!0 == 1) && (!5 == 0)
#include <unary.h>
#else
#include <bad_unary.h>
#endif
#if X && (0b1010 == 10) && (010 == 8) && (0x10UL == 16) && (1'000 == 1000)
#include <literals.h>
#else
#include <bad_literals.h>
#endif
#if X && (0 | 1) && (2 & 2) && (0 || 1 | 0)
#include <logical_vs_bitwise.h>
#else
#include <bad_logical_vs_bitwise.h>
#endif
";
    assert_eq!(
        paths(src, &HashMap::new()),
        vec![
            "arith.h",
            "shift.h",
            "bit_prec.h",
            "unary.h",
            "literals.h",
            "logical_vs_bitwise.h",
        ]
    );
}

#[test]
fn self_referential_and_cyclic_macros_terminate_cleanly() {
    let self_loop = "\
#define LOOP LOOP
#if LOOP
#include <loop.h>
#else
#include <safe.h>
#endif
";
    assert_eq!(paths(self_loop, &HashMap::new()), vec!["safe.h"]);

    let mutual = "\
#define A B
#define B A
#if A
#include <cyc.h>
#else
#include <mutual_safe.h>
#endif
";
    assert_eq!(paths(mutual, &HashMap::new()), vec!["mutual_safe.h"]);

    let self_arith = "\
#define SELF (1 + SELF)
#if SELF == 1
#include <self_one.h>
#else
#include <self_other.h>
#endif
";
    assert_eq!(paths(self_arith, &HashMap::new()), vec!["self_one.h"]);

    // Chain deeper than MAX_MACRO_EXPANSION_DEPTH must terminate without stack overflow.
    let mut deep = String::new();
    for i in 0..24 {
        deep.push_str(&format!("#define M{i} M{}\n", i + 1));
    }
    deep.push_str(
        "#define M24 1\n#if M0\n#include <deep_a.h>\n#else\n#include <deep_b.h>\n#endif\n",
    );
    let found = paths(&deep, &HashMap::new());
    assert!(
        found.contains(&"deep_a.h".to_string()),
        "deep chain exceeding expansion budget must not drop includes: {found:?}"
    );
}

#[test]
fn div_zero_overflow_and_oob_shifts_never_panic() {
    for (expr, header) in [
        ("1 / 0", "div0.h"),
        ("1 % 0", "mod0.h"),
        ("(-9223372036854775807 - 1) / -1", "div_min.h"),
        ("(-9223372036854775807 - 1) % -1", "mod_min.h"),
        ("(-9223372036854775808) / -1", "div_min_lit.h"),
        ("1 << 100", "shl_oob.h"),
        ("1 >> 100", "shr_oob.h"),
        ("1 << -1", "shl_neg.h"),
        ("1 >> -1", "shr_neg.h"),
    ] {
        let src = format!("#if {expr}\n#include <{header}>\n#else\n#include <alt.h>\n#endif\n");
        let found = paths(&src, &HashMap::new());
        assert!(
            found.contains(&header.to_string()) && found.contains(&"alt.h".to_string()),
            "undefined-behavior expression `{expr}` should yield Unknown and scan both arms, got {found:?}"
        );
    }

    // Short-circuiting and untaken ternary branch must not be poisoned by div-by-zero.
    let short_circuit = "\
#define Z 0
#define ONE 1
#if Z && (1 / 0)
#include <dead1.h>
#else
#include <ok1.h>
#endif
#if ONE || (1 / 0)
#include <ok2.h>
#else
#include <dead2.h>
#endif
#if ONE ? 1 : (1 / 0)
#include <ok3.h>
#else
#include <dead3.h>
#endif
";
    assert_eq!(
        paths(short_circuit, &HashMap::new()),
        vec!["ok1.h", "ok2.h", "ok3.h"]
    );
}

#[test]
fn unknown_macros_propagate_through_expressions_and_defined_does_not_expand() {
    let src_arith = "\
#if (MAYBE + 1) > 2
#include <a.h>
#else
#include <b.h>
#endif
";
    assert_eq!(
        paths_with_known(src_arith, &HashMap::new(), &["MAYBE"]),
        vec!["a.h", "b.h"]
    );

    let src_ternary = "\
#if MAYBE ? 1 : 0
#include <a.h>
#else
#include <b.h>
#endif
#if MAYBE ? 1 : 1
#include <same.h>
#else
#include <never.h>
#endif
";
    assert_eq!(
        paths_with_known(src_ternary, &HashMap::new(), &["MAYBE"]),
        vec!["a.h", "b.h", "same.h"]
    );

    // `defined(B)` must check `B` itself without macro-expanding it, and
    // `(defined B)` without inner parens must not consume the outer `)`.
    let src_defined = "\
#define A (1)
#define B A
#if defined(B) && (defined B) && (B == 1)
#include <def_ok.h>
#else
#include <def_bad.h>
#endif
";
    assert_eq!(paths(src_defined, &HashMap::new()), vec!["def_ok.h"]);
}

#[test]
fn active_defines_stores_trimmed_object_like_values() {
    let src = "\
#define VER ((5 << 16) | (1 << 8)) // idf 5.1
#define PAREN_OBJ (1)
#define FN(x) ((x) + 1)
#define EMPTY
";
    let defs = active_defines(src, &HashMap::new());
    assert_eq!(
        defs.get("VER").map(String::as_str),
        Some("((5 << 16) | (1 << 8))")
    );
    assert_eq!(defs.get("PAREN_OBJ").map(String::as_str), Some("(1)"));
    assert_eq!(defs.get("EMPTY").map(String::as_str), Some(""));
    assert!(!defs.contains_key("FN"));
}

#[test]
fn char_literals_wrapping_overflow_and_deep_nesting_never_panic() {
    let src = "\
#define X 1
#if X && ('A' == 65) && ('\\n' == 10)
#include <char_ok.h>
#else
#include <char_bad.h>
#endif
#if X && (9223372036854775807 + 1 < 0) && (9223372036854775807 * 2 == -2)
#include <wrap_ok.h>
#else
#include <wrap_bad.h>
#endif
#if X && -(-9223372036854775807 - 1) < 0
#include <neg_min_ok.h>
#else
#include <neg_min_bad.h>
#endif
";
    assert_eq!(
        paths(src, &HashMap::new()),
        vec!["char_ok.h", "wrap_ok.h", "neg_min_ok.h"]
    );

    // Deeply nested parentheses exceeding MAX_EXPR_DEPTH must not stack overflow.
    let deep_parens = format!(
        "#if {}1{}\n#include <deep.h>\n#endif\n",
        "(".repeat(128),
        ")".repeat(128),
    );
    let found = paths(&deep_parens, &HashMap::new());
    assert_eq!(found, vec!["deep.h"]);
}

#[test]
fn cxx14_digit_separators_in_if_conditions_are_numeric() {
    // FastLED/fbuild#2347: a separator inside a numeric token must not end
    // the token early, which left `'200 == 0` unconsumed -> Unknown -> both
    // branches scanned. The `X &&` guard keeps a macro in play so the
    // literal-false LDF idiom (which scans `#if 0` blocks on purpose) is not
    // what decides this.
    let src = "\
#define X 1
#if X && 115'200 == 0
#include <dead.h>
#else
#include <live.h>
#endif
#if X && 115'200 > 200'000
#include <too_small.h>
#else
#include <bigger.h>
#endif
";
    assert_eq!(paths(src, &HashMap::new()), vec!["live.h", "bigger.h"]);
}

#[test]
fn cxx14_binary_literals_with_separators_in_if_conditions() {
    let src = "\
#define X 1
#if X && 0b1010'0101 == 165
#include <bin.h>
#else
#include <bad_bin.h>
#endif
";
    assert_eq!(paths(src, &HashMap::new()), vec!["bin.h"]);
}

#[test]
fn cxx14_hex_literals_with_separators_in_if_conditions() {
    let src = "\
#define X 1
#if X && 0x10'00 == 4096
#include <hex.h>
#else
#include <bad_hex.h>
#endif
";
    assert_eq!(paths(src, &HashMap::new()), vec!["hex.h"]);
}

/// FastLED/fbuild#2426: a guard on a macro a *header* defines is normally
/// undecidable (the walk cannot thread header defines to the guard). When every
/// textual definition in the corpus agrees on one integer literal there is no
/// conflicting definition left to flip it, so the guard is decidable.
#[test]
fn unanimous_corpus_literal_decides_a_header_defined_guard() {
    let macros = HashMap::new();
    let disabled = DefinedMacros::from_definitions([("APP_HAS_WIFI".to_string(), "0".to_string())]);
    assert_eq!(
        eval_decision("APP_HAS_WIFI", &macros, &disabled),
        Decision::False
    );

    // The same name defined `1` everywhere takes the branch.
    let enabled = DefinedMacros::from_definitions([("APP_HAS_WIFI".to_string(), "1".to_string())]);
    assert_eq!(
        eval_decision("APP_HAS_WIFI", &macros, &enabled),
        Decision::True
    );

    // Parenthesised and suffixed literals are the same value.
    let parenthesised = DefinedMacros::from_definitions([
        ("APP_HAS_WIFI".to_string(), "(0)".to_string()),
        ("APP_HAS_WIFI".to_string(), "0u".to_string()),
    ]);
    assert_eq!(parenthesised.literal("APP_HAS_WIFI"), Some(0));

    // Two different bodies stay undecidable: a guard cannot be pruned on a
    // value half the corpus contradicts.
    let conflicted = DefinedMacros::from_definitions([
        ("APP_HAS_WIFI".to_string(), "0".to_string()),
        ("APP_HAS_WIFI".to_string(), "1".to_string()),
    ]);
    assert_eq!(conflicted.literal("APP_HAS_WIFI"), None);
    assert_eq!(
        eval_decision("APP_HAS_WIFI", &macros, &conflicted),
        Decision::Unknown
    );

    // A body that is not one integer literal contributes no value, so the
    // guard keeps scanning both arms (false positives are acceptable).
    let derived = DefinedMacros::from_definitions([(
        "FL_WIFI_AVAILABLE".to_string(),
        "defined(FL_IS_RP2350)".to_string(),
    )]);
    assert_eq!(derived.literal("FL_WIFI_AVAILABLE"), None);
    assert_eq!(
        eval_decision("FL_WIFI_AVAILABLE", &macros, &derived),
        Decision::Unknown
    );
}
