//! Tests for multi-line `default_envs` and `framework` lists
//! (FastLED/fbuild#2339).
//!
//! `parse_ini()` joins continuation lines with `\\n`, so a value like
//! `default_envs =\\n  uno` arrives as a single string containing a newline.
//! Both readers must split on commas AND newlines.

use std::collections::BTreeMap;
use std::io::Write;

use tempfile::NamedTempFile;

use super::PlatformIOConfig;

fn write_ini(content: &str) -> NamedTempFile {
    let mut f = NamedTempFile::new_in(fbuild_paths::temp_subdir(
        "fbuild-config-ini-multiline-list-tests",
    ))
    .unwrap();
    f.write_all(content.as_bytes()).unwrap();
    f.flush().unwrap();
    f
}

fn overrides(pairs: &[(&str, &str)]) -> crate::pio_env::PioEnvOverrides {
    crate::pio_env::PioEnvOverrides::from_map(
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect::<BTreeMap<_, _>>(),
    )
}

/// FastLED/fbuild#2339: `parse_ini()` joins continuation lines with `\\n`, so a
/// multi-line `default_envs` is one value of the shape `"uno\nalpha"`. Splitting
/// only on `,` never matched an `[env:*]` section and the lookup silently fell
/// back to the alphabetically first environment.
#[test]
fn test_get_default_environment_multiline_default_envs() {
    let f = write_ini(
        "\
[platformio]
default_envs =
    uno
    alpha

[env:alpha]
platform = atmelavr
board = uno
framework = arduino

[env:uno]
platform = atmelavr
board = uno
framework = arduino
",
    );
    let config = PlatformIOConfig::from_path(f.path()).unwrap();
    assert_eq!(config.get_default_environment(), Some("uno"));
}

/// FastLED/fbuild#2339: the forwarded `PLATFORMIO_DEFAULT_ENVS` override joins
/// values the same way, so it takes the same comma-or-newline split.
#[test]
fn test_get_default_environment_multiline_override() {
    let f = write_ini(
        "\
[env:alpha]
platform = atmelavr
board = uno
framework = arduino

[env:uno]
platform = atmelavr
board = uno
framework = arduino
",
    );
    let config = PlatformIOConfig::from_path_with_overrides(
        f.path(),
        overrides(&[("PLATFORMIO_DEFAULT_ENVS", "uno\nalpha")]),
    )
    .unwrap();
    assert_eq!(config.get_default_environment(), Some("uno"));
}
