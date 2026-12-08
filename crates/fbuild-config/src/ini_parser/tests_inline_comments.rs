//! Tests for quote-aware inline comments, tab-delimited comments,
//! and trailing inline comments on `[section]` headers (FastLED/fbuild#2304).

use std::io::Write;

use tempfile::NamedTempFile;

use super::PlatformIOConfig;
use super::parser::parse_ini;
use super::values::strip_inline_comment;

fn write_ini(content: &str) -> NamedTempFile {
    let mut f = NamedTempFile::new_in(fbuild_paths::temp_subdir(
        "fbuild-config-ini-inline-comment-tests",
    ))
    .unwrap();
    f.write_all(content.as_bytes()).unwrap();
    f.flush().unwrap();
    f
}

#[test]
fn strip_inline_comment_preserves_quoted_hash_and_semicolon() {
    assert_eq!(
        strip_inline_comment(r#"-DMSG="Hello # world" ; real comment"#),
        r#"-DMSG="Hello # world""#
    );
    assert_eq!(
        strip_inline_comment(r#"-DMSG="Hello # world""#),
        r#"-DMSG="Hello # world""#
    );
    assert_eq!(
        strip_inline_comment(r#"-DMAP="a ; b" # trailing comment"#),
        r#"-DMAP="a ; b""#
    );
    assert_eq!(strip_inline_comment(r#"-DMAP="a ; b""#), r#"-DMAP="a ; b""#);
    assert_eq!(
        strip_inline_comment(r#"-DMSG='Hello # world' ; comment"#),
        r#"-DMSG='Hello # world'"#
    );
    assert_eq!(
        strip_inline_comment(r#"-DMAP='a ; b' # comment"#),
        r#"-DMAP='a ; b'"#
    );
    assert_eq!(
        strip_inline_comment(r##"-DMSG="say \"# hi\"" ; comment"##),
        r##"-DMSG="say \"# hi\"""##
    );
    assert_eq!(
        strip_inline_comment(r##"-DMSG='it\'s # ok' ; comment"##),
        r##"-DMSG='it\'s # ok'"##
    );
    assert_eq!(
        strip_inline_comment(r#"-DPATH="C:\\" ; comment"#),
        r#"-DPATH="C:\\""#
    );
    assert_eq!(
        strip_inline_comment(r#"-DFOO=\"Bar\" ; comment"#),
        r#"-DFOO=\"Bar\""#
    );
    assert_eq!(
        strip_inline_comment(r#"-DMSG="héllo # 世界" ; café"#),
        r#"-DMSG="héllo # 世界""#
    );
    assert_eq!(
        strip_inline_comment(r#"-DMSG="a" ; don't truncate"#),
        r#"-DMSG="a""#
    );
    assert_eq!(strip_inline_comment(r#"-DMSG="a";b"#), r#"-DMSG="a";b"#);
}

#[test]
fn strip_inline_comment_recognizes_tab_and_preserves_unspaced_markers() {
    assert_eq!(strip_inline_comment("uno\t; tab comment"), "uno");
    assert_eq!(strip_inline_comment("uno\t# tab comment"), "uno");
    assert_eq!(
        strip_inline_comment("https://example.com#v1"),
        "https://example.com#v1"
    );
    assert_eq!(strip_inline_comment("-DFOO#bar"), "-DFOO#bar");
    assert_eq!(strip_inline_comment("foo;bar"), "foo;bar");
    assert_eq!(strip_inline_comment("#include <foo>"), "#include <foo>");
}

#[test]
fn parse_ini_supports_section_header_inline_comments_without_leaking_keys() {
    let content = "\
[platformio]
default_envs = uno
[env:uno] ; Arduino Uno
board = uno
[env:esp32] # ESP32 target
board = esp32dev
[env:mega]\t; Mega 2560
board = megaatmega2560
[env:nano] ; board = ignored [legacy]
board = nanoatmega328
";
    let sections = parse_ini(content).unwrap();
    let pio = sections.get("platformio").unwrap();
    assert_eq!(pio.get("default_envs").map(String::as_str), Some("uno"));
    assert!(
        !pio.contains_key("board"),
        "board key leaked into [platformio]: {pio:?}"
    );
    assert_eq!(
        sections
            .get("env:uno")
            .and_then(|s| s.get("board"))
            .map(String::as_str),
        Some("uno")
    );
    assert_eq!(
        sections
            .get("env:esp32")
            .and_then(|s| s.get("board"))
            .map(String::as_str),
        Some("esp32dev")
    );
    assert_eq!(
        sections
            .get("env:mega")
            .and_then(|s| s.get("board"))
            .map(String::as_str),
        Some("megaatmega2560")
    );
    assert_eq!(
        sections
            .get("env:nano")
            .and_then(|s| s.get("board"))
            .map(String::as_str),
        Some("nanoatmega328")
    );

    let f = write_ini(content);
    let config = PlatformIOConfig::from_path(f.path()).unwrap();
    assert_eq!(
        config.get_environments(),
        vec!["esp32", "mega", "nano", "uno"]
    );
    assert_eq!(config.get_default_environment(), Some("uno"));
    assert_eq!(
        config
            .get_env_config("uno")
            .unwrap()
            .get("board")
            .map(String::as_str),
        Some("uno")
    );
}

#[test]
fn end_to_end_quoted_build_flags_and_tab_comments() {
    let f = write_ini(
        "\
[env:uno] ; Arduino Uno
platform = atmelavr\t; AVR platform
board = uno\t# Uno board
framework = arduino
build_flags =
    -DMSG=\"Hello # world\" ; real comment
    -DMAP=\"a ; b\"\t# tab comment
",
    );
    let config = PlatformIOConfig::from_path(f.path()).unwrap();
    let env = config.get_env_config("uno").unwrap();
    assert_eq!(env.get("platform").map(String::as_str), Some("atmelavr"));
    assert_eq!(env.get("board").map(String::as_str), Some("uno"));
    assert_eq!(
        config.get_build_flags("uno").unwrap(),
        vec!["-DMSG=Hello # world", "-DMAP=a ; b"]
    );
}
