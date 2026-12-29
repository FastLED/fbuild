//! Cross-run framework core artifact cache.
//!
//! Per-project `core/` build directories are intentionally local to a project,
//! but CI wants the expensive framework objects to survive across runs. This
//! module stores only the reusable core artifacts under
//! `~/.fbuild/{dev|prod}/cache/core/<hash>/` and hydrates project `core/` dirs
//! before normal incremental rebuild checks run.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use fbuild_core::BuildProfile;
use fbuild_core::path::NormalizedPath;
use sha2::{Digest, Sha256};

use crate::compiler::{Compiler, CompilerBase};
use crate::flag_overlay::LanguageExtraFlags;

const CORE_CACHE_VERSION: &str = "fbuild-core-artifacts-v2";

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ArtifactCopyStats {
    pub copied: usize,
    pub skipped: usize,
}

#[derive(Debug, Clone)]
pub struct FrameworkCoreCache {
    key: String,
    path: PathBuf,
}

impl FrameworkCoreCache {
    pub fn new(
        project_dir: &Path,
        platform_label: &str,
        env_name: &str,
        profile: BuildProfile,
        compiler: &dyn Compiler,
        core_sources: &[PathBuf],
        extra_flags: &LanguageExtraFlags,
    ) -> Self {
        let key = core_cache_key(
            project_dir,
            platform_label,
            env_name,
            profile,
            compiler,
            core_sources,
            extra_flags,
        );
        let path = fbuild_packages::Cache::new(project_dir)
            .core_artifacts_dir()
            .join(&key);
        Self { key, path }
    }

    /// Test seam: like [`FrameworkCoreCache::new`], but rooted at an explicit
    /// cache root instead of the process-global `~/.fbuild/{dev|prod}/cache`.
    /// Without this, unit tests write into (and read back from) the REAL user
    /// cache, so leftover artifacts from earlier runs change hydrate counts
    /// and make the tests both flaky and cache-polluting.
    /// Mirrors [`FrameworkCoreCache::new`]'s full signature plus the cache
    /// root, so the argument count is inherent to the seam.
    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    fn new_with_cache_root(
        cache_root: &Path,
        project_dir: &Path,
        platform_label: &str,
        env_name: &str,
        profile: BuildProfile,
        compiler: &dyn Compiler,
        core_sources: &[PathBuf],
        extra_flags: &LanguageExtraFlags,
    ) -> Self {
        let key = core_cache_key(
            project_dir,
            platform_label,
            env_name,
            profile,
            compiler,
            core_sources,
            extra_flags,
        );
        let path = fbuild_packages::Cache::with_cache_root(project_dir, cache_root)
            .core_artifacts_dir()
            .join(&key);
        Self { key, path }
    }

