//! A package installed in both fbuild modes stores its bytes once
//! (FastLED/fbuild#2781).
//!
//! The two roots are separate caches by design — one index and one set of
//! install locks per mode (FastLED/fbuild#2410) — so aliasing has to happen per
//! file, and has to survive one root's eviction.

use std::path::Path;

use fbuild_core::path::NormalizedPath;
use tempfile::TempDir;

use crate::chip_slice_tests::{base_with, serve, tar_zst, validate_gcc};
use crate::cross_root_link::{AliasOutcome, Delivery, alias_files, alias_identical_files};

const GCC: &str = "bin/xtensa-esp-elf-gcc";
const LIB: &str = "lib/libcore.a";

/// Two files so a test can make one of them differ.
const FILES: &[(&str, &[u8])] = &[(GCC, b"#!/bin/sh\nexit 0\n"), (LIB, b"!<arch>\ncore\n")];

fn plant(root: &Path, files: &[(&str, &[u8])]) {
    for (relative, body) in files {
        let path = root.join(relative);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("tree dir");
        }
        std::fs::write(&path, body).expect("tree file");
    }
}

#[test]
fn identical_trees_become_one_hard_linked_copy() {
    let tmp = TempDir::new().expect("tempdir");
    let staging = NormalizedPath::new(tmp.path().join("dev-install"));
    let twin = NormalizedPath::new(tmp.path().join("prod-install"));
    plant(staging.as_path(), FILES);
    plant(twin.as_path(), FILES);

    let outcome = alias_identical_files(staging.as_path(), twin.as_path());
    assert_eq!(
        outcome,
        AliasOutcome {
            hardlinked: 2,
            reflinked: 0,
            copied: 0,
            left_alone: 0,
        },
        "both files must be a second hard link to the other root's inode"
    );
    assert_eq!(outcome.aliased(), 2);

    // A hard link IS the same inode: writing one root's file is visible in the
    // other, which a plain copy can never do.
    std::fs::write(staging.as_path().join(GCC), b"written through the link").expect("write");
    assert_eq!(
        std::fs::read(twin.as_path().join(GCC)).expect("twin read"),
        b"written through the link"
    );
}

#[test]
fn evicting_one_root_leaves_the_other_intact() {
    let tmp = TempDir::new().expect("tempdir");
    let staging = NormalizedPath::new(tmp.path().join("dev-install"));
    let twin = NormalizedPath::new(tmp.path().join("prod-install"));
    plant(staging.as_path(), FILES);
    plant(twin.as_path(), FILES);
    alias_identical_files(staging.as_path(), twin.as_path());

    std::fs::remove_dir_all(staging.as_path()).expect("evict the staging root");
    assert!(!staging.as_path().exists());
    for (relative, body) in FILES {
        assert_eq!(
            std::fs::read(twin.as_path().join(relative)).expect("twin survives"),
            *body,
            "{relative} must survive the other root's eviction"
        );
    }
}

#[test]
fn a_different_file_keeps_its_own_bytes() {
    let tmp = TempDir::new().expect("tempdir");
    let staging = NormalizedPath::new(tmp.path().join("dev-install"));
    let twin = NormalizedPath::new(tmp.path().join("prod-install"));
    plant(staging.as_path(), FILES);
    plant(twin.as_path(), FILES);
    std::fs::write(twin.as_path().join(LIB), b"!<arch>\na different archive\n").expect("differ");

    let outcome = alias_identical_files(staging.as_path(), twin.as_path());
    assert_eq!(outcome.hardlinked, 1);
    assert_eq!(outcome.left_alone, 1);
    assert_eq!(
        std::fs::read(staging.as_path().join(LIB)).expect("staged archive"),
        b"!<arch>\ncore\n",
        "a file that differs must not be replaced by the twin's bytes"
    );
}

#[test]
fn a_missing_twin_leaves_the_staged_file_alone() {
    let tmp = TempDir::new().expect("tempdir");
    let staging = NormalizedPath::new(tmp.path().join("dev-install"));
    let twin = NormalizedPath::new(tmp.path().join("prod-install"));
    plant(staging.as_path(), FILES);

    let outcome = alias_identical_files(staging.as_path(), twin.as_path());
    assert_eq!(
        outcome,
        AliasOutcome {
            hardlinked: 0,
            reflinked: 0,
            copied: 0,
            left_alone: 2,
        }
    );
    assert_eq!(
        std::fs::read(staging.as_path().join(GCC)).expect("staged compiler"),
        FILES[0].1
    );
}

