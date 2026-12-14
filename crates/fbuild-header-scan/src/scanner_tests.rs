//! Tests for [`super`].
//!
//! Split out to keep the implementation file under the workspace 1000-LOC
//! limit; `compiler_tests.rs` is the same pattern.

use super::*;

fn first(refs: &[IncludeRef]) -> &IncludeRef {
    refs.first().expect("expected at least one include ref")
}

#[test]
fn s01_angled() {
    let refs = scan("#include <stdio.h>");
    assert_eq!(refs.len(), 1);
    assert_eq!(first(&refs).path, "stdio.h");
    assert_eq!(first(&refs).kind, IncludeKind::Angled);
}

#[test]
fn s02_quoted() {
    let refs = scan("#include \"foo.h\"");
    assert_eq!(refs.len(), 1);
    assert_eq!(first(&refs).path, "foo.h");
    assert_eq!(first(&refs).kind, IncludeKind::Quoted);
}

#[test]
fn s03_leading_ws() {
    let refs = scan("  #include <a.h>");
    assert_eq!(refs.len(), 1);
    assert_eq!(first(&refs).path, "a.h");
}

#[test]
fn s04_ws_after_hash() {
    let refs = scan("#  include <a.h>");
    assert_eq!(refs.len(), 1);
    assert_eq!(first(&refs).path, "a.h");
}

#[test]
fn s05_path_with_slashes() {
    let refs = scan("#include <a/b/c.h>");
    assert_eq!(refs.len(), 1);
    assert_eq!(first(&refs).path, "a/b/c.h");
}

#[test]
fn s06_trailing_comment_ignored() {
    let refs = scan("#include   <a.h>  // trailing\n");
    assert_eq!(refs.len(), 1);
    assert_eq!(first(&refs).path, "a.h");
}

#[test]
fn s07_garbage_after_first_include_does_not_crash() {
    let refs = scan("#include \"a.h\" \"b.h\"\n");
    assert_eq!(refs.len(), 1);
    assert_eq!(first(&refs).path, "a.h");
}

#[test]
fn s10_line_comment_blocks_include() {
    let refs = scan("// #include <evil.h>\n");
    assert!(refs.is_empty(), "got {refs:?}");
}

#[test]
fn s11_block_comment_blocks_include() {
    let refs = scan("/* #include <evil.h> */\n");
    assert!(refs.is_empty(), "got {refs:?}");
}

#[test]
fn s12_multiline_block_comment_blocks_include() {
    let refs = scan("/*\n#include <evil.h>\n*/\n");
    assert!(refs.is_empty(), "got {refs:?}");
}

#[test]
fn s13_string_literal_blocks_include() {
    let refs = scan("const char* s = \"#include <evil.h>\";\n");
    assert!(refs.is_empty(), "got {refs:?}");
}

#[test]
fn s14_escaped_quotes_in_string_blocks_include() {
    let refs = scan("const char* s = \"\\\"#include <evil.h>\\\"\";\n");
    assert!(refs.is_empty(), "got {refs:?}");
}

#[test]
fn s15_raw_string_blocks_include() {
    let refs = scan("const char* s = R\"(#include <evil.h>)\";\n");
    assert!(refs.is_empty(), "got {refs:?}");
}

#[test]
fn s15_raw_string_with_delim_blocks_include() {
    let refs = scan("const char* s = R\"DELIM(#include <evil.h>)DELIM\";\n");
    assert!(refs.is_empty(), "got {refs:?}");
}

#[test]
fn s16_char_literal_does_not_swallow() {
    let refs = scan("char c = '#';\n#include <a.h>\n");
    assert_eq!(refs.len(), 1);
    assert_eq!(first(&refs).path, "a.h");
}

#[test]
fn s17_line_comment_then_include() {
    let refs = scan("//#include <a.h>\n#include <b.h>\n");
    assert_eq!(refs.len(), 1);
    assert_eq!(first(&refs).path, "b.h");
}

#[test]
fn s20_span_line_after_blank_lines() {
    let refs = scan("\n\n#include <a.h>");
    assert_eq!(first(&refs).span.line, 3);
    assert_eq!(first(&refs).span.col, 1);
}

#[test]
fn s21_span_col_with_indent() {
    let refs = scan("  #include <a.h>");
    assert_eq!(first(&refs).span.line, 1);
    assert_eq!(first(&refs).span.col, 3);
}

#[test]
fn s30_if_zero_branch_still_scanned() {
    let refs = scan("#if 0\n#include <a.h>\n#endif\n");
    assert_eq!(refs.len(), 1);
    assert_eq!(first(&refs).path, "a.h");
}

#[test]
fn s31_has_include_branch_still_scanned() {
    let refs = scan("#ifdef __has_include\n#include <a.h>\n#endif\n");
    assert_eq!(refs.len(), 1);
}

#[test]
fn s32_both_branches_scanned() {
    let refs = scan("#if defined(X)\n#include <a.h>\n#else\n#include <b.h>\n#endif\n");
    assert_eq!(refs.len(), 2);
    assert_eq!(refs[0].path, "a.h");
    assert_eq!(refs[1].path, "b.h");
}

#[test]
fn ignores_other_directives() {
    let refs = scan("#define FOO 1\n#pragma once\n");
    assert!(refs.is_empty());
}

#[test]
fn handles_crlf_line_endings() {
    let refs = scan("#include <a.h>\r\n#include <b.h>\r\n");
    assert_eq!(refs.len(), 2);
    assert_eq!(refs[0].span.line, 1);
    assert_eq!(refs[1].span.line, 2);
}