    pub fn key(&self) -> &str {
        &self.key
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn hydrate(
        &self,
        core_build_dir: &Path,
        compiler: &dyn Compiler,
        core_sources: &[PathBuf],
        extra_flags: &LanguageExtraFlags,
    ) -> std::io::Result<ArtifactCopyStats> {
        if !self.path.is_dir() {
            return Ok(ArtifactCopyStats::default());
        }
        let mut outcome = copy_artifacts(&self.path, core_build_dir, false, false, true)?;
        if outcome.deliveries.aliased() > 0 {
            tracing::debug!(
                reflinked = outcome.deliveries.reflinked,
                hardlinked = outcome.deliveries.hardlinked,
                copied = outcome.deliveries.copied,
                "framework core cache hydrate delivered without byte copies"
            );
        }
        let refreshed = refresh_command_hashes(
            core_build_dir,
            compiler,
            core_sources,
            extra_flags,
            &outcome.copied_objects,
        )?;
        outcome.stats.copied += refreshed;
        Ok(outcome.stats)
    }

    pub fn store(&self, core_build_dir: &Path) -> std::io::Result<ArtifactCopyStats> {
        if !core_build_dir.is_dir() {
            return Ok(ArtifactCopyStats::default());
        }
        std::fs::create_dir_all(&self.path)?;
        // Never aliased: the cache owns its own bytes, so a later in-place
        // write in a project's build dir can never corrupt a shared entry.
        Ok(copy_artifacts(core_build_dir, &self.path, true, true, false)?.stats)
    }

    /// Build-output line for a [`Self::hydrate`] outcome. CI logs only carry
    /// build output, so this is how a restored cache shows it was used
    /// (FastLED/fbuild#1433).
    pub fn hydrate_summary(&self, outcome: &std::io::Result<ArtifactCopyStats>) -> String {
        let key = short_key(&self.key);
        match outcome {
            Ok(stats) if stats.copied > 0 || stats.skipped > 0 => format!(
                "framework core cache: hit key={key} copied={} skipped={}",
                stats.copied, stats.skipped
            ),
            Ok(_) => format!("framework core cache: miss key={key}"),
            Err(error) => format!("framework core cache: hydrate failed key={key}: {error}"),
        }
    }

    /// Build-output line for a [`Self::store`] outcome.
    pub fn store_summary(&self, outcome: &std::io::Result<ArtifactCopyStats>) -> String {
        let key = short_key(&self.key);
        match outcome {
            Ok(stats) if stats.copied > 0 => {
                format!(
                    "framework core cache: stored key={key} copied={}",
                    stats.copied
                )
            }
            Ok(_) => format!("framework core cache: up to date key={key}"),
            Err(error) => format!("framework core cache: store failed key={key}: {error}"),
        }
    }

    /// Remove only this content-addressed cache entry.
    ///
    /// The parent cache root may contain entries for other projects,
    /// environments, profiles, or compiler signatures and must remain intact.
    pub fn remove(&self) -> std::io::Result<()> {
        match std::fs::remove_dir_all(&self.path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error),
        }
    }
}

/// Enough of a sha256 key to tell entries apart in a log line.
fn short_key(key: &str) -> &str {
    &key[..key.len().min(12)]
}

fn core_cache_key(
    project_dir: &Path,
    platform_label: &str,
    _env_name: &str,
    profile: BuildProfile,
    compiler: &dyn Compiler,
    core_sources: &[PathBuf],
    extra_flags: &LanguageExtraFlags,
) -> String {
    let mut hasher = Sha256::new();
    hasher.update(CORE_CACHE_VERSION.as_bytes());
    hasher.update([0]);
    hasher.update(env!("CARGO_PKG_VERSION").as_bytes());
    hasher.update([0]);
    hasher.update(platform_label.as_bytes());
    hasher.update([0]);
    // FastLED/fbuild#2737: omit `env_name` so `[env:xiao]` and `[env:xiao_c6]`
    // with identical board/MCU/toolchain/flags share one global core cache.
    hasher.update(profile.as_dir_name().as_bytes());
    hasher.update([0]);

    let mut source_entries: Vec<_> = core_sources
        .iter()
        .map(|source| {
            // FastLED/fbuild#911 — path-shape slash normalization goes
            // through `NormalizedPath::display_slash()`.
            let source_path = if source.is_absolute() {
                fbuild_core::path::path_arg_for_compile_cwd(source, project_dir)
            } else {
                NormalizedPath::from(source.as_path()).display_slash()
            };
            let source_flags = extra_flags.for_source(source);
            let signature = compiler.artifact_cache_signature(project_dir, source, &source_flags);
            let content = file_content_digest(source);
            (source_path, signature, content)
        })
        .collect();
    source_entries.sort_by(|a, b| a.0.cmp(&b.0));

    for (source_path, signature, content) in source_entries {
        hasher.update(source_path.as_bytes());
        hasher.update([0]);
        hasher.update(signature.as_bytes());
        hasher.update([0]);
        hasher.update(content.as_bytes());
        hasher.update([0xff]);
    }

    format!("{:x}", hasher.finalize())
}

struct CachedFileDigest {
    len: u64,
    mtime_nanos: u128,
    digest: String,
}

static FILE_DIGEST_CACHE: OnceLock<
    Mutex<HashMap<fbuild_core::path::NormalizedPath, CachedFileDigest>>,
> = OnceLock::new();

