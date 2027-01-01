//! Alias a staged install against the other fbuild root's twin of it.
//!
//! `~/.fbuild/dev` and `~/.fbuild/prod` are deliberately separate caches: one
//! root per mode keeps a dev daemon's GC ticks and install locks away from the
//! tree a `prod` build is using (FastLED/fbuild#2410). Separate indexes do not
//! require separate *bytes* though, and on one host the two roots held ~23 GB
//! of toolchains with the same `+esp32c6` copy in both (FastLED/fbuild#2781).
//!
//! Before a staged tree commits, every file that is byte-identical to its twin
//! under the other root is replaced by a link to that twin: a hard link when the
//! volume allows one, else a reflink, else the staged copy stays. Eviction is
//! unaffected — unlinking one root's path only drops a link count, so the other
//! root keeps its file.

use std::fs::File;
use std::io::Read;
use std::path::Path;

use fbuild_core::path::NormalizedPath;
use walkdir::WalkDir;

/// Scratch name a delivery lands in before it replaces the staged file.
///
/// Inside the staging tree, so the three tiers all write to the same volume as
/// the file they replace and nothing is left outside the tree the caller owns.
const SCRATCH: &str = ".crossroot-alias";

/// Read size for the byte comparison: large enough not to thrash syscalls on a
/// 100 MB compiler binary, small enough to stay off the allocator.
const COMPARE_CHUNK: usize = 64 * 1024;

/// How a staged file reached its final aliased state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Delivery {
    /// A second hard link to the other root's inode: no new blocks, one copy.
    HardLink,
    /// A copy-on-write clone sharing the other root's extents.
    Reflink,
    /// A byte-for-byte copy, for a volume that supports neither.
    Copy,
}

/// What [`alias_identical_files`] did to a staged tree.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct AliasOutcome {
    /// Files replaced by a hard link to the other root's file.
    pub(crate) hardlinked: usize,
    /// Files replaced by a reflink of the other root's file.
    pub(crate) reflinked: usize,
    /// Files restored as a plain copy after every alias tier was refused.
    pub(crate) copied: usize,
    /// Files with no byte-identical twin, or a delivery that could not commit.
    pub(crate) left_alone: usize,
}

impl AliasOutcome {
    /// Files whose bytes the volume now stores once instead of twice.
    pub(crate) fn aliased(&self) -> usize {
        self.hardlinked + self.reflinked
    }

    /// Per-tier counts, for the install log line.
    pub(crate) fn summary(&self) -> String {
        format!(
            "{} hard links, {} reflinks, {} copied, {} left alone",
            self.hardlinked, self.reflinked, self.copied, self.left_alone
        )
    }
}

/// Replace every file of `staging` that is byte-identical to its twin under
/// `twin_root` with a link to that twin.
///
/// A file with no twin, a twin of a different size or content, or a delivery no
/// tier could commit keeps the staged copy it was extracted with — this never
/// leaves a file missing.
pub(crate) fn alias_identical_files(staging: &Path, twin_root: &Path) -> AliasOutcome {
    alias_files(
        staging,
        twin_root,
        &[Delivery::HardLink, Delivery::Reflink, Delivery::Copy],
    )
}

/// [`alias_identical_files`] over an explicit tier list.
///
/// The production call passes every tier; a test passes one to prove what
/// happens when the volume refuses the cheaper ones.
pub(crate) fn alias_files(staging: &Path, twin_root: &Path, tiers: &[Delivery]) -> AliasOutcome {
    let staging_root = NormalizedPath::new(staging);
    let twin_root = NormalizedPath::new(twin_root);
    let scratch = staging_root.join(SCRATCH);
    let mut outcome = AliasOutcome::default();
    for entry in WalkDir::new(staging)
        .follow_links(false)
        .into_iter()
        .flatten()
    {
        if entry.file_name().to_string_lossy() == SCRATCH {
            continue;
        }
        let file = entry.path();
        if !entry.file_type().is_file() {
            continue;
        }
        let staged = NormalizedPath::new(file);
        let twin = staged
            .relative_to(&staging_root)
            .map(|relative| twin_root.join(relative.as_path()));
        let Some(twin) = twin.filter(|twin| same_bytes(staged.as_path(), twin.as_path())) else {
            outcome.left_alone += 1;
            continue;
        };
        match deliver(twin.as_path(), staged.as_path(), scratch.as_path(), tiers) {
            Some(Delivery::HardLink) => outcome.hardlinked += 1,
            Some(Delivery::Reflink) => outcome.reflinked += 1,
            Some(Delivery::Copy) => outcome.copied += 1,
            None => outcome.left_alone += 1,
        }
    }
    let _ = std::fs::remove_file(scratch.as_path());
    outcome
}

/// Land `twin` at `staged` with the cheapest tier of `tiers` the volume allows.
///
/// Each attempt writes to `scratch` first and only then replaces `staged`, so a
/// refused tier leaves the staged file untouched instead of half-replaced.
fn deliver(twin: &Path, staged: &Path, scratch: &Path, tiers: &[Delivery]) -> Option<Delivery> {
    for tier in tiers {
        let landed = match tier {
            Delivery::HardLink => std::fs::hard_link(twin, scratch).is_ok(),
            Delivery::Reflink => reflink_copy::reflink(twin, scratch).is_ok(),
            Delivery::Copy => std::fs::copy(twin, scratch).is_ok(),
        };
        if !landed {
            continue;
        }
        if fbuild_core::platform::fs::replace_file(scratch, staged).is_ok() {
            return Some(*tier);
        }
        let _ = std::fs::remove_file(scratch);
    }
    None
}

/// True when `left` and `right` are regular files of identical bytes.
fn same_bytes(left: &Path, right: &Path) -> bool {
    let (Ok(left_meta), Ok(right_meta)) = (std::fs::metadata(left), std::fs::metadata(right))
    else {
        return false;
    };
    if !left_meta.is_file() || !right_meta.is_file() || left_meta.len() != right_meta.len() {
        return false;
    }
    let (Ok(mut left_file), Ok(mut right_file)) = (File::open(left), File::open(right)) else {
        return false;
    };
    let (mut left_buf, mut right_buf) = ([0u8; COMPARE_CHUNK], [0u8; COMPARE_CHUNK]);
    loop {
        let (Ok(left_n), Ok(right_n)) = (
            left_file.read(&mut left_buf),
            right_file.read(&mut right_buf),
        ) else {
            return false;
        };
        if left_n != right_n || left_buf[..left_n] != right_buf[..right_n] {
            return false;
        }
        if left_n == 0 {
            return true;
        }
    }
}
