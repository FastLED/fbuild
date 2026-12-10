//! Tests for `${sysenv.<VAR>}` variable interpolation in `platformio.ini`.

use std::collections::{BTreeMap, HashMap};
use std::io::Write;

use tempfile::NamedTempFile;

use super::PlatformIOConfig;
use crate::pio_env::PioEnvOverrides;

fn write_ini(content: &str) -> NamedTempFile {
    let mut f =
        NamedTempFile::new_in(fbuild_paths::temp_subdir("fbuild-config-ini-sysenv-tests")).unwrap();
    f.write_all(content.as_bytes()).unwrap();
    f.flush().unwrap();
    f
}

fn overrides(pairs: &[(&str, &str)]) -> PioEnvOverrides {
    PioEnvOverrides::from_map(
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect::<BTreeMap<_, _>>(),
    )
}

fn env_map(pairs: &[(&str, &str)]) -> HashMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
        .collect()
}

#[test]
fn sysenv_expands_in_build_flags_with_injected_env() {
    let f = write_ini(
        r#"
[env:app]
platform = espressif32
board = esp32dev
framework = arduino
build_flags = -DVER="\"${sysenv.MY_VER}\""
"#,
    );
    let config =
        PlatformIOConfig::from_path_with_overrides(f.path(), overrides(&[("MY_VER", "1.2.3")]))
            .unwrap();
    let flags = config.get_build_flags("app").unwrap();
    assert_eq!(flags, vec!["-DVER=\"1.2.3\""]);
}

#[test]
fn sysenv_unset_variable_expands_to_empty_string() {
    let f = write_ini(
        r#"
[env:app]
platform = espressif32
board = esp32dev
build_flags =
    -DKEEP=1
    ${sysenv.FBUILD_TEST_UNSET_VAR_2323}
    -DOPT=${sysenv.FBUILD_TEST_UNSET_VAR_2323}
note = prefix_${sysenv.FBUILD_TEST_UNSET_VAR_2323}_suffix
"#,
    );
    let config = PlatformIOConfig::from_path_with_overrides(f.path(), overrides(&[])).unwrap();
    let flags = config.get_build_flags("app").unwrap();
    assert_eq!(flags, vec!["-DKEEP=1", "-DOPT="]);
    let app = config.get_env_config("app").unwrap();
    assert_eq!(app.get("note").map(String::as_str), Some("prefix__suffix"));
}

#[test]
fn sysenv_expands_inside_extends_parent_section() {
    let f = write_ini(
        r#"
[common]
build_flags =
    -DVER="\"${sysenv.MY_VER}\""
    -DFROM_PARENT=1
    -DOPTIONAL=${sysenv.FBUILD_TEST_UNSET_VAR_2323}

[env:app]
extends = common
platform = espressif32
board = esp32dev
"#,
    );
    let config =
        PlatformIOConfig::from_path_with_overrides(f.path(), overrides(&[("MY_VER", "1.2.3")]))
            .unwrap();
    let flags = config.get_build_flags("app").unwrap();
    assert_eq!(
        flags,
        vec!["-DVER=\"1.2.3\"", "-DFROM_PARENT=1", "-DOPTIONAL="]
    );
}

#[test]
fn sysenv_interacts_with_section_key_and_preserves_unknown_refs() {
    let f = write_ini(
        r#"
[common]
ver = ${sysenv.MY_VER}
base_flags = -DBASE=1 -DVER="\"${common.ver}\""

[env:app]
platform = espressif32
board = esp32dev
build_flags =
    ${common.base_flags}
    -DCHILD=1
unknown = ${no_such_section.missing_key}
"#,
    );
    let config =
        PlatformIOConfig::from_path_with_overrides(f.path(), overrides(&[("MY_VER", "1.2.3")]))
            .unwrap();
    let flags = config.get_build_flags("app").unwrap();
    assert_eq!(flags, vec!["-DBASE=1", "-DVER=\"1.2.3\"", "-DCHILD=1"]);
    let app = config.get_env_config("app").unwrap();
    assert_eq!(
        app.get("unknown").map(String::as_str),
        Some("${no_such_section.missing_key}")
    );
}

#[test]
fn from_path_with_sysenv_uses_explicit_map_and_isolates_from_host_env() {
    let f = write_ini(
        r#"
[env:app]
platform = espressif32
board = esp32dev
build_flags = -DVER="\"${sysenv.MY_VER}\""
host_path = ${sysenv.PATH}
missing = ${sysenv.MISSING_VAR}
empty_name = ${sysenv.}
"#,
    );
    let sysenv = env_map(&[("MY_VER", "1.2.3")]);
    let config =
        PlatformIOConfig::from_path_with_sysenv(f.path(), PioEnvOverrides::empty(), &sysenv)
            .unwrap();

    assert_eq!(
        config.get_build_flags("app").unwrap(),
        vec!["-DVER=\"1.2.3\""]
    );
    let app = config.get_env_config("app").unwrap();
    // PATH is present in the real host environment, so empty expansion proves isolation.
    assert_eq!(app.get("host_path").map(String::as_str), Some(""));
    assert_eq!(app.get("missing").map(String::as_str), Some(""));
    assert_eq!(app.get("empty_name").map(String::as_str), Some(""));
}

