//! Comments inside a function signature must not reach the generated
//! prototype: it is joined onto one line, so a `//` would swallow the rest of
//! it. Split from `tests.rs` to keep it under the 1000-LOC gate.

use super::tests::setup_project;
use super::*;

#[track_caller]
fn assert_prototypes(source: &str, expected: &[&str]) {
    assert_eq!(
        extract_function_prototypes(source),
        expected,
        "source: {source}"
    );
}

#[test]
fn line_comment_between_parameters_is_dropped() {
    assert_prototypes(
        "void foo(int a, // first\n         int b) {}\n",
        &["void foo(int a, int b)"],
    );
}

#[test]
fn line_comment_punctuation_is_not_parsed_as_code() {
    for comment in [
        "// one, two",
        "// closes )",
        "// opens ( and [ and { and <",
        "// don't",
        "// say \"hi",
        "// x = 1",
        "// see std::min",
        "// not /* a block",
        "// continued \\\n   still, a ) comment",
    ] {
        assert_prototypes(
            &format!("void foo(int a = 1, {comment}\n         int b = 2) {{}}\n"),
            &["void foo(int a, int b)"],
        );
    }
}

#[test]
fn line_comment_after_the_last_parameter_is_dropped() {
    assert_prototypes(
        "void foo(int a, // first\n         int b  // second\n         ) {}\n",
        &["void foo(int a, int b)"],
    );
}

#[test]
fn comment_before_a_separating_comma_is_dropped() {
    assert_prototypes(
        "void foo(int a = 1 // one, or\n         , int b) {}\n",
        &["void foo(int a, int b)"],
    );
}

#[test]
fn block_comments_are_dropped_without_joining_tokens() {
    assert_prototypes(
        "void foo(int/**/a, /* x, ) = ' */ int b /* multi\n line // */, int c) {}\n",
        &["void foo(int a,   int b, int c)"],
    );
}

#[test]
fn comment_markers_inside_default_literals_are_not_comments() {
    for literal in [
        "\"//\"",
        "\"/* , ) */\"",
        "\"\\\"//\"",
        "'/'",
        "'*'",
        "'/*'",
        "'\\''",
    ] {
        assert_prototypes(
            &format!("void foo(T a = {literal}, // note\n         int b = 2) {{}}\n"),
            &["void foo(T a, int b)"],
        );
    }
}

#[test]
fn comments_outside_the_parameter_list_are_dropped() {
    assert_prototypes(
        "int // result\nfoo(int a) // why, (really)\n{ return a; }\n",
        &["int foo(int a)"],
    );
    assert_prototypes(
        "template <typename T> // any T\nT twice(T value) { return value + value; }\n",
        &["template <typename T> T twice(T value)"],
    );
}

#[test]
fn commented_arduino_entry_points_are_still_recognised() {
    assert_prototypes(
        "void setup() // runs once\n{}\nvoid loop(/* nothing */) {}\n",
        &[],
    );
}

#[test]
fn generated_sketch_keeps_the_comment_only_in_the_body() {
    let (_tmp, src_dir, build_dir) = setup_project(&[(
        "sketch.ino",
        "void setup() { foo(1, 2); }\nvoid loop() {}\n\
         void foo(int a, // first\n         int b) {}\n",
    )]);
    let sources = SourceScanner::new(&src_dir, &build_dir)
        .scan_sketch_sources()
        .unwrap();
    let content = std::fs::read_to_string(&sources[0]).unwrap();
    let (prelude, body) = content.split_once("#line 1 ").unwrap();
    assert!(prelude.contains("void foo(int a, int b);\n"), "{prelude}");
    assert!(body.contains("void foo(int a, // first\n         int b) {}"));
}