#[test]
fn does_not_panic_on_unterminated_block_comment() {
    let _ = scan("/* unterminated");
}

#[test]
fn does_not_panic_on_unterminated_string() {
    let _ = scan("const char* s = \"unterminated");
}

#[test]
fn does_not_panic_on_unterminated_raw_string() {
    let _ = scan("const char* s = R\"DELIM(unterminated");
}

#[test]
fn identifier_ending_in_r_does_not_start_raw_string() {
    // `FooR` ends in `R` but is an identifier — the next `R"(` must NOT
    // be treated as the opener of a raw string. If it were, the scanner
    // would consume into RawString state and silently swallow the
    // `#include` on the following line — a false negative the module
    // contract forbids.
    let refs = scan("auto FooR = 0;\n#include <a.h>\n");
    assert_eq!(refs.len(), 1);
    assert_eq!(refs[0].path, "a.h");
}

#[test]
fn identifier_ending_in_lr_does_not_start_wide_raw_string() {
    // `FooL` precedes `R"(` — the `L` is part of the identifier, not the
    // wide-string prefix. Must NOT enter RawString state.
    let refs = scan("auto FooL = 0;\n#include <a.h>\n");
    assert_eq!(refs.len(), 1);
    assert_eq!(refs[0].path, "a.h");
}

#[test]
fn identifier_ending_in_lower_u_r_does_not_start_raw_string() {
    let refs = scan("auto Foou = 0;\n#include <a.h>\n");
    assert_eq!(refs.len(), 1);
    assert_eq!(refs[0].path, "a.h");
}

#[test]
fn identifier_ending_in_upper_u_r_does_not_start_raw_string() {
    let refs = scan("auto FooU = 0;\n#include <a.h>\n");
    assert_eq!(refs.len(), 1);
    assert_eq!(refs[0].path, "a.h");
}

#[test]
fn underscore_before_raw_prefix_blocks_detection() {
    // `_R"(...)"` is identifier-continuation; must not start a raw
    // string. Critical for code that uses `_R` as a translation macro
    // name (common in i18n shims).
    let refs = scan("foo_R = 0;\n#include <a.h>\n");
    assert_eq!(refs.len(), 1);
}

#[test]
fn digit_before_raw_prefix_blocks_detection() {
    // Numbers can appear in identifiers; `foo1R` must not start a raw
    // string.
    let refs = scan("foo1R = 0;\n#include <a.h>\n");
    assert_eq!(refs.len(), 1);
}

#[test]
fn whitespace_before_raw_prefix_starts_raw_string() {
    // Positive control — make sure we didn't break legitimate raw
    // strings preceded by whitespace.
    let refs = scan("auto x = R\"(#include <evil.h>)\";\n#include <a.h>\n");
    assert_eq!(refs.len(), 1);
    assert_eq!(refs[0].path, "a.h");
}

#[test]
fn start_of_file_raw_string_still_detected() {
    // Boundary case: `R"(...)"` at byte 0 has no previous byte;
    // `i > 0` clause must short-circuit and allow detection.
    let refs = scan("R\"(#include <evil.h>)\"\n#include <a.h>\n");
    assert_eq!(refs.len(), 1);
    assert_eq!(refs[0].path, "a.h");
}

#[test]
fn punctuation_before_raw_prefix_starts_raw_string() {
    // `=R"(...)"` — `=` is non-identifier; must enter raw-string state
    // and swallow the embedded `#include`.
    let refs = scan("auto x =R\"(#include <evil.h>)\";\n#include <a.h>\n");
    assert_eq!(refs.len(), 1);
    assert_eq!(refs[0].path, "a.h");
}

#[test]
fn paren_before_raw_prefix_starts_raw_string() {
    // `(R"(...)"` — `(` is non-identifier.
    let refs = scan("foo(R\"(#include <evil.h>)\");\n#include <a.h>\n");
    assert_eq!(refs.len(), 1);
    assert_eq!(refs[0].path, "a.h");
}

#[test]
fn many_includes_in_one_file() {
    // Adversary: pile of includes interspersed with comments and
    // strings. Confirm count + order are stable.
    let src = "// header\n\
               #include <a.h>\n\
               const char* s = \"#include <not_real.h>\";\n\
               #include \"b.h\"\n\
               /* block\n\
                  #include <also_not_real.h>\n\
               */\n\
               #include <c.h>\n";
    let refs = scan(src);
    assert_eq!(refs.len(), 3);
    assert_eq!(refs[0].path, "a.h");
    assert_eq!(refs[1].path, "b.h");
    assert_eq!(refs[2].path, "c.h");
}

#[test]
fn empty_input_returns_empty() {
    assert!(scan("").is_empty());
}

#[test]
fn lone_hash_does_not_panic() {
    let _ = scan("#");
}

#[test]
fn hash_then_eof_does_not_panic() {
    let _ = scan("#include");
}

#[test]
fn null_bytes_do_not_panic() {
    // Adversary: embedded NUL inside source. Real toolchains reject
    // these but the scanner must not crash.
    let _ = scan("foo\0bar\n#include <a.h>\n");
}

#[test]
fn very_long_line_does_not_panic() {
    // 64 KB single line.
    let mut s = String::from("// ");
    s.push_str(&"x".repeat(64 * 1024));
    s.push('\n');
    s.push_str("#include <a.h>\n");
    let refs = scan(&s);
    assert_eq!(refs.len(), 1);
}