#[test]
fn sysenv_expands_across_base_env_and_multilevel_extends() {
    let f = write_ini(
        r#"
[env]
global_flag = -DGLOBAL=${sysenv.GLOBAL_VAL}

[base]
base_flags = -DBASE_VER="\"${sysenv.MY_VER}\""

[mid]
extends = base
mid_flags = -DMID_TAG=${sysenv.TAG}

[env:app]
extends = mid
platform = espressif32
board = esp32dev
build_flags =
    ${env.global_flag}
    ${mid.base_flags}
    ${mid.mid_flags}
"#,
    );
    let sysenv = env_map(&[("GLOBAL_VAL", "42"), ("MY_VER", "2.0.0"), ("TAG", "beta")]);
    let config =
        PlatformIOConfig::from_path_with_sysenv(f.path(), PioEnvOverrides::empty(), &sysenv)
            .unwrap();
    let flags = config.get_build_flags("app").unwrap();
    assert_eq!(
        flags,
        vec!["-DGLOBAL=42", "-DBASE_VER=\"2.0.0\"", "-DMID_TAG=beta"]
    );
}

#[test]
fn sysenv_expands_in_platformio_section() {
    let f = write_ini(
        r#"
[platformio]
default_envs = ${sysenv.TARGET_ENV}
src_dir = ${sysenv.CUSTOM_SRC}

[env:alpha]
platform = atmelavr
board = uno

[env:beta]
platform = espressif32
board = esp32dev
"#,
    );
    let sysenv = env_map(&[("TARGET_ENV", "beta"), ("CUSTOM_SRC", "firmware/src")]);
    let config =
        PlatformIOConfig::from_path_with_sysenv(f.path(), PioEnvOverrides::empty(), &sysenv)
            .unwrap();
    assert_eq!(config.get_default_environment(), Some("beta"));
    assert_eq!(
        config.get_src_dir("beta").unwrap().as_deref(),
        Some("firmware/src")
    );
}

#[test]
fn sysenv_overrides_take_precedence_over_explicit_map_including_empty() {
    let f = write_ini(
        r#"
[env:app]
platform = espressif32
board = esp32dev
ver = ${sysenv.MY_VER}
cleared = prefix_${sysenv.CLEARED}_suffix
from_map = ${sysenv.ONLY_IN_MAP}
"#,
    );
    let pio_overrides = overrides(&[("MY_VER", "override-ver"), ("CLEARED", "")]);
    let sysenv = env_map(&[
        ("MY_VER", "map-ver"),
        ("CLEARED", "should-not-appear"),
        ("ONLY_IN_MAP", "map-only"),
    ]);
    let config = PlatformIOConfig::from_path_with_sysenv(f.path(), pio_overrides, &sysenv).unwrap();
    let app = config.get_env_config("app").unwrap();
    assert_eq!(app.get("ver").map(String::as_str), Some("override-ver"));
    assert_eq!(
        app.get("cleared").map(String::as_str),
        Some("prefix__suffix")
    );
    assert_eq!(app.get("from_map").map(String::as_str), Some("map-only"));
}

#[test]
fn sysenv_prefix_is_reserved_and_preserves_dollar_characters_literally() {
    let f = write_ini(
        r#"
[sysenv]
MY_VER = from_ini_section

[env:app]
platform = espressif32
board = esp32dev
sysenv = bare_key_value
from_sysenv = ${sysenv.MY_VER}
bare_ref = ${sysenv}
literal_dollar = ${sysenv.WITH_DOLLAR}
"#,
    );
    let sysenv = env_map(&[("MY_VER", "from_env"), ("WITH_DOLLAR", "a$1b$0c")]);
    let config =
        PlatformIOConfig::from_path_with_sysenv(f.path(), PioEnvOverrides::empty(), &sysenv)
            .unwrap();
    let app = config.get_env_config("app").unwrap();
    assert_eq!(app.get("from_sysenv").map(String::as_str), Some("from_env"));
    assert_eq!(
        app.get("bare_ref").map(String::as_str),
        Some("bare_key_value")
    );
    assert_eq!(
        app.get("literal_dollar").map(String::as_str),
        Some("a$1b$0c")
    );
}

#[test]
fn from_path_expands_unset_sysenv_to_empty_without_env_mutation() {
    let f = write_ini(
        r#"
[env:app]
platform = atmelavr
board = uno
val = pre_${sysenv.FBUILD_TEST_DEFINITELY_UNSET_2323}_post
"#,
    );
    let config = PlatformIOConfig::from_path(f.path()).unwrap();
    let app = config.get_env_config("app").unwrap();
    assert_eq!(app.get("val").map(String::as_str), Some("pre__post"));
}
