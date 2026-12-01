use super::*;

#[test]
fn legacy_espressif32_1_11_2_uses_xtensa32() {
    // The official espressif32@1.11.2 manifest declares this sole Xtensa package.
    let packages = serde_json::json!({"toolchain-xtensa32": {"version": "~2.50200.0"}});
    assert_eq!(
        toolchain_name_for(&get_mcu_config("esp32").unwrap(), |name| packages
            .get(name)
            .is_some()),
        "toolchain-xtensa32"
    );
}

/// A metadata failure must be reported in its own terms.
///
/// The legacy substitute it replaced pinned `esp32-xtensa-gcc` at
/// 14.2.0_20241119 and built a `...-14.2.0_20241119.linux-amd64.tar.xz` URL
/// that Espressif never published, so any metadata hiccup became
/// `HTTP 404 Not Found` on an asset the build never asked for. The message
/// has to name the metadata URL and the cause instead.
#[test]
fn metadata_unresolved_error_names_the_metadata_url_and_cause() {
    let error = metadata_unresolved_error(
        "toolchain-xtensa-esp-elf",
        "https://github.com/pioarduino/registry/releases/download/0.0.1/xtensa-esp-elf-15.2.0_20251204.zip",
        "connection reset by peer",
    );
    let message = error.to_string();
    assert!(
        message.contains("xtensa-esp-elf-15.2.0_20251204.zip"),
        "must name the metadata package the platform declared: {message}"
    );
    assert!(
        message.contains("connection reset by peer"),
        "must carry the cause: {message}"
    );
    assert!(
        !message.contains("crosstool-NG"),
        "must not swap in the legacy hard-coded asset: {message}"
    );
}