#[test]
fn deeply_nested_block_comments_do_not_panic() {
    // C/C++ block comments don't nest, but we still shouldn't choke on
    // pathological input.
    let s = "/* /* /* */\n#include <a.h>\n";
    let refs = scan(s);
    // After the first `*/`, we're back in code state, so the include
    // must be picked up.
    assert_eq!(refs.len(), 1);
}

#[test]
/// `#if 0` is a dependency declaration, not dead code.
///
/// This test previously asserted that `Audio.h` was ignored. It is not,
/// and deliberately so: an include that can never be compiled is only
/// there to be *seen* — the PlatformIO LDF hint idiom, which FastLED uses
/// in `platforms/*/ldf_headers.h` to declare dependencies its conditional
/// includes would otherwise hide (FastLED/fbuild#1371). PlatformIO's own
/// `chain` mode honors it by not evaluating conditionals at all.
///
/// The `#else` arm is scanned too, because that is the arm which actually
/// compiles. Both are dependencies.
fn literal_false_branches_are_scanned_as_ldf_hints() {
    let refs = scan_active(
        "#if 0\n#include <Audio.h>\n#else\n#include <SPI.h>\n#endif\n",
        &HashMap::new(),
    );
    let paths: Vec<&str> = refs.iter().map(|r| r.path.as_str()).collect();
    assert!(
        paths.contains(&"Audio.h"),
        "the #if 0 hint must be seen: {paths:?}"
    );
    assert!(
        paths.contains(&"SPI.h"),
        "the compiled arm must be seen: {paths:?}"
    );
}

/// A branch that is decidably false from the *known* macros stays pruned.
///
/// This is what keeps the change from collapsing into a plain textual
/// scan: when the command line actually settles a guard, it is settled.
#[test]
fn decidably_false_branches_are_still_pruned() {
    let mut defines = HashMap::new();
    defines.insert("USE_AUDIO".to_string(), "0".to_string());
    let refs = scan_active(
        "#if USE_AUDIO\n#include <Audio.h>\n#else\n#include <SPI.h>\n#endif\n",
        &defines,
    );
    let paths: Vec<&str> = refs.iter().map(|r| r.path.as_str()).collect();
    assert_eq!(
        paths,
        vec!["SPI.h"],
        "a known-false guard must still prune: {paths:?}"
    );
}

/// The FastLED/fbuild#1371 case: a guard on a macro the scan cannot see.
///
/// `FL_IS_SAMD21` is derived several headers deep from `-D__SAMD21G18A__`,
/// and header-defined macros are not threaded through the walk. Treating
/// that as *false* made an include that is genuinely compiled invisible to
/// library selection; treating it as *unknown* finds it.
#[test]
fn guards_on_unknown_macros_scan_every_arm() {
    // The corpus defines these somewhere (FastLED's `is_platform.h`), so
    // the guard is undecidable rather than false.
    let known: HashSet<String> = ["FL_IS_SAMD21".to_string(), "FL_IS_SAMD51".to_string()].into();
    let refs = scan_active_with_known(
        "#if defined(FL_IS_SAMD21) || defined(FL_IS_SAMD51)\n#include <SPI.h>\n#endif\n",
        &HashMap::new(),
        &DefinedMacros::from_names(known.clone()),
    );
    let paths: Vec<&str> = refs.iter().map(|r| r.path.as_str()).collect();
    assert_eq!(
        paths,
        vec!["SPI.h"],
        "an undecidable guard must not hide its include"
    );
}

/// `#ifdef` on an unseen macro is undecidable for the same reason.
#[test]
fn ifdef_on_an_unknown_macro_is_undecidable() {
    let known: HashSet<String> = ["FL_IS_ARM".to_string()].into();
    let refs = scan_active_with_known(
        "#ifdef FL_IS_ARM\n#include <arm.h>\n#else\n#include <other.h>\n#endif\n",
        &HashMap::new(),
        &DefinedMacros::from_names(known.clone()),
    );
    let paths: Vec<&str> = refs.iter().map(|r| r.path.as_str()).collect();
    assert!(paths.contains(&"arm.h"), "{paths:?}");
    assert!(paths.contains(&"other.h"), "{paths:?}");
}

/// Defines from a speculatively-scanned branch must not settle later
/// guards — that would let an arm which may never compile prune a real one.
#[test]
fn defines_inside_undecidable_branches_do_not_leak() {
    let known: HashSet<String> = ["UNKNOWN_MACRO".to_string(), "PICKED".to_string()].into();
    let refs = scan_active_with_known(
        "#ifdef UNKNOWN_MACRO\n#define PICKED 1\n#endif\n#if PICKED\n#include <picked.h>\n#else\n#include <other.h>\n#endif\n",
        &HashMap::new(),
        &DefinedMacros::from_names(known.clone()),
    );
    let paths: Vec<&str> = refs.iter().map(|r| r.path.as_str()).collect();
    // `PICKED` never became known, so the second guard is undecidable too
    // and both arms are scanned — rather than `PICKED` being trusted.
    assert!(paths.contains(&"picked.h"), "{paths:?}");
    assert!(paths.contains(&"other.h"), "{paths:?}");
}

#[test]
fn active_scan_uses_compiler_and_local_defines() {
    let mut defines = HashMap::new();
    defines.insert("ARDUINO".to_string(), "10819".to_string());
    let refs = scan_active(
        "#if defined(ARDUINO) && ARDUINO >= 100\n#define USE_SPI 1\n#endif\n#ifdef USE_SPI\n#include <SPI.h>\n#endif\n",
        &defines,
    );
    assert_eq!(refs.len(), 1);
    assert_eq!(refs[0].path, "SPI.h");
}

