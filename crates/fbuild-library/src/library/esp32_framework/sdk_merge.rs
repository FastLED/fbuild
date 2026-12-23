//! Merging extracted SDK / skeleton archives into the framework's `tools/` dir.
//!
//! An archive is not necessarily single-chip: a full bundle ships several
//! `esp32-arduino-libs/<variant>/` trees, and some ship an older `sdk/<variant>/`
//! layout. The merge therefore has to answer two questions the plain recursive
//! copier could not (FastLED/fbuild#2572):
//!
//! 1. **Isolation** — a tree that already carries an SDK identity is published
//!    and final, so a bundle fetched for *another* chip must not rewrite its
//!    bytes. Only the requested variant is updated.
//! 2. **Atomic identity** — a stamp is a certificate over bytes hashed in
//!    staging (design §8a), so it is written only *after* the merged tree
//!    reproduces them ([`publish_stamp_if`]), never copied along with the files.
//!    An install that dies mid-copy leaves a tree with no identity, i.e. one the
//!    planner compiles from source, instead of a published tree that certifies
//!    bytes nobody hashed.

use std::path::Path;

use super::fs_utils::copy_dir_recursive;
use fbuild_core::path::NormalizedPath;
use fbuild_packages_fetch::component_id::{
    ComponentIdentity, read_stamp, remove_stamp, write_stamp,
};

const NEW_SDK_LAYOUT: &str = super::libs::NEW_SDK_LAYOUT;
const OLD_SDK_LAYOUT: &str = super::libs::OLD_SDK_LAYOUT;

fn looks_like_mcu_sdk_dir(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    path.is_dir() && (name == "hosted" || name.starts_with("esp32"))
}

/// Whether `dest` is a variant tree that was already published, i.e. one whose
/// *own* SDK component carries an identity.
///
/// A directory stamped by another component — the MCU skeleton of the same chip
/// installs into it — is not this SDK's identity and does not make its SDK
/// bytes final.
fn is_published_sdk_tree(dest: &Path, variant: &str) -> bool {
    dest.is_dir() && read_stamp(dest, &format!("sdk-{variant}")).is_some()
}

/// Merge one staged SDK tree, unless it is another chip's published tree.
fn merge_staged_variant(
    staged: &Path,
    dest: &Path,
    requested_variant: &str,
) -> fbuild_core::Result<()> {
    if staged.is_file() {
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::copy(staged, dest)?;
        return Ok(());
    }
    let Some(name) = staged.file_name().and_then(|n| n.to_str()) else {
        return Ok(());
    };
    if name != requested_variant && is_published_sdk_tree(dest, name) {
        tracing::warn!(
            "keeping the published {name} SDK tree: the archive also carries a different {name} tree"
        );
        return Ok(());
    }
    copy_dir_recursive(staged, dest)
}

/// Merge a staged SDK wrapper directory (`esp32-arduino-libs` / `sdk`) entry by
/// entry, so each variant tree is isolated on its own name.
fn merge_sdk_wrapper(src: &Path, dest: &Path, requested_variant: &str) -> fbuild_core::Result<()> {
    std::fs::create_dir_all(dest)?;
    for entry in std::fs::read_dir(src)?.flatten() {
        merge_staged_variant(
            &entry.path(),
            &dest.join(entry.file_name()),
            requested_variant,
        )?;
    }
    Ok(())
}

pub(super) fn merge_sdk_archive_entries(
    temp_dir: &Path,
    tools_dir: &Path,
    requested_variant: &str,
) -> fbuild_core::Result<()> {
    let new_layout_dir = tools_dir.join(NEW_SDK_LAYOUT);

    if let Ok(entries) = std::fs::read_dir(temp_dir) {
        for entry in entries.flatten() {
            let src = entry.path();
            let file_name = entry.file_name();
            let name = file_name.to_string_lossy();

            if src.is_dir() && (name == NEW_SDK_LAYOUT || name == OLD_SDK_LAYOUT) {
                merge_sdk_wrapper(&src, &tools_dir.join(&file_name), requested_variant)?;
            } else if looks_like_mcu_sdk_dir(&src) {
                merge_staged_variant(&src, &new_layout_dir.join(&file_name), requested_variant)?;
            } else if src.is_file() {
                // Package metadata is useful for diagnostics but not part of the
                // SDK include search. Keep it next to the merged SDK layout.
                std::fs::create_dir_all(&new_layout_dir)?;
                std::fs::copy(&src, new_layout_dir.join(&file_name))?;
            }
        }
    }

    Ok(())
}

/// Every installed directory (`tools/esp32-arduino-libs/<variant>` and the older
/// `tools/sdk/<variant>`) that a component install of `variant` writes into.
fn installed_dirs_for_variant(tools_dir: &Path, variant: &str) -> Vec<NormalizedPath> {
    super::libs::mcu_sdk_dir_candidates(tools_dir, variant)
        .into_iter()
        .filter(|dir| dir.is_dir())
        .map(NormalizedPath::new)
        .collect()
}

/// Withdraw a component's identity *before* an install overwrites its tree.
///
/// The stamp of a tree that is about to be rewritten describes bytes that will
/// not survive the merge. Removing it first means an install that dies halfway
/// leaves an identity-less tree (rebuilt from source) rather than a published
/// one certifying a half-updated tree. [`publish_stamp_if`] restores the
/// identity once the merged tree reproduces the staged bytes.
pub(super) fn withdraw_stamp(
    tools_dir: &Path,
    variant: &str,
    component: &str,
) -> fbuild_core::Result<()> {
    for dir in installed_dirs_for_variant(tools_dir, variant) {
        remove_stamp(dir.as_path(), component)?;
    }
    Ok(())
}

/// Write `staged`'s identity onto the merged tree when — and only when — it
/// reproduces the staged bytes; otherwise the component keeps no identity.
///
/// Shared by every component: the merged tree is what ships, so a mismatch
/// means the tree carries no identity rather than a false one.
pub(super) fn publish_stamp_if(
    installed: &Path,
    reproduced: bool,
    staged: &ComponentIdentity,
    label: &str,
) -> fbuild_core::Result<()> {
    if reproduced {
        write_stamp(installed, staged)?;
        return Ok(());
    }
    tracing::warn!(
        "{label}: the merged tree does not reproduce the staged identity; dropping its component stamp"
    );
    remove_stamp(installed, &staged.component)
}
