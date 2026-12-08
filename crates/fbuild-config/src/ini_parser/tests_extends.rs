//! Tests for `extends` inheritance: diamond DAGs, multi-line lists,
//! `env:`-prefixed section parents, and cycle detection.

use std::collections::HashSet;
use std::io::Write;

use fbuild_core::FbuildError;
use tempfile::NamedTempFile;

use super::PlatformIOConfig;
use super::parser::{parse_ini, resolve_section};

fn write_ini(content: &str) -> NamedTempFile {
    let mut f = NamedTempFile::new_in(fbuild_paths::temp_subdir("fbuild-config-ini-extends-tests"))
        .unwrap();
    f.write_all(content.as_bytes()).unwrap();
    f.flush().unwrap();
    f
}

#[test]
fn diamond_extends_non_env_sections_succeeds_with_later_parent_precedence() {
    let f = write_ini(
        "\
[common]
platform = espressif32
board = esp32dev
shared_key = from_common
override_key = from_common

[wifi]
extends = common
override_key = from_wifi
wifi_only = 1

[ble]
extends = common
override_key = from_ble
ble_only = 1

[env:app]
extends = wifi, ble
app_only = 1
",
    );
    let config = PlatformIOConfig::from_path(f.path()).unwrap();
    let app = config.get_env_config("app").unwrap();
    assert_eq!(app.get("platform").unwrap(), "espressif32");
    assert_eq!(app.get("board").unwrap(), "esp32dev");
    assert_eq!(app.get("shared_key").unwrap(), "from_common");
    assert_eq!(app.get("wifi_only").unwrap(), "1");
    assert_eq!(app.get("ble_only").unwrap(), "1");
    assert_eq!(app.get("override_key").unwrap(), "from_ble");
    assert_eq!(app.get("app_only").unwrap(), "1");
}

#[test]
fn diamond_extends_env_sections_succeeds_with_later_parent_precedence() {
    let f = write_ini(
        "\
[env:common]
platform = espressif32
board = esp32dev
override_key = from_common

[env:wifi]
extends = env:common
override_key = from_wifi
wifi_only = 1

[env:ble]
extends = env:common
override_key = from_ble
ble_only = 1

[env:app]
extends = env:wifi, env:ble
board = esp32-s3-devkitc-1
",
    );
    let config = PlatformIOConfig::from_path(f.path()).unwrap();
    let app = config.get_env_config("app").unwrap();
    assert_eq!(app.get("platform").unwrap(), "espressif32");
    assert_eq!(app.get("board").unwrap(), "esp32-s3-devkitc-1");
    assert_eq!(app.get("wifi_only").unwrap(), "1");
    assert_eq!(app.get("ble_only").unwrap(), "1");
    assert_eq!(app.get("override_key").unwrap(), "from_ble");
}

#[test]
fn multiline_extends_in_resolve_env_and_resolve_section() {
    let f = write_ini(
        "\
[base1]
platform = espressif32
k1 = v1
winner = base1

[base2]
board = esp32dev
k2 = v2
winner = base2

[mid]
extends =
    base1
    base2
mid_key = yes

[env:app_newlines]
extends =
    base1
    base2
framework = arduino

[env:app_mixed]
extends = base1,
    base2
framework = espidf

[env:app_via_mid]
extends = mid
",
    );
    let config = PlatformIOConfig::from_path(f.path()).unwrap();

    for env_name in ["app_newlines", "app_mixed", "app_via_mid"] {
        let env = config.get_env_config(env_name).unwrap();
        assert_eq!(env.get("platform").unwrap(), "espressif32", "{env_name}");
        assert_eq!(env.get("board").unwrap(), "esp32dev", "{env_name}");
        assert_eq!(env.get("k1").unwrap(), "v1", "{env_name}");
        assert_eq!(env.get("k2").unwrap(), "v2", "{env_name}");
        assert_eq!(env.get("winner").unwrap(), "base2", "{env_name}");
    }
    let via_mid = config.get_env_config("app_via_mid").unwrap();
    assert_eq!(via_mid.get("mid_key").unwrap(), "yes");
}