/// A file's own include guard must not make the rest of the file undecidable.
///
/// `#ifndef FOO_H` / `#define FOO_H` puts `FOO_H` into the corpus-wide name
/// set — the file defines it, after all. Reading that guard as *undecidable*
/// would switch off `#define` application for the entire body, so
/// `LOCAL_FEATURE` below would never be learned and the `#ifdef` on it would
/// scan both arms. Since nearly every header is guarded this way, that would
/// quietly degrade the whole scan toward textual.
#[test]
fn a_files_own_include_guard_does_not_poison_the_rest_of_it() {
    let known: HashSet<String> = ["FOO_H".to_string(), "LOCAL_FEATURE".to_string()].into();
    let refs = scan_active_with_known(
        "#ifndef FOO_H\n#define FOO_H\n#define LOCAL_FEATURE 1\n#ifdef LOCAL_FEATURE\n#include <wanted.h>\n#else\n#include <unwanted.h>\n#endif\n#endif\n",
        &HashMap::new(),
        &DefinedMacros::from_names(known.clone()),
    );
    let paths: Vec<&str> = refs.iter().map(|r| r.path.as_str()).collect();
    assert_eq!(
        paths,
        vec!["wanted.h"],
        "the guard must stay decidable so the file's own defines still apply: {paths:?}"
    );
}

/// An `#ifndef` that is *not* the file's self-guard keeps the conservative
/// treatment — it is a real feature test, not a header-reentry check.
#[test]
fn a_non_guard_ifndef_is_still_undecidable() {
    let known: HashSet<String> = ["SOME_FEATURE".to_string()].into();
    let refs = scan_active_with_known(
        "#include <always.h>\n#ifndef SOME_FEATURE\n#include <fallback.h>\n#else\n#include <feature.h>\n#endif\n",
        &HashMap::new(),
        &DefinedMacros::from_names(known.clone()),
    );
    let paths: Vec<&str> = refs.iter().map(|r| r.path.as_str()).collect();
    assert!(paths.contains(&"fallback.h"), "{paths:?}");
    assert!(paths.contains(&"feature.h"), "{paths:?}");
}

/// `__has_include` is a compiler builtin, so nothing can settle it from a
/// macro set — but answering "false" is how an include the compiler *does*
/// take became invisible (FastLED/fbuild#1337). Undecidable is the honest
/// answer, and the walker's own header resolution then decides.
#[test]
fn has_include_is_undecidable_and_its_argument_is_consumed() {
    let refs = scan_active_with_known(
        "#if __has_include(<SPI.h>)\n#include <SPI.h>\n#endif\n",
        &HashMap::new(),
        &DefinedMacros::default(),
    );
    let paths: Vec<&str> = refs.iter().map(|r| r.path.as_str()).collect();
    assert_eq!(paths, vec!["SPI.h"], "{paths:?}");
}

#[test]
fn continued_sd_guard_keeps_real_backend_include() {
    let known: HashSet<String> = ["FL_HAS_INCLUDE".to_string()].into();
    let refs = scan_active_with_known(
        r"#if !defined(FL_IS_TEENSY) && FL_HAS_INCLUDE(<SD.h>) && \
    (FL_HAS_INCLUDE(<FS.h>) || FL_HAS_INCLUDE(<fs.h>)) && FL_HAS_INCLUDE(<SPI.h>)
         #include <SD.h>
         #endif
",
        &HashMap::new(),
        &DefinedMacros::from_names(known.clone()),
    );
    assert_eq!(
        refs.len(),
        1,
        "a continued condition must be evaluated as one directive"
    );
    assert_eq!(refs[0].path, "SD.h");
    assert_eq!(
        refs[0].span.line, 3,
        "physical source location is preserved"
    );
}

#[test]
fn textual_and_active_scans_agree_on_spliced_include_spans() {
    for (source, line, col) in [
        ("#inc\\\nlude <SPI.h>\n", 1, 1),
        ("\\\n  #include <SPI.h>\n", 2, 3),
    ] {
        for source in [source.to_string(), source.replace('\n', "\r\n")] {
            for refs in [scan(&source), scan_active(&source, &HashMap::new())] {
                assert_eq!(refs.len(), 1, "spliced include in {source:?}");
                assert_eq!(refs[0].path, "SPI.h");
                assert_eq!(refs[0].span, Span { line, col });
            }
        }
    }
}

#[test]
fn continued_conditions_preserve_physical_spans_and_dead_branches() {
    let source = "#if 1 && \\\n1\n#include <SPI.h>\n#endif\n#if defined(DISABLED_OPT_IN) && \\\n1\n#include <unused.h>\n#endif\n";
    for source in [source.to_string(), source.replace('\n', "\r\n")] {
        let refs = scan_active(&source, &HashMap::new());
        assert_eq!(refs.len(), 1);
        assert_eq!(refs[0].path, "SPI.h");
        assert_eq!(refs[0].span.line, 3);
    }
}

/// A decidably-false operand settles `&&`, even when the other half cannot be
/// decided.
///
/// This is FastLED's opt-in gate: `defined(FASTLED_USE_ADAFRUIT_NEOPIXEL) &&
/// FL_HAS_INCLUDE(<Adafruit_NeoPixel.h>)`. Nothing defines the opt-in, so the
/// guard is false — and letting the undecidable half win would select a
/// library the build never compiles.
#[test]
fn a_false_operand_settles_and_despite_an_undecidable_one() {
    let known: HashSet<String> = ["FL_HAS_INCLUDE".to_string()].into();
    let refs = scan_active_with_known(
        "#if defined(OPT_IN) && FL_HAS_INCLUDE(<SPI.h>)\n#include <SPI.h>\n#else\n#include <fake.h>\n#endif\n",
        &HashMap::new(),
        &DefinedMacros::from_names(known.clone()),
    );
    let paths: Vec<&str> = refs.iter().map(|r| r.path.as_str()).collect();
    assert_eq!(
        paths,
        vec!["fake.h"],
        "an unsatisfiable opt-in must settle the guard: {paths:?}"
    );
}