/// Where neither a hard link nor a reflink is available the staged tree still
/// gets the twin's bytes, as a plain copy.
#[test]
fn a_volume_refusing_aliases_falls_back_to_a_plain_copy() {
    let tmp = TempDir::new().expect("tempdir");
    let staging = NormalizedPath::new(tmp.path().join("dev-install"));
    let twin = NormalizedPath::new(tmp.path().join("prod-install"));
    plant(staging.as_path(), FILES);
    plant(twin.as_path(), FILES);

    let outcome = alias_files(staging.as_path(), twin.as_path(), &[Delivery::Copy]);
    assert_eq!(
        outcome,
        AliasOutcome {
            hardlinked: 0,
            reflinked: 0,
            copied: 2,
            left_alone: 0,
        }
    );
    // A copy owns its bytes: writing one file must NOT show up in the other.
    std::fs::write(staging.as_path().join(GCC), b"private to the copy").expect("write");
    assert_eq!(
        std::fs::read(twin.as_path().join(GCC)).expect("twin read"),
        FILES[0].1
    );
}

/// Every tier refused: the staged file keeps the bytes extraction gave it.
#[test]
fn no_available_tier_keeps_the_staged_file() {
    let tmp = TempDir::new().expect("tempdir");
    let staging = NormalizedPath::new(tmp.path().join("dev-install"));
    let twin = NormalizedPath::new(tmp.path().join("prod-install"));
    plant(staging.as_path(), FILES);
    plant(twin.as_path(), FILES);

    let outcome = alias_files(staging.as_path(), twin.as_path(), &[]);
    assert_eq!(outcome.left_alone, 2);
    for (relative, body) in FILES {
        assert_eq!(
            std::fs::read(staging.as_path().join(relative)).expect("staged file"),
            *body,
            "a refused tier must leave the staged file whole"
        );
    }
    assert!(
        !staging.as_path().join(".crossroot-alias").exists(),
        "no scratch file may be left in the tree that commits"
    );
}

/// The real entry point: two `staged_install`s of the same archive, one per
/// cache root, with the second declaring the first as its twin.
#[tokio::test]
async fn an_install_in_both_roots_shares_storage_across_an_eviction() {
    let payload = tar_zst(&[(GCC, b"#!/bin/sh\n"), (LIB, b"!<arch>\ncore\n")]);
    let (url, _hits) = serve(vec![("/vendor.tar.zst", payload)]).await;
    let tmp = TempDir::new().expect("tempdir");
    let prod_root = NormalizedPath::new(tmp.path().join("prod"));
    let dev_root = NormalizedPath::new(tmp.path().join("dev"));
    let archive = format!("{url}/vendor.tar.zst");

    let prod = base_with(tmp.path(), prod_root.as_path(), &archive);
    assert!(
        prod.cache.twin_cache_root().is_none(),
        "an explicit cache root has no twin until it declares one"
    );
    let prod_installed = prod
        .staged_install(validate_gcc)
        .await
        .expect("prod install");

    let mut dev = base_with(tmp.path(), dev_root.as_path(), &archive);
    dev.cache.set_twin_cache_root(prod_root.as_path());
    let dev_installed = dev.staged_install(validate_gcc).await.expect("dev install");

    let dev_compiler = dev_installed.join(GCC);
    let prod_compiler = prod_installed.join(GCC);
    std::fs::write(&dev_compiler, b"written through the link").expect("write dev compiler");
    assert_eq!(
        std::fs::read(&prod_compiler).expect("prod compiler"),
        b"written through the link",
        "the dev install must be a link to the toolchain the prod root already holds"
    );

    std::fs::remove_dir_all(&dev_installed).expect("evict the dev cache");
    assert_eq!(
        std::fs::read(&prod_compiler).expect("prod compiler survives"),
        b"written through the link",
        "evicting one root must leave the other's toolchain intact"
    );
}
