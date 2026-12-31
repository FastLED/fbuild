//! A `cppfilt_path` in build metadata that is no longer on disk says the
//! toolchain cache moved: it is a hint, and it must not shadow the `c++filt`
//! that really sits beside the resolved `nm` (FastLED/fbuild#2660 item 4).
//!
//! Before the fix the stale name was returned verbatim, so a moved toolchain
//! lost its demangler even though one was on disk.

use std::path::Path;

use super::symbols_cmd::resolve_tool_paths_public;

/// `build_info.json` naming `nm` and `cppfilt` exactly as given.
fn build_info(project: &Path, nm: &str, cppfilt: &str) {
    let metadata = format!(
        r#"{{"uno":{{"nm_path":{},"cppfilt_path":{}}}}}"#,
        serde_json::Value::String(nm.to_string()),
        serde_json::Value::String(cppfilt.to_string())
    );
    std::fs::write(project.join("build_info.json"), metadata).expect("write build_info");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stale_cppfilt_path_yields_to_the_sibling_beside_the_resolved_nm() {
    let tmp = tempfile::TempDir::new().unwrap();
    let elf = tmp.path().join("firmware.elf");
    std::fs::write(&elf, b"elf").unwrap();
    let toolchain = tmp.path().join("toolchain");
    std::fs::create_dir_all(&toolchain).unwrap();
    let nm = toolchain.join("uno-nm");
    std::fs::write(&nm, b"#!/bin/false\n").unwrap();
    let sibling = toolchain.join("uno-c++filt");
    std::fs::write(&sibling, b"#!/bin/false\n").unwrap();
    let stale = tmp.path().join("gone/uno-c++filt");
    build_info(tmp.path(), &nm.to_string_lossy(), &stale.to_string_lossy());

    let (_, cppfilt, _) = resolve_tool_paths_public(&elf, None, None, None)
        .await
        .unwrap();
    assert_eq!(cppfilt, Some(sibling));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stale_cppfilt_path_is_never_returned_as_the_demangler() {
    let tmp = tempfile::TempDir::new().unwrap();
    let elf = tmp.path().join("firmware.elf");
    std::fs::write(&elf, b"elf").unwrap();
    let stale = tmp.path().join("gone/uno-c++filt");
    build_info(tmp.path(), "", &stale.to_string_lossy());

    let (_, cppfilt, _) = resolve_tool_paths_public(&elf, None, None, None)
        .await
        .unwrap();
    assert_ne!(cppfilt, Some(stale));
    assert!(
        cppfilt.as_ref().is_none_or(|path| path.exists()),
        "whatever stands in has to be on disk: {cppfilt:?}"
    );
}