fn file_content_digest(path: &Path) -> String {
    let key = fbuild_core::path::NormalizedPath::new(path);
    let stamp = std::fs::metadata(path).ok().and_then(|meta| {
        let len = meta.len();
        let mtime = meta
            .modified()
            .ok()?
            .duration_since(std::time::UNIX_EPOCH)
            .ok()?
            .as_nanos();
        Some((len, mtime))
    });
    if let Some((len, mtime)) = stamp {
        let cache = FILE_DIGEST_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
        if let Ok(guard) = cache.lock() {
            if let Some(entry) = guard.get(&key) {
                if entry.len == len && entry.mtime_nanos == mtime {
                    return entry.digest.clone();
                }
            }
        }
    }
    let digest = match std::fs::read(path) {
        Ok(bytes) => {
            let mut hasher = Sha256::new();
            hasher.update(bytes);
            format!("sha256:{:x}", hasher.finalize())
        }
        Err(e) => format!("unreadable:{}", e.kind()),
    };
    if let Some((len, mtime)) = stamp {
        let cache = FILE_DIGEST_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
        if let Ok(mut guard) = cache.lock() {
            if guard.len() >= 4096 {
                guard.clear();
            }
            guard.insert(
                key,
                CachedFileDigest {
                    len,
                    mtime_nanos: mtime,
                    digest: digest.clone(),
                },
            );
        }
    }
    digest
}

/// Deliver a cached artifact file to `dst` using the cheapest tier the
/// filesystem supports (`reflink` -> `hard_link` -> `copy`), preserving mtime.
/// Shared by `FrameworkCoreCache`, `FrameworkLibraryCache`, Sketch PCH, and
/// library archive caches (FastLED/fbuild#2736, #2738, #2739).
pub fn deliver_artifact_file(src: &Path, dst: &Path, alias_ok: bool) -> std::io::Result<()> {
    let _ = deliver_artifact(src, dst, alias_ok)?;
    Ok(())
}

/// Copy one directory of artifacts into another.
///
/// `alias_ok` selects how each file is delivered: see [`deliver_artifact`].
/// Hydration may alias (the build dir only ever replaces cached objects, never
/// mutates them in place); [`FrameworkCoreCache::store`] may not, because the
/// cache has to own its bytes.
fn copy_artifacts(
    src_dir: &Path,
    dst_dir: &Path,
    overwrite: bool,
    include_cmdhash: bool,
    alias_ok: bool,
) -> std::io::Result<ArtifactCopyOutcome> {
    std::fs::create_dir_all(dst_dir)?;
    let mut outcome = ArtifactCopyOutcome::default();
    for entry in std::fs::read_dir(src_dir)? {
        let entry = entry?;
        if !entry.file_type()?.is_file() {
            continue;
        }
        let src = entry.path();
        if !is_core_artifact(&src, include_cmdhash) {
            continue;
        }
        let dst = dst_dir.join(entry.file_name());
        if dst.exists() {
            if !overwrite || is_identical_artifact(&src, &dst) {
                outcome.stats.skipped += 1;
                continue;
            }
            std::fs::remove_file(&dst)?;
        }
        outcome
            .deliveries
            .record(deliver_artifact(&src, &dst, alias_ok)?);
        if is_object_artifact(&src) {
            outcome.copied_objects.insert(entry.file_name());
        }
        outcome.stats.copied += 1;
    }
    Ok(outcome)
}

