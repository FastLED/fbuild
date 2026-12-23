//! Regression tests for FastLED/fbuild#2572: a full SDK bundle must not rewrite
//! a sibling chip's already-published SDK tree, and an install that dies halfway
//! must not leave a partially updated tree carrying a component identity.

use std::path::Path;

use super::*;
use fbuild_packages_fetch::component_id::{content_id, read_stamp};

/// The tar.xz a libs release ships: wrapper directory + one or more variant
/// trees. Same shape as the fixture in `libs`' own tests.
fn write_libs_archive(path: &Path, entries: &[(String, String)]) {
    let file = std::fs::File::create(path).unwrap();
    let encoder = xz2::write::XzEncoder::new(file, 1);
    let mut builder = tar::Builder::new(encoder);
    for (name, content) in entries {
        let mut header = tar::Header::new_gnu();
        header.set_size(content.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        builder
            .append_data(&mut header, name, content.as_bytes())
            .unwrap();
    }
    builder.into_inner().unwrap().finish().unwrap();
}

/// One complete per-MCU SDK tree. `freertos` differs per release, so two
/// archives built from the same helper carry different bytes for the same paths.
fn tree_entries(layout: &str, variant: &str, freertos: &str) -> Vec<(String, String)> {
    vec![
        (
            format!(
                "{layout}/{variant}/include/freertos/FreeRTOS-Kernel/include/freertos/FreeRTOS.h"
            ),
            String::new(),
        ),
        (
            format!("{layout}/{variant}/flags/includes"),
            "-Iinclude".to_string(),
        ),
        (
            format!("{layout}/{variant}/lib/libfreertos.a"),
            freertos.to_string(),
        ),
        (
            format!("{layout}/{variant}/lib/libdriver.a"),
            "driver".to_string(),
        ),
    ]
}

fn install(tools_dir: &Path, staging: &Path, archive: &Path, variant: &str) {
    install_sdk_from_archive(archive, "3.3.12", variant, tools_dir, staging).unwrap();
}

/// Chip A installed from its own slice, then a full bundle fetched for chip B
/// that also carries *different* chip A bytes. A is published: its bytes and its
/// identity must be exactly what the first install left, and B must be complete.
#[test]
fn a_full_bundle_does_not_rewrite_a_published_sibling_sdk_tree() {
    let tmp = tempfile::TempDir::new().unwrap();
    let tools_dir = tmp.path().join("tools");

    let a_slice = tmp.path().join("esp32c3-libs.tar.xz");
    write_libs_archive(
        &a_slice,
        &tree_entries(NEW_SDK_LAYOUT, "esp32c3", "c3-freertos"),
    );
    install(
        &tools_dir,
        &tmp.path().join("staging-a"),
        &a_slice,
        "esp32c3",
    );

    let a_dir = installed_variant_dir(&tools_dir, "esp32c3").expect("chip A installed");
    let a_stamp = read_stamp(&a_dir, "sdk-esp32c3").expect("chip A is published");
    assert_eq!(a_stamp.content_id, content_id(&a_dir, &[]).unwrap());

    let bundle = tmp.path().join("bundle.tar.xz");
    let mut entries = tree_entries(NEW_SDK_LAYOUT, "esp32c3", "bundle-c3-freertos");
    entries.extend(tree_entries(NEW_SDK_LAYOUT, "esp32s3", "s3-freertos"));
    write_libs_archive(&bundle, &entries);
    install(
        &tools_dir,
        &tmp.path().join("staging-b"),
        &bundle,
        "esp32s3",
    );

    assert_eq!(
        std::fs::read_to_string(a_dir.join("lib").join("libfreertos.a")).unwrap(),
        "c3-freertos",
        "the bundle must not rewrite the published sibling's bytes"
    );
    assert_eq!(
        read_stamp(&a_dir, "sdk-esp32c3").expect("chip A keeps its identity"),
        a_stamp,
        "chip A's stamp must still describe chip A's bytes"
    );
    assert_eq!(
        a_stamp.content_id,
        content_id(&a_dir, &[]).unwrap(),
        "chip A's identity must still hold after the sibling install"
    );

    let b_dir = installed_variant_dir(&tools_dir, "esp32s3").expect("chip B installed");
    let b_stamp = read_stamp(&b_dir, "sdk-esp32s3").expect("chip B is published");
    assert_eq!(
        std::fs::read_to_string(b_dir.join("lib").join("libfreertos.a")).unwrap(),
        "s3-freertos"
    );
    assert_eq!(b_stamp.content_id, content_id(&b_dir, &[]).unwrap());
}

/// The older `sdk/<variant>` layout gets the same isolation: one wrapper, two
/// variant trees, and the sibling's stamp decides.
#[test]
fn a_full_bundle_does_not_rewrite_a_published_sibling_in_the_legacy_sdk_layout() {
    let tmp = tempfile::TempDir::new().unwrap();
    let tools_dir = tmp.path().join("tools");

    let a_slice = tmp.path().join("esp32c3-libs.tar.xz");
    write_libs_archive(
        &a_slice,
        &tree_entries(OLD_SDK_LAYOUT, "esp32c3", "c3-freertos"),
    );
    install(
        &tools_dir,
        &tmp.path().join("staging-a"),
        &a_slice,
        "esp32c3",
    );

    let a_dir = tools_dir.join(OLD_SDK_LAYOUT).join("esp32c3");
    assert_eq!(
        read_stamp(&a_dir, "sdk-esp32c3")
            .expect("chip A is published")
            .content_id,
        content_id(&a_dir, &[]).unwrap()
    );

    let bundle = tmp.path().join("bundle.tar.xz");
    let mut entries = tree_entries(OLD_SDK_LAYOUT, "esp32c3", "bundle-c3-freertos");
    entries.extend(tree_entries(OLD_SDK_LAYOUT, "esp32s3", "s3-freertos"));
    write_libs_archive(&bundle, &entries);
    install(
        &tools_dir,
        &tmp.path().join("staging-b"),
        &bundle,
        "esp32s3",
    );

    assert_eq!(
        std::fs::read_to_string(a_dir.join("lib").join("libfreertos.a")).unwrap(),
        "c3-freertos",
        "the legacy-layout sibling is published too"
    );
    assert_eq!(
        read_stamp(&a_dir, "sdk-esp32c3")
            .expect("chip A keeps its identity")
            .content_id,
        content_id(&a_dir, &[]).unwrap()
    );
    assert!(
        tools_dir
            .join(OLD_SDK_LAYOUT)
            .join("esp32s3")
            .join("lib")
            .join("libfreertos.a")
            .is_file(),
        "the requested variant still lands"
    );
}

/// The requested variant is the one install updates: a newer bundle replaces its
/// bytes and re-certifies them.
#[test]
fn the_requested_variant_is_replaced_and_republished() {
    let tmp = tempfile::TempDir::new().unwrap();
    let tools_dir = tmp.path().join("tools");

    let first = tmp.path().join("first.tar.xz");
    write_libs_archive(&first, &tree_entries(NEW_SDK_LAYOUT, "esp32s3", "v1"));
    install(&tools_dir, &tmp.path().join("staging-1"), &first, "esp32s3");

    let second = tmp.path().join("second.tar.xz");
    write_libs_archive(&second, &tree_entries(NEW_SDK_LAYOUT, "esp32s3", "v2"));
    install(
        &tools_dir,
        &tmp.path().join("staging-2"),
        &second,
        "esp32s3",
    );

    let installed = installed_variant_dir(&tools_dir, "esp32s3").expect("still complete");
    assert_eq!(
        std::fs::read_to_string(installed.join("lib").join("libfreertos.a")).unwrap(),
        "v2"
    );
    assert_eq!(
        read_stamp(&installed, "sdk-esp32s3")
            .expect("the updated tree is republished")
            .content_id,
        content_id(&installed, &[]).unwrap()
    );
}

/// An install that dies mid-merge withdraws the identity *before* the first byte
/// lands, so the mutated tree is rebuilt from source instead of certifying bytes
/// nobody hashed.
#[test]
fn an_interrupted_install_never_leaves_a_published_partial_tree() {
    let tmp = tempfile::TempDir::new().unwrap();
    let tools_dir = tmp.path().join("tools");

    let first = tmp.path().join("first.tar.xz");
    write_libs_archive(&first, &tree_entries(NEW_SDK_LAYOUT, "esp32s3", "v1"));
    install(&tools_dir, &tmp.path().join("staging-1"), &first, "esp32s3");
    let installed = installed_variant_dir(&tools_dir, "esp32s3").expect("published");
    assert!(read_stamp(&installed, "sdk-esp32s3").is_some());

    // The update's staging tree carries `flags` as a plain file, while the
    // published tree has it as a directory: the copy cannot finish.
    let broken = tmp.path().join("broken.tar.xz");
    let mut entries = tree_entries(NEW_SDK_LAYOUT, "esp32s3", "v2");
    entries.push((
        format!("{NEW_SDK_LAYOUT}/esp32s3/flags"),
        "not-a-directory".to_string(),
    ));
    // Remove the staged `flags/includes` file so the archive itself stays valid.
    entries.retain(|(name, _)| !name.ends_with("flags/includes"));
    write_libs_archive(&broken, &entries);

    let failed = install_sdk_from_archive(
        &broken,
        "3.3.12",
        "esp32s3",
        &tools_dir,
        &tmp.path().join("staging-2"),
    );
    assert!(
        failed.is_err(),
        "the merge cannot complete over a directory"
    );

    assert!(
        read_stamp(&installed, "sdk-esp32s3").is_none(),
        "a tree the interrupted merge may have touched must carry no identity"
    );
}