/// With the opt-in supplied, the undecidable half governs and both arms are
/// scanned — the walker decides which header actually resolves.
#[test]
fn an_undecidable_operand_governs_once_the_others_are_satisfied() {
    let known: HashSet<String> = ["FL_HAS_INCLUDE".to_string()].into();
    let mut defines = HashMap::new();
    defines.insert("OPT_IN".to_string(), "1".to_string());
    let refs = scan_active_with_known(
        "#if defined(OPT_IN) && FL_HAS_INCLUDE(<SPI.h>)\n#include <SPI.h>\n#else\n#include <fake.h>\n#endif\n",
        &defines,
        &DefinedMacros::from_names(known.clone()),
    );
    let paths: Vec<&str> = refs.iter().map(|r| r.path.as_str()).collect();
    assert!(paths.contains(&"SPI.h"), "{paths:?}");
    assert!(paths.contains(&"fake.h"), "{paths:?}");
}

/// A decidably-true operand settles `||` the same way.
#[test]
fn a_true_operand_settles_or_despite_an_undecidable_one() {
    let known: HashSet<String> = ["MAYBE".to_string()].into();
    let mut defines = HashMap::new();
    defines.insert("SURE".to_string(), "1".to_string());
    let refs = scan_active_with_known(
        "#if defined(SURE) || defined(MAYBE)\n#include <taken.h>\n#else\n#include <dead.h>\n#endif\n",
        &defines,
        &DefinedMacros::from_names(known.clone()),
    );
    let paths: Vec<&str> = refs.iter().map(|r| r.path.as_str()).collect();
    assert_eq!(paths, vec!["taken.h"], "{paths:?}");
}

#[test]
fn nested_unknown_fastled_guards_remain_visible() {
    let known: HashSet<String> = [
        "FASTLED_AUTORESEARCH_LOW_MEMORY",
        "FL_PLATFORM_HAS_LARGE_MEMORY",
        "FL_IS_ESP32",
        "SOC_WIFI_SUPPORTED",
    ]
    .into_iter()
    .map(str::to_string)
    .collect();
    let refs = scan_active_with_known(
        "#if !defined(FASTLED_AUTORESEARCH_LOW_MEMORY) && !FL_PLATFORM_HAS_LARGE_MEMORY\n\
         #define FASTLED_AUTORESEARCH_LOW_MEMORY 1\n\
         #endif\n\
         #if !(defined(FASTLED_AUTORESEARCH_LOW_MEMORY) && FASTLED_AUTORESEARCH_LOW_MEMORY)\n\
         #if defined(FL_IS_ESP32)\n\
         #include <soc/soc_caps.h>\n\
         #endif\n\
         #if defined(FL_IS_ESP32) && defined(SOC_WIFI_SUPPORTED) && SOC_WIFI_SUPPORTED\n\
         #include <LittleFS.h>\n\
         #endif\n\
         #endif\n",
        &HashMap::new(),
        &DefinedMacros::from_names(known.clone()),
    );
    let paths: Vec<&str> = refs.iter().map(|r| r.path.as_str()).collect();
    assert!(paths.contains(&"LittleFS.h"), "{paths:?}");
}

#[test]
fn cpp14_decimal_digit_separator_does_not_swallow_following_include() {
    let src = "const uint32_t BAUD = 115'200;\n#include <SPI.h>\n";
    let refs = scan(src);
    assert_eq!(refs.len(), 1, "got {refs:?}");
    assert_eq!(refs[0].path, "SPI.h");
    assert_eq!(refs[0].span, Span { line: 2, col: 1 });

    let active_refs = scan_active(src, &HashMap::new());
    assert_eq!(active_refs.len(), 1, "got {active_refs:?}");
    assert_eq!(active_refs[0].path, "SPI.h");
    assert_eq!(active_refs[0].span, Span { line: 2, col: 1 });
}

#[test]
fn cpp14_hex_binary_and_float_digit_separators_do_not_swallow_includes() {
    for src in [
        "const uint32_t MASK = 0x1000'0000;\n#include <SPI.h>\n",
        "const uint16_t WORD = 0xFF'00;\n#include <SPI.h>\n",
        "const uint32_t DEAD = 0xDEAD'BEEF;\n#include <SPI.h>\n",
        "const uint8_t BITS = 0b1010'0101;\n#include <SPI.h>\n",
        "const double PI = 3.141'592;\n#include <SPI.h>\n",
        "const double HALF = .5'0;\n#include <SPI.h>\n",
        "const double EXP = 1e+1'0;\n#include <SPI.h>\n",
        "const double HEXP = 0x1.fp-1'0;\n#include <SPI.h>\n",
        "const uint32_t SUM = size+1'000;\n#include <SPI.h>\n",
        "const uint64_t BILLION = 1'000'000'000;\n#include <SPI.h>\n",
        "const double HFLOAT = 0x1'a.b'cp+1'0;\n#include <SPI.h>\n",
        "115'200\n#include <SPI.h>\n",
    ] {
        let refs = scan(src);
        assert_eq!(refs.len(), 1, "scan failed for {src:?}: {refs:?}");
        assert_eq!(refs[0].path, "SPI.h");

        let active_refs = scan_active(src, &HashMap::new());
        assert_eq!(
            active_refs.len(),
            1,
            "scan_active failed for {src:?}: {active_refs:?}"
        );
        assert_eq!(active_refs[0].path, "SPI.h");
    }
}