/// True when `src` and `dst` already hold identical artifact bytes. Lets
/// `FrameworkCoreCache::store` skip rewriting all 168 files on warm 1-line
/// sketch edits (FastLED/fbuild#2730).
fn is_identical_artifact(src: &Path, dst: &Path) -> bool {
    let (Ok(src_meta), Ok(dst_meta)) = (std::fs::metadata(src), std::fs::metadata(dst)) else {
        return false;
    };
    if src_meta.len() != dst_meta.len() {
        return false;
    }
    match (std::fs::read(src), std::fs::read(dst)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

#[derive(Default)]
struct ArtifactCopyOutcome {
    stats: ArtifactCopyStats,
    copied_objects: HashSet<std::ffi::OsString>,
    deliveries: DeliveryTally,
}

/// How each artifact reached the destination, for the hydrate debug line.
#[derive(Debug, Default, Clone, Copy)]
struct DeliveryTally {
    reflinked: usize,
    hardlinked: usize,
    copied: usize,
}

impl DeliveryTally {
    fn record(&mut self, delivery: Delivery) {
        match delivery {
            Delivery::Reflink => self.reflinked += 1,
            Delivery::HardLink => self.hardlinked += 1,
            Delivery::Copy => self.copied += 1,
        }
    }

    /// Deliveries that avoided copying the object's bytes.
    fn aliased(&self) -> usize {
        self.reflinked + self.hardlinked
    }
}

/// How a cached artifact reached its destination.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Delivery {
    /// Copy-on-write clone: an independent file sharing the original's
    /// extents (btrfs/XFS/APFS/ReFS). No bytes move and later writes to either
    /// file stay private.
    Reflink,
    /// A second hard link to the cached inode: free on every filesystem, but
    /// only ever into a build directory, and only on one volume.
    HardLink,
    /// A byte-for-byte copy: the portable fallback.
    Copy,
}

/// Deliver `src` to `dst`, preferring the cheapest tier the volume supports.
///
/// `hydrate` used to `fs::copy` all 118 framework core objects into every new
/// project directory: 1.17 s of pure byte movement per fresh build, on a
/// filesystem where nothing was reflinked (`reflink_count=0, copy_count=2` in
/// the zccache journal; FastLED/fbuild#1414 finding 3). Both cheaper tiers fall
/// back to the next one when the filesystem refuses them (`EOPNOTSUPP` on an
/// ext4 reflink, `EXDEV` for a hard link across volumes), so the caller never
/// has to probe the volume first and a copy is still the floor.
///
/// `alias_ok` is the caller's statement that the destination may share storage
/// with the source. It is false for `store`, where the cache must own its
/// bytes.
fn deliver_artifact(src: &Path, dst: &Path, alias_ok: bool) -> std::io::Result<Delivery> {
    if alias_ok {
        if reflink_copy::reflink(src, dst).is_ok() {
            copy_mtime(src, dst);
            return Ok(Delivery::Reflink);
        }
        // A hard link keeps the cached mtime for free and is supported
        // everywhere a build tree and the cache share a volume.
        if std::fs::hard_link(src, dst).is_ok() {
            return Ok(Delivery::HardLink);
        }
    }
    copy_preserving_mtime(src, dst)?;
    Ok(Delivery::Copy)
}

fn is_core_artifact(path: &Path, include_cmdhash: bool) -> bool {
    matches!(
        path.extension().and_then(|ext| ext.to_str()),
        Some("o" | "d")
    ) || (include_cmdhash
        && matches!(
            path.extension().and_then(|ext| ext.to_str()),
            Some("cmdhash")
        ))
}

fn is_object_artifact(path: &Path) -> bool {
    matches!(path.extension().and_then(|ext| ext.to_str()), Some("o"))
}

fn refresh_command_hashes(
    core_build_dir: &Path,
    compiler: &dyn Compiler,
    core_sources: &[PathBuf],
    extra_flags: &LanguageExtraFlags,
    copied_objects: &HashSet<std::ffi::OsString>,
) -> std::io::Result<usize> {
    let mut refreshed = 0;
    for source in core_sources {
        let obj = CompilerBase::object_path(source, core_build_dir);
        let Some(name) = obj.file_name() else {
            continue;
        };
        if !copied_objects.contains(name) {
            continue;
        }
        let source_flags = extra_flags.for_source(source);
        let signature = compiler.rebuild_signature(source, &source_flags, &obj);
        std::fs::write(obj.with_extension("cmdhash"), signature)?;
        refreshed += 1;
    }
    Ok(refreshed)
}

fn copy_preserving_mtime(src: &Path, dst: &Path) -> std::io::Result<u64> {
    let bytes = std::fs::copy(src, dst)?;
    copy_mtime(src, dst);
    Ok(bytes)
}

/// Give `dst` the source's mtime. Incremental rebuild checks compare mtimes, so
/// a delivery that lost them would look like a stale object and recompile the
/// whole framework core — the exact cost the cache exists to avoid.
fn copy_mtime(src: &Path, dst: &Path) {
    if let (Ok(meta), Ok(file)) = (
        src.metadata(),
        std::fs::File::options().write(true).open(dst),
    ) {
        if let Ok(mtime) = meta.modified() {
            let _ = file.set_modified(mtime);
        }
    }
}

#[cfg(test)]
#[path = "framework_core_cache_tests.rs"]
mod tests;
