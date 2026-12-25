//! What every process that launches the shared daemon sets on its command.

use std::ffi::{OsStr, OsString};
use std::path::Path;
use std::process::Command;

/// Start the daemon in [`crate::get_daemon_dir`] instead of the launcher's
/// working directory.
///
/// One daemon serves every project and outlives the checkout it was started
/// from. Once that checkout is deleted, `getcwd()` fails in the daemon and in
/// each child that inherits its directory, so every later ESP32 build failed in
/// `esptool elf2image` until a daemon restart (FastLED/fbuild#2638).
///
/// The launcher may name fbuild's own directories and tools relative to where
/// it runs; those overrides are made absolute here, so they keep their meaning.
pub fn prepare_daemon_command(command: &mut Command) -> std::io::Result<()> {
    let directory = crate::get_daemon_dir();
    std::fs::create_dir_all(&directory)?;
    command.current_dir(directory);
    command.envs(absolute_path_overrides(std::env::vars_os()));
    Ok(())
}

/// The `FBUILD_*` path overrides in `environment` that are relative, made
/// absolute against the current directory.
fn absolute_path_overrides(
    environment: impl IntoIterator<Item = (OsString, OsString)>,
) -> Vec<(OsString, OsString)> {
    environment
        .into_iter()
        .filter(|(key, value)| is_relative_path_override(key, value))
        .filter_map(|(key, value)| {
            let absolute = std::path::absolute(&value).ok()?;
            Some((key, absolute.into_os_string()))
        })
        .collect()
}

fn is_relative_path_override(key: &OsStr, value: &OsStr) -> bool {
    let key = key.to_string_lossy().to_ascii_uppercase();
    let path = Path::new(value);
    if !key.starts_with("FBUILD_") || value.is_empty() || path.is_absolute() {
        return false;
    }
    // A tool override without a directory is a name to look up on PATH.
    let names_a_tool = key.ends_with("_PATH") && path.components().count() > 1;
    names_a_tool
        || ["_DIR", "_ROOT", "_FILE"]
            .iter()
            .any(|end| key.ends_with(end))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_daemon_starts_in_its_own_directory() {
        let mut command = fbuild_core::platform::process::command("fbuild-daemon");
        prepare_daemon_command(&mut command).unwrap();
        let directory = command.get_current_dir().expect("a working directory");
        assert_eq!(directory, crate::get_daemon_dir());
        assert!(directory.is_dir());
    }

    #[test]
    fn only_relative_fbuild_path_overrides_are_rewritten() {
        let here = std::env::current_dir().unwrap();
        let qemu = Path::new("tools").join("qemu");
        let absolute = here.join("cache");
        let rewritten = absolute_path_overrides(
            [
                ("FBUILD_CACHE_DIR", "my-cache"),
                ("FBUILD_QEMU_XTENSA_PATH", qemu.to_str().unwrap()),
                ("FBUILD_ESPTOOL_PATH", "esptool"),
                ("FBUILD_ZCCACHE_ROOT", absolute.to_str().unwrap()),
                ("FBUILD_BUILD_DIR", ""),
                ("FBUILD_DAEMON_PORT", "8765"),
                ("OTHER_CACHE_DIR", "my-cache"),
            ]
            .map(|(key, value)| (OsString::from(key), OsString::from(value))),
        );
        assert_eq!(
            rewritten,
            [
                ("FBUILD_CACHE_DIR", "my-cache"),
                ("FBUILD_QEMU_XTENSA_PATH", qemu.to_str().unwrap()),
            ]
            .map(|(key, value)| (OsString::from(key), here.join(value).into_os_string()))
        );
    }
}