#[test]
fn cpp14_digit_separator_same_line_as_quote_char_literal_preserves_quote_parity() {
    // If `115'200` entered CharLit, the opening `'` of `'"'` would close it
    // and the `"` would open StringLit, swallowing `#include <SPI.h>` even
    // with newline recovery for CharLit.
    let src = "const uint32_t BAUD = 115'200; char q = '\"';\n#include <SPI.h>\n";
    let refs = scan(src);
    assert_eq!(refs.len(), 1, "got {refs:?}");
    assert_eq!(refs[0].path, "SPI.h");
}

#[test]
fn genuine_and_prefixed_char_literals_are_still_handled() {
    // Each prefixed char literal contains `"` or `0`/`a` followed by `'"'`.
    // If any prefix (`L'`, `u'`, `U'`, `u8'`) were misclassified as a digit
    // separator, quote parity would invert and `"` would open StringLit and
    // swallow `#include <SPI.h>`.
    for src in [
        "char c = '#';\n#include <SPI.h>\n",
        "char c = '\\'';\n#include <SPI.h>\n",
        "char c = '\\\\';\n#include <SPI.h>\n",
        "auto c = L'#'; auto q = L'\"';\n#include <SPI.h>\n",
        "auto c = u'#'; auto q = u'\"';\n#include <SPI.h>\n",
        "auto c = U'#'; auto q = U'\"';\n#include <SPI.h>\n",
        "auto c = u8'#'; auto q = u8'\"';\n#include <SPI.h>\n",
        "auto c = u8'0'; char q = '\"';\n#include <SPI.h>\n",
        "u8'0'; char q = '\"';\n#include <SPI.h>\n",
        "auto c = u8'a'; char q = '\"';\n#include <SPI.h>\n",
        "char c = '\\''; const char* s = \"#include <evil.h>\";\n#include <SPI.h>\n",
    ] {
        let refs = scan(src);
        assert_eq!(refs.len(), 1, "scan failed for {src:?}: {refs:?}");
        assert_eq!(refs[0].path, "SPI.h");
    }
}

#[test]
fn unclosed_char_literal_recovers_on_unescaped_newline() {
    for src in [
        "#if 0\ndon't forget this note\n#endif\n#include <SPI.h>\n",
        "char broken = 'x\n#include <SPI.h>\n",
        "char broken = 'x\r\n#include <SPI.h>\r\n",
    ] {
        let refs = scan(src);
        assert_eq!(refs.len(), 1, "scan failed for {src:?}: {refs:?}");
        assert_eq!(refs[0].path, "SPI.h");
    }
}

#[test]
fn active_scan_ignores_ifdef_inside_block_comment() {
    let src = "/*\n#ifdef NEVER_DEFINED\n*/\n#include <SPI.h>\n";
    let refs = scan_active(src, &HashMap::new());
    let paths: Vec<&str> = refs.iter().map(|r| r.path.as_str()).collect();
    assert_eq!(paths, vec!["SPI.h"], "got {refs:?}");
    assert_eq!(refs[0].span, Span { line: 4, col: 1 });
}

#[test]
fn active_scan_ignores_ifdef_inside_raw_string() {
    let src = "const char* doc = R\"(\n#ifdef NEVER_DEFINED\n)\";\n#include <Wire.h>\n";
    let refs = scan_active(src, &HashMap::new());
    let paths: Vec<&str> = refs.iter().map(|r| r.path.as_str()).collect();
    assert_eq!(paths, vec!["Wire.h"], "got {refs:?}");
    assert_eq!(refs[0].span, Span { line: 4, col: 1 });
}

#[test]
fn active_scan_ignores_undef_inside_block_comment() {
    let src =
        "#define USE_SPI 1\n/*\n#undef USE_SPI\n*/\n#ifdef USE_SPI\n#include <SPI.h>\n#endif\n";
    let refs = scan_active(src, &HashMap::new());
    let paths: Vec<&str> = refs.iter().map(|r| r.path.as_str()).collect();
    assert_eq!(paths, vec!["SPI.h"], "got {refs:?}");
    let defs = active_defines(src, &HashMap::new());
    assert_eq!(defs.get("USE_SPI").map(String::as_str), Some("1"));
}

#[test]
fn active_scan_ignores_directives_inside_custom_delim_raw_string() {
    let src = "const char* doc = R\"TAG(\n#if 0\n)TAG\";\n#define USE_WIRE 1\n#ifdef USE_WIRE\n#include <Wire.h>\n#endif\n";
    let refs = scan_active(src, &HashMap::new());
    let paths: Vec<&str> = refs.iter().map(|r| r.path.as_str()).collect();
    assert_eq!(paths, vec!["Wire.h"], "got {refs:?}");

    let src2 = "const char* doc = u8R\"TAG(\n#ifdef NEVER_DEFINED\n)TAG\";\n#include <Wire.h>\n";
    let refs2 = scan_active(src2, &HashMap::new());
    let paths2: Vec<&str> = refs2.iter().map(|r| r.path.as_str()).collect();
    assert_eq!(paths2, vec!["Wire.h"], "got {refs2:?}");
}

