//! Tests for `upload_flags` / `PLATFORMIO_UPLOAD_FLAGS` parsing
//! (FastLED/fbuild#2335 second half).

use super::PlatformIOConfig;
use super::values::{parse_flags, parse_upload_flags};
use std::collections::BTreeMap;
use std::io::Write;
use tempfile::NamedTempFile;

fn write_ini(content: &str) -> NamedTempFile {
    let mut f =
        NamedTempFile::new_in(fbuild_paths::temp_subdir("fbuild-config-ini-parser-tests")).unwrap();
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

/// FastLED/fbuild#2335: avrdude's `-D` is a standalone option, so the
/// build-flag `-D FLAG` → `-DFLAG` fusion must not apply to upload flags.
#[test]
fn test_parse_upload_flags_keeps_standalone_dash_d() {
    assert_eq!(parse_upload_flags("-D -e -V"), vec!["-D", "-e", "-V"]);
    assert_eq!(
        parse_upload_flags("-b \"115200\" --flag=value"),
        vec!["-b", "115200", "--flag=value"]
    );
    // build_flags keeps its own normalization.
    assert_eq!(parse_flags("-D FOO=1"), vec!["-DFOO=1"]);
}

#[test]
fn test_get_upload_flags_present() {
    let f = write_ini(
        "\
[env:uno]
platform = atmelavr
board = uno
framework = arduino
upload_flags = -e -V
",
    );
    let config = PlatformIOConfig::from_path(f.path()).unwrap();
    assert_eq!(config.get_upload_flags("uno").unwrap(), vec!["-e", "-V"]);
}

#[test]
fn test_get_upload_flags_absent() {
    let f = write_ini("[env:uno]\nplatform = atmelavr\nboard = uno\nframework = arduino\n");
    let config = PlatformIOConfig::from_path(f.path()).unwrap();
    assert!(config.get_upload_flags("uno").unwrap().is_empty());
}

#[test]
fn test_get_upload_flags_prefers_forwarded_override() {
    let f = write_ini(
        "\
[env:uno]
platform = atmelavr
board = uno
framework = arduino
upload_flags = -e
",
    );
    let config = PlatformIOConfig::from_path_with_overrides(
        f.path(),
        overrides(&[("PLATFORMIO_UPLOAD_FLAGS", "-D -V")]),
    )
    .unwrap();
    assert_eq!(config.get_upload_flags("uno").unwrap(), vec!["-D", "-V"]);
}
