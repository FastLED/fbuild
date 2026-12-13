//! Unit tests for [`super::parse_dependencies`] (FastLED/fbuild#2310).
//!
//! Every case here is a depfile gcc can actually emit; the RED half of each
//! pair is the pre-fix `split_whitespace()`-then-unescape code, which split an
//! escaped space before it could be rejoined.

use super::*;

fn parsed(input: &str) -> Vec<String> {
    parse_dependencies(input)
}

#[test]
fn escaped_space_keeps_a_path_in_one_piece() {
    let deps = parsed("obj/main.o: src/main.c /tmp/My\\ Project/inc/cfg.h\n");
    assert_eq!(deps, vec!["src/main.c", "/tmp/My Project/inc/cfg.h"]);
}

#[test]
fn several_escaped_spaces_in_one_path() {
    let deps = parsed("a.o: /tmp/My\\ Big\\ Project/inc/my\\ header.h\n");
    assert_eq!(deps, vec!["/tmp/My Big Project/inc/my header.h"]);
}

#[test]
fn escaped_tab_is_a_literal_tab() {
    let deps = parsed("a.o: /tmp/My\\\tProject/inc.h\n");
    assert_eq!(deps, vec!["/tmp/My\tProject/inc.h"]);
}

#[test]
fn line_continuation_joins_the_rule() {
    let text = "a.o: src.c \\\n /tmp/My\\ Project/inc.h \\\n b.h\n";
    assert_eq!(parsed(text), vec!["src.c", "/tmp/My Project/inc.h", "b.h"]);
}

#[test]
fn crlf_line_continuation_joins_the_rule() {
    let text = "a.o: src.c \\\r\n /tmp/My\\ Project/inc.h\r\n";
    assert_eq!(parsed(text), vec!["src.c", "/tmp/My Project/inc.h"]);
}

#[test]
fn doubled_dollar_is_a_literal_dollar() {
    let deps = parsed("a.o: /tmp/$$cash/inc.h\n");
    assert_eq!(deps, vec!["/tmp/$cash/inc.h"]);
}

#[test]
fn target_is_never_returned_as_a_dependency() {
    let deps = parsed("build/obj/main.o: src/main.c inc/cfg.h\n");
    assert_eq!(deps, vec!["src/main.c", "inc/cfg.h"]);
}

#[test]
fn windows_target_with_forward_slashes_splits_on_the_rule_colon() {
    let deps = parsed("C:/work/obj/main.o: src/main.c inc\\cfg.h\n");
    assert_eq!(deps, vec!["src/main.c", "inc\\cfg.h"]);
}

#[test]
fn windows_drive_colon_in_the_target_is_not_the_rule_separator() {
    let deps = parsed("C:\\work\\obj\\main.o: src/main.c\r\n");
    assert_eq!(deps, vec!["src/main.c"]);
}

#[test]
fn backslashes_before_ordinary_characters_are_preserved() {
    // GNU Make does not treat `\i` or `\a` as escapes; a Windows prerequisite
    // spelling must survive untouched.
    let deps = parsed("a.o: C:\\work\\inc\\a.h\n");
    assert_eq!(deps, vec!["C:\\work\\inc\\a.h"]);
}

#[test]
fn escaped_hash_is_a_literal_hash() {
    let deps = parsed("a.o: /tmp/c\\#sharp/inc.h\n");
    assert_eq!(deps, vec!["/tmp/c#sharp/inc.h"]);
}

#[test]
fn tabs_and_repeated_spaces_are_collapsed() {
    let deps = parsed("a.o:\tsrc.c\t\t inc.h   other.h\n");
    assert_eq!(deps, vec!["src.c", "inc.h", "other.h"]);
}

#[test]
fn empty_prerequisite_list_yields_nothing() {
    assert!(parsed("a.o: \n").is_empty());
    assert!(parsed("").is_empty());
    assert!(parsed("   \n\t").is_empty());
}

#[test]
fn a_file_without_a_rule_separator_is_tokenized_whole() {
    // Historical behaviour: no `: ` separator means the whole text is the
    // dependency list (some tools emit a bare list).
    assert_eq!(parsed("src.c inc.h\n"), vec!["src.c", "inc.h"]);
}

#[test]
fn a_colon_without_following_whitespace_is_not_a_separator() {
    let deps = parsed("weird:name.o: src.c\n");
    assert_eq!(deps, vec!["src.c"]);
}

#[test]
fn terminal_rule_colon_means_no_prerequisites() {
    assert!(parsed("a.o:").is_empty());
    assert!(parsed("x:").is_empty());
}

#[test]
fn even_backslashes_before_a_space_end_the_prerequisite() {
    assert_eq!(parsed(r"a.o: dir\\ next.h"), vec![r"dir\", "next.h"]);
}

#[test]
fn odd_backslashes_before_a_space_escape_it() {
    assert_eq!(parsed(r"a.o: a\\\ b.h"), vec![r"a\ b.h"]);
}

#[test]
fn gcc_hash_quoting_preserves_backslashes_before_the_escape() {
    assert_eq!(parsed(r"a.o: a\\#b.h"), vec![r"a\#b.h"]);
}