#[test]
fn active_scan_handles_inline_block_comments_before_and_around_hash() {
    let src = "/* leading */ #define USE_SPI 1\n\
               /* a */ # /* b */ ifdef /* c */ USE_SPI\n\
               #include <SPI.h>\n\
               #endif\n";
    let refs = scan_active(src, &HashMap::new());
    let paths: Vec<&str> = refs.iter().map(|r| r.path.as_str()).collect();
    assert_eq!(paths, vec!["SPI.h"], "got {refs:?}");

    let pruned = "/* leading */ # /* mid */ ifdef NEVER_DEFINED\n\
                  #include <dead.h>\n\
                  #endif\n\
                  #include <alive.h>\n";
    let refs = scan_active(pruned, &HashMap::new());
    let paths: Vec<&str> = refs.iter().map(|r| r.path.as_str()).collect();
    assert_eq!(paths, vec!["alive.h"], "got {refs:?}");
}

#[test]
fn active_scan_tracks_block_comment_opened_on_directive_line() {
    let src = "#define USE_SPI 1 /* comment\n\
               #undef USE_SPI\n\
               #include <evil.h>\n\
               */\n\
               #ifdef USE_SPI\n\
               #include <SPI.h>\n\
               #endif\n";
    let refs = scan_active(src, &HashMap::new());
    let paths: Vec<&str> = refs.iter().map(|r| r.path.as_str()).collect();
    assert_eq!(paths, vec!["SPI.h"], "got {refs:?}");
}

#[test]
fn active_scan_does_not_open_block_comment_or_raw_string_inside_literals_or_line_comments() {
    for src in [
        "const char* s = \"/*\";\n#ifdef NEVER_DEFINED\n#include <dead.h>\n#endif\n#include <SPI.h>\n",
        "const char* s = \"R\\\"(\";\n#ifdef NEVER_DEFINED\n#include <dead.h>\n#endif\n#include <SPI.h>\n",
        "// /* not a block comment\n#ifdef NEVER_DEFINED\n#include <dead.h>\n#endif\n#include <SPI.h>\n",
        "// R\"( not a raw string\n#ifdef NEVER_DEFINED\n#include <dead.h>\n#endif\n#include <SPI.h>\n",
        "char c = '\"'; /* real comment\n#ifdef NEVER_DEFINED\n*/\n#include <SPI.h>\n",
        "const uint32_t BAUD = 115'200; /* real comment\n#ifdef NEVER_DEFINED\n*/\n#include <SPI.h>\n",
    ] {
        let refs = scan_active(src, &HashMap::new());
        let paths: Vec<&str> = refs.iter().map(|r| r.path.as_str()).collect();
        assert_eq!(paths, vec!["SPI.h"], "failed for {src:?}: got {refs:?}");
    }
}

#[test]
fn active_scan_self_include_guard_ignores_leading_block_comment() {
    let known: HashSet<String> = ["FOO_H".to_string(), "LOCAL_FEATURE".to_string()].into();
    let src = "/*\n#ifdef EXAMPLE\n#endif\n*/\n\
               #ifndef FOO_H\n\
               #define FOO_H\n\
               #define LOCAL_FEATURE 1\n\
               #ifdef LOCAL_FEATURE\n\
               #include <wanted.h>\n\
               #else\n\
               #include <unwanted.h>\n\
               #endif\n\
               #endif\n";
    let refs = scan_active_with_known(
        src,
        &HashMap::new(),
        &DefinedMacros::from_names(known.clone()),
    );
    let paths: Vec<&str> = refs.iter().map(|r| r.path.as_str()).collect();
    assert_eq!(paths, vec!["wanted.h"], "got {refs:?}");
}

#[test]
fn active_scan_handles_block_comment_in_if_condition() {
    let mut defines = HashMap::new();
    defines.insert("A".to_string(), "1".to_string());
    defines.insert("B".to_string(), "1".to_string());
    let src = "#if defined(A) /* comment */ && defined(B)\n\
               #include <SPI.h>\n\
               #endif\n";
    let refs = scan_active(src, &defines);
    let paths: Vec<&str> = refs.iter().map(|r| r.path.as_str()).collect();
    assert_eq!(paths, vec!["SPI.h"], "got {refs:?}");

    // When B is absent, the RHS after the inline comment must still be evaluated.
    defines.remove("B");
    let pruned = scan_active(src, &defines);
    assert!(
        pruned.is_empty(),
        "RHS after inline comment must prune when B is absent: {pruned:?}"
    );
}

#[test]
fn active_scan_handles_multiline_block_comment_closing_before_directive() {
    let src = "/* header\n*/ #ifdef NEVER_DEFINED\n#include <dead.h>\n#endif\n#include <SPI.h>\n";
    let refs = scan_active(src, &HashMap::new());
    let paths: Vec<&str> = refs.iter().map(|r| r.path.as_str()).collect();
    assert_eq!(paths, vec!["SPI.h"], "got {refs:?}");
    assert_eq!(refs[0].span, Span { line: 5, col: 1 });

    // When code preceded `/*`, `#ifdef` after `*/` is NOT at line start.
    let not_directive = "int x = 1; /* comment\n*/ #ifdef NEVER_DEFINED\n#include <SPI.h>\n";
    let refs = scan_active(not_directive, &HashMap::new());
    let paths: Vec<&str> = refs.iter().map(|r| r.path.as_str()).collect();
    assert_eq!(paths, vec!["SPI.h"], "got {refs:?}");
}