#[test]
fn multiline_and_diamond_extends_in_variable_interpolation() {
    let f = write_ini(
        "\
[common]
common_flag = -DCOMMON

[base1]
extends = common
build_flags = -DBASE1
shared = from_base1

[base2]
extends = common
lib_deps = FastLED
shared = from_base2

[mid]
extends =
    base1
    base2

[env:app]
platform = espressif32
board = esp32dev
build_flags = ${mid.build_flags} ${mid.common_flag}
lib_deps = ${mid.lib_deps}
winner = ${mid.shared}
",
    );
    let config = PlatformIOConfig::from_path(f.path()).unwrap();
    let flags = config.get_build_flags("app").unwrap();
    assert_eq!(flags, vec!["-DBASE1", "-DCOMMON"]);
    assert_eq!(config.get_lib_deps("app").unwrap(), vec!["FastLED"]);
    let app = config.get_env_config("app").unwrap();
    assert_eq!(app.get("winner").unwrap(), "from_base2");
}

#[test]
fn non_env_section_extending_env_prefix_inherits_base_env_defaults() {
    let content = "\
[env]
framework = arduino
monitor_speed = 115200

[other]
framework = espidf

[env:base]
platform = espressif32
board = esp32dev

[mid]
extends = env:base
mid_flag = 1

[env:app]
extends = other, mid
interp_framework = ${mid.framework}
";

    // Direct resolve_section must strip `env:` and dispatch to resolve_env,
    // preserving [env] base defaults.
    let sections = parse_ini(content).unwrap();
    let mid = resolve_section(&sections, "mid", &mut HashSet::new()).unwrap();
    assert_eq!(mid.get("platform").map(String::as_str), Some("espressif32"));
    assert_eq!(mid.get("board").map(String::as_str), Some("esp32dev"));
    assert_eq!(mid.get("framework").map(String::as_str), Some("arduino"));
    assert_eq!(mid.get("monitor_speed").map(String::as_str), Some("115200"));
    assert_eq!(mid.get("mid_flag").map(String::as_str), Some("1"));

    // End-to-end: [mid] extends env:base (which inherits [env] framework=arduino),
    // so `extends = other, mid` overrides [other]'s framework=espidf.
    let f = write_ini(content);
    let config = PlatformIOConfig::from_path(f.path()).unwrap();
    let app = config.get_env_config("app").unwrap();
    assert_eq!(app.get("framework").unwrap(), "arduino");
    assert_eq!(app.get("monitor_speed").unwrap(), "115200");
    assert_eq!(app.get("interp_framework").unwrap(), "arduino");
}

#[test]
fn circular_extends_still_returns_config_error() {
    let cases = [
        (
            "self env cycle",
            "\
[env:a]
extends = env:a
",
        ),
        (
            "two-node env cycle",
            "\
[env:a]
extends = env:b

[env:b]
extends = env:a
",
        ),
        (
            "non-env section cycle",
            "\
[a]
extends = b

[b]
extends = a

[env:app]
extends = a
",
        ),
        (
            "mixed env and section cycle",
            "\
[mid]
extends = env:app

[env:app]
extends = mid
",
        ),
    ];

    for (label, content) in cases {
        let f = write_ini(content);
        let err = PlatformIOConfig::from_path(f.path())
            .err()
            .unwrap_or_else(|| panic!("expected circular extends error for {label}"));
        assert!(
            matches!(err, FbuildError::ConfigError(ref msg) if msg.contains("circular extends")),
            "unexpected error for {label}: {err:?}"
        );
    }
}

#[test]
fn variable_interpolation_handles_circular_section_extends_gracefully() {
    let f = write_ini(
        "\
[a]
extends = b

[b]
extends = a

[env:app]
platform = atmelavr
board = uno
note = ${a.missing}
",
    );
    let config = PlatformIOConfig::from_path(f.path()).unwrap();
    let app = config.get_env_config("app").unwrap();
    assert_eq!(app.get("note").unwrap(), "${a.missing}");
}