#[test]
fn active_scan_tracks_raw_string_opened_on_define_and_inside_dead_branch() {
    let define_raw =
        "#define DOC R\"TAG(\n#ifdef NEVER_DEFINED\n#include <evil.h>\n)TAG\"\n#include <SPI.h>\n";
    let refs = scan_active(define_raw, &HashMap::new());
    let paths: Vec<&str> = refs.iter().map(|r| r.path.as_str()).collect();
    assert_eq!(paths, vec!["SPI.h"], "got {refs:?}");
    assert_eq!(refs[0].span, Span { line: 5, col: 1 });

    let dead_raw = "#ifdef NEVER_DEFINED\nconst char* s = R\"TAG(\n#endif\n)TAG\";\n#include <dead.h>\n#endif\n#include <SPI.h>\n";
    let refs = scan_active(dead_raw, &HashMap::new());
    let paths: Vec<&str> = refs.iter().map(|r| r.path.as_str()).collect();
    assert_eq!(paths, vec!["SPI.h"], "got {refs:?}");
    assert_eq!(refs[0].span, Span { line: 7, col: 1 });
}

#[test]
fn active_scan_handles_crlf_and_utf8_around_comments_and_raw_strings() {
    let crlf = "/*\r\n#ifdef NEVER_DEFINED\r\n*/\r\nconst char* s = R\"(\r\n#if 0\r\n)\";\r\n#define USE_SPI 1\r\n#ifdef USE_SPI\r\n#include <SPI.h>\r\n#endif\r\n";
    let refs = scan_active(crlf, &HashMap::new());
    let paths: Vec<&str> = refs.iter().map(|r| r.path.as_str()).collect();
    assert_eq!(paths, vec!["SPI.h"], "got {refs:?}");
    assert_eq!(refs[0].span, Span { line: 9, col: 1 });

    let utf8 = "/* café\n#ifdef NEVER_DEFINED\n*/\n#define USE_SPI 1 // résumé\n#ifdef /* 日本語 */ USE_SPI\n#include <SPI.h>\n#endif\n";
    let refs = scan_active(utf8, &HashMap::new());
    let paths: Vec<&str> = refs.iter().map(|r| r.path.as_str()).collect();
    assert_eq!(paths, vec!["SPI.h"], "got {refs:?}");
}

#[test]
fn defined_macro_names_ignores_block_comments_and_raw_strings() {
    let src = "/*\n#define COMMENTED_OUT 1\n*/\nconst char* s = R\"(\n#define IN_RAW 1\n)\";\n#define REAL_MACRO 1\n";
    let names = defined_macro_names(src);
    assert_eq!(names, vec!["REAL_MACRO"]);
}

#[test]
fn scan_handles_block_comment_before_the_hash() {
    // FastLED/fbuild#2350: a `/* ... */` comment that only follows line-leading
    // whitespace must not clear "at line start in code", so the `#` still opens
    // a directive (the comment collapses to a space in translation phase 3).
    let refs = scan("/* note */ #include <SPI.h>\n");
    let paths: Vec<&str> = refs.iter().map(|r| r.path.as_str()).collect();
    assert_eq!(paths, vec!["SPI.h"], "got {refs:?}");
    assert_eq!(first(&refs).span, Span { line: 1, col: 12 });
}

#[test]
fn scan_handles_block_comments_inside_the_directive() {
    for src in [
        "# /* note */ include <SPI.h>\n",
        "#include /* note */ <SPI.h>\n",
        "# /* a */ include /* b */ <SPI.h>\n",
        "  #  /* a */  include  /* b */  \"local.h\"\n",
    ] {
        let refs = scan(src);
        assert_eq!(refs.len(), 1, "source {src:?} got {refs:?}");
        let expected = if src.contains('<') {
            "SPI.h"
        } else {
            "local.h"
        };
        assert_eq!(refs[0].path, expected, "source {src:?} got {refs:?}");
    }
}

#[test]
fn scan_handles_multiline_block_comment_closing_before_the_hash() {
    let refs = scan("/* note\n   more */ #include <SPI.h>\n");
    let paths: Vec<&str> = refs.iter().map(|r| r.path.as_str()).collect();
    assert_eq!(paths, vec!["SPI.h"], "got {refs:?}");
    assert_eq!(first(&refs).span, Span { line: 2, col: 12 });
}

#[test]
fn scan_rejects_hash_after_code_that_only_then_opens_a_block_comment() {
    for src in [
        "int x = 0; /* note */ #include <SPI.h>\n",
        "int x = 0; /* note */ # /* mid */ include <SPI.h>\n",
    ] {
        let refs = scan(src);
        assert!(refs.is_empty(), "source {src:?} got {refs:?}");
    }
}

#[test]
fn scan_does_not_hang_on_unterminated_comment_inside_a_directive() {
    // The comment never closes, so the following line is comment content: it
    // must be ignored (and the scan must terminate).
    let refs = scan("# /* unterminated\n#include <SPI.h>\n");
    assert!(refs.is_empty(), "got {refs:?}");
}

#[test]
fn active_scan_handles_inline_block_comments_around_include() {
    for src in [
        "/* note */ #include <SPI.h>\n",
        "# /* note */ include <SPI.h>\n",
        "#include /* note */ <SPI.h>\n",
        "#/*a*/include/*b*/<SPI.h>\n",
    ] {
        let refs = scan_active(src, &HashMap::new());
        let paths: Vec<&str> = refs.iter().map(|r| r.path.as_str()).collect();
        assert_eq!(paths, vec!["SPI.h"], "source {src:?} got {refs:?}");
    }

    let prefixed = "int x = 0; /* note */ #include <SPI.h>\n";
    let refs = scan_active(prefixed, &HashMap::new());
    assert!(refs.is_empty(), "got {refs:?}");
}
