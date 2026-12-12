//! First-class fbuild cache archiving: pack the fbuild cache (toolchains,
//! platforms, framework/package checkouts, downloaded archives, the sqlite
//! index, …) into a single self-describing `.tar.zst`, and restore it.
//!
//! This is the engine behind `fbuild cache save|restore|list|verify`
//! (FastLED/fbuild#527). It replaces the fragile "cache these six paths"
//! `actions/cache@v4` workaround every fbuild consumer grows in CI: one
//! archive, one key, and consumers stop having to know fbuild's internal cache
//! layout.
//!
//! Archive shape (mirrors soldr's `cache_lib` `.tar.zst`):
//!
//! ```text
//! FBUILD_CACHE_MANIFEST.pb   # prost manifest (version, slices, counts, hashes)
//! toolchains/...             # each included slice, prefixed by slice name
//! archives/...
//! installed/...
//! index                      # single-file slices store one bytes entry
//! ```
//!
//! The manifest is hand-written prost (no `protoc` / build.rs — the same
//! convention the rest of fbuild uses). v1 is a full snapshot; delta archives,
//! mtime replay, and a zccache `gha-cache` sidecar are explicit v2 items
//! (the `zccache` engine store is available here as an opt-in slice instead).

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{Read, Write};
use std::path::{Component, Path};

use fbuild_core::{FbuildError, Result, path::NormalizedPath};
use prost::Message;
use sha2::{Digest, Sha256};

/// Manifest entry name inside the archive. Read first so `list`/`verify` never
/// have to stream the whole payload.
const MANIFEST_ENTRY: &str = "FBUILD_CACHE_MANIFEST.pb";

/// Bumped whenever the archive layout changes incompatibly.
const FORMAT_VERSION: u32 = 1;

/// Normalized tar mode for regular non-executable files and the manifest.
const FILE_MODE_DEFAULT: u32 = 0o644;

/// Normalized tar mode for Unix executable files (any `0o111` bit set).
const FILE_MODE_EXECUTABLE: u32 = 0o755;

/// Default zstd level. Matches setup-soldr's measured sweet spot: ~9 is a good
/// ratio/speed tradeoff for GHA cache payloads (19 is far slower for marginal
/// gains). Range 1..=22.
pub const DEFAULT_ZSTD_LEVEL: i32 = 9;

/// Which fbuild root a slice hangs off.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Root {
    /// `get_cache_root()` — `~/.fbuild/{dev|prod}/cache` (or `$FBUILD_CACHE_DIR`).
    Cache,
    /// `get_fbuild_root()` — `~/.fbuild/{dev|prod}` (for the `zccache` store).
    Fbuild,
}

/// A named, self-contained region of the cache.
struct SliceDef {
    /// Stable slice name (also the archive path prefix).
    name: &'static str,
    root: Root,
    /// Path of the slice relative to its root.
    rel: &'static str,
    /// A single file (e.g. `index.sqlite`) vs a directory tree.
    is_file: bool,
    /// Included in a default `save` (no `--include`).
    default: bool,
}

/// The full slice registry. Downloaded packages are on by default. Build
/// payloads (`core`, `framework-libs`, `library-selection`) are opt-in: they
/// are per board, so CI keeps them in their own cache entry instead of mixing
/// them into the packages every board shares (FastLED/fbuild#1433). The
/// `zccache` engine store (a different root, content-addressed, often better
/// left to zccache itself) is opt-in too.
const SLICES: &[SliceDef] = &[
    SliceDef {
        name: "toolchains",
        root: Root::Cache,
        rel: "toolchains",
        is_file: false,
        default: true,
    },
    SliceDef {
        name: "platforms",
        root: Root::Cache,
        rel: "platforms",
        is_file: false,
        default: true,
    },
    SliceDef {
        name: "packages",
        root: Root::Cache,
        rel: "packages",
        is_file: false,
        default: true,
    },
    SliceDef {
        name: "libraries",
        root: Root::Cache,
        rel: "libraries",
        is_file: false,
        default: true,
    },
    SliceDef {
        name: "archives",
        root: Root::Cache,
        rel: "archives",
        is_file: false,
        default: true,
    },
    SliceDef {
        name: "installed",
        root: Root::Cache,
        rel: "installed",
        is_file: false,
        default: true,
    },
    SliceDef {
        name: "index",
        root: Root::Cache,
        rel: "index.sqlite",
        is_file: true,
        default: true,
    },
    SliceDef {
        name: "core",
        root: Root::Cache,
        rel: "core",
        is_file: false,
        default: false,
    },
    SliceDef {
        name: "framework-libs",
        root: Root::Cache,
        rel: "framework-libs",
        is_file: false,
        default: false,
    },
    SliceDef {
        name: "library-selection",
        root: Root::Cache,
        rel: "library-selection",
        is_file: false,
        default: false,
    },
    SliceDef {
        name: "zccache",
        root: Root::Fbuild,
        rel: "zccache",
        is_file: false,
        default: false,
    },
];

/// All slice names (for CLI help / validation).
pub fn all_slice_names() -> Vec<&'static str> {
    SLICES.iter().map(|s| s.name).collect()
}

/// Default slice names included by a bare `save`.
pub fn default_slice_names() -> Vec<&'static str> {
    SLICES
        .iter()
        .filter(|s| s.default)
        .map(|s| s.name)
        .collect()
}

fn find_slice(name: &str) -> Option<&'static SliceDef> {
    SLICES.iter().find(|s| s.name == name)
}

// ─── prost manifest (hand-written, no protoc) ────────────────────────────────

/// Per-slice inventory recorded in the archive manifest.
#[derive(Clone, PartialEq, Message)]
pub struct SliceInfo {
    #[prost(string, tag = "1")]
    pub name: String,
    #[prost(uint64, tag = "2")]
    pub file_count: u64,
    #[prost(uint64, tag = "3")]
    pub byte_count: u64,
    /// Hex sha256 over the slice's sorted `(relpath, bytes)` stream.
    #[prost(string, tag = "4")]
    pub content_hash: String,
}

/// Top-level archive manifest.
#[derive(Clone, PartialEq, Message)]
pub struct CacheManifest {
    #[prost(uint32, tag = "1")]
    pub format_version: u32,
    #[prost(string, tag = "2")]
    pub fbuild_version: String,
    #[prost(message, repeated, tag = "3")]
    pub slices: Vec<SliceInfo>,
}

impl CacheManifest {
    /// Total bytes across all slices.
    pub fn total_bytes(&self) -> u64 {
        self.slices.iter().map(|s| s.byte_count).sum()
    }
    /// Total file count across all slices.
    pub fn total_files(&self) -> u64 {
        self.slices.iter().map(|s| s.file_count).sum()
    }
}

// ─── slice enumeration + hashing ─────────────────────────────────────────────

fn root_path(root: Root, cache_dir: &Path) -> NormalizedPath {
    match root {
        Root::Cache => NormalizedPath::new(cache_dir),
        // The zccache store is a sibling of `cache/` under the fbuild root.
        Root::Fbuild => cache_dir
            .parent()
            .map(|p| p.to_path_buf())
            .unwrap_or_else(fbuild_paths::get_fbuild_root)
            .into(),
    }
}

/// Absolute source path of a slice on disk (may not exist).
fn slice_source(slice: &SliceDef, cache_dir: &Path) -> NormalizedPath {
    root_path(slice.root, cache_dir).join(slice.rel)
}

/// Sorted `(relpath, absolute_path)` list of every regular file under a slice.
/// `relpath` uses forward slashes and is relative to the slice source dir
/// (empty string for a single-file slice).
fn slice_files(slice: &SliceDef, cache_dir: &Path) -> Result<Vec<(String, NormalizedPath)>> {
    let src = slice_source(slice, cache_dir);
    if slice.is_file {
        return Ok(if src.is_file() {
            vec![(String::new(), src)]
        } else {
            Vec::new()
        });
    }
    if !src.is_dir() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    for entry in walkdir::WalkDir::new(&src).follow_links(false) {
        let entry =
            entry.map_err(|e| FbuildError::PackageError(format!("cache walk failed: {e}")))?;
        if !entry.file_type().is_file() {
            continue;
        }
        let path = NormalizedPath::new(entry.path());
        let rel = path
            .relative_to(&src)
            .ok_or_else(|| {
                FbuildError::PackageError(format!(
                    "relpath: {} is outside {}",
                    path.display(),
                    src.display()
                ))
            })?
            .display_slash();
        out.push((rel, path));
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(out)
}

/// sha256 over the slice's sorted `(relpath\0 len bytes)` stream — a stable
/// content fingerprint independent of filesystem mtimes.
fn hash_slice(files: &[(String, Vec<u8>)]) -> String {
    let mut h = Sha256::new();
    for (rel, bytes) in files {
        h.update((rel.len() as u64).to_le_bytes());
        h.update(rel.as_bytes());
        h.update((bytes.len() as u64).to_le_bytes());
        h.update(bytes);
    }
    format!("{:x}", h.finalize())
}

/// Archive path for a slice file entry.
fn archive_path(slice_name: &str, rel: &str, is_file: bool) -> String {
    if is_file || rel.is_empty() {
        slice_name.to_string()
    } else {
        format!("{slice_name}/{rel}")
    }
}

// ─── save ────────────────────────────────────────────────────────────────────

/// Which slices to save.
pub enum SliceSelection {
    /// All `default` slices.
    Default,
    /// Exactly these slice names (validated).
    Explicit(Vec<String>),
}

fn resolve_selection(sel: &SliceSelection, exclude: &[String]) -> Result<Vec<&'static SliceDef>> {
    let mut names: Vec<&'static str> = match sel {
        SliceSelection::Default => default_slice_names(),
        SliceSelection::Explicit(v) => {
            let mut out = Vec::new();
            for n in v {
                let slice = find_slice(n).ok_or_else(|| {
                    FbuildError::PackageError(format!(
                        "unknown cache slice {n:?}; valid: {}",
                        all_slice_names().join(", ")
                    ))
                })?;
                out.push(slice.name);
            }
            out
        }
    };
    names.retain(|n| !exclude.iter().any(|e| e == n));
    Ok(names.into_iter().filter_map(find_slice).collect())
}

struct ArchiveEntry {
    path: String,
    bytes: Vec<u8>,
    mode: u32,
}

/// Normalized deterministic tar mode for a source file on disk.
///
/// On Unix, any execute bit (`0o111`) maps to `0o755` and all other regular
/// files map to `0o644` so archives remain reproducible across host umasks.
/// On non-Unix hosts every regular file records `0o644`.
fn archive_file_mode(path: &Path) -> Result<u32> {
    if !fbuild_core::platform::host::is_unix() {
        return Ok(FILE_MODE_DEFAULT);
    }
    let metadata = std::fs::metadata(path)
        .map_err(|e| FbuildError::PackageError(format!("metadata {}: {e}", path.display())))?;
    Ok(if fbuild_core::platform::fs::is_executable(&metadata) {
        FILE_MODE_EXECUTABLE
    } else {
        FILE_MODE_DEFAULT
    })
}

/// Write a `.tar.zst` snapshot of the selected cache slices. Returns the
/// manifest that was written (also embedded in the archive).
pub fn save(
    cache_dir: &Path,
    out_archive: &Path,
    selection: &SliceSelection,
    exclude: &[String],
    zstd_level: i32,
) -> Result<CacheManifest> {
    let slices = resolve_selection(selection, exclude)?;

    // Build the manifest + collect each slice's files (with contents, so the
    // hash is content- not mtime-based).
    let mut manifest = CacheManifest {
        format_version: FORMAT_VERSION,
        fbuild_version: env!("CARGO_PKG_VERSION").to_string(),
        slices: Vec::new(),
    };
    // Entries to write in deterministic order.
    let mut entries: Vec<ArchiveEntry> = Vec::new();
    for slice in &slices {
        let files = slice_files(slice, cache_dir)?;
        let mut loaded: Vec<(String, Vec<u8>)> = Vec::with_capacity(files.len());
        let mut modes: Vec<u32> = Vec::with_capacity(files.len());
        let mut byte_count = 0u64;
        for (rel, abs) in &files {
            let bytes = std::fs::read(abs)
                .map_err(|e| FbuildError::PackageError(format!("read {}: {e}", abs.display())))?;
            let mode = archive_file_mode(abs)?;
            byte_count += bytes.len() as u64;
            loaded.push((rel.clone(), bytes));
            modes.push(mode);
        }
        manifest.slices.push(SliceInfo {
            name: slice.name.to_string(),
            file_count: loaded.len() as u64,
            byte_count,
            content_hash: hash_slice(&loaded),
        });
        for ((rel, bytes), mode) in loaded.into_iter().zip(modes) {
            entries.push(ArchiveEntry {
                path: archive_path(slice.name, &rel, slice.is_file),
                bytes,
                mode,
            });
        }
    }

    if let Some(parent) = out_archive.parent() {
        std::fs::create_dir_all(parent).ok();
    }
    let file = File::create(out_archive)
        .map_err(|e| FbuildError::PackageError(format!("create archive: {e}")))?;
    let level = zstd_level.clamp(1, 22);
    let encoder = zstd::stream::write::Encoder::new(file, level)
        .map_err(|e| FbuildError::PackageError(format!("zstd init: {e}")))?
        .auto_finish();
    let mut tar = tar::Builder::new(encoder);
    tar.mode(tar::HeaderMode::Deterministic);

    // Manifest first.
    let manifest_bytes = manifest.encode_to_vec();
    append_bytes(&mut tar, MANIFEST_ENTRY, &manifest_bytes, FILE_MODE_DEFAULT)?;
    for entry in &entries {
        append_bytes(&mut tar, &entry.path, &entry.bytes, entry.mode)?;
    }
    tar.finish()
        .map_err(|e| FbuildError::PackageError(format!("tar finish: {e}")))?;
    Ok(manifest)
}

fn append_bytes<W: Write>(
    tar: &mut tar::Builder<W>,
    path: &str,
    bytes: &[u8],
    mode: u32,
) -> Result<()> {
    let mut header = tar::Header::new_gnu();
    header.set_size(bytes.len() as u64);
    header.set_mode(mode);
    header.set_cksum();
    tar.append_data(&mut header, path, bytes)
        .map_err(|e| FbuildError::PackageError(format!("tar append {path}: {e}")))
}

// ─── read manifest / list / verify ───────────────────────────────────────────

fn open_tar(
    archive: &Path,
) -> Result<tar::Archive<zstd::stream::read::Decoder<'static, std::io::BufReader<File>>>> {
    let file =
        File::open(archive).map_err(|e| FbuildError::PackageError(format!("open archive: {e}")))?;
    let decoder = zstd::stream::read::Decoder::new(file)
        .map_err(|e| FbuildError::PackageError(format!("zstd open: {e}")))?;
    Ok(tar::Archive::new(decoder))
}

/// Read just the manifest (cheap — it's the first entry).
pub fn read_manifest(archive: &Path) -> Result<CacheManifest> {
    let mut tar = open_tar(archive)?;
    let entries = tar
        .entries()
        .map_err(|e| FbuildError::PackageError(format!("tar entries: {e}")))?;
    for entry in entries {
        let mut entry = entry.map_err(|e| FbuildError::PackageError(format!("tar entry: {e}")))?;
        let path = entry
            .path()
            .map_err(|e| FbuildError::PackageError(format!("entry path: {e}")))?
            .to_string_lossy()
            .to_string();
        if path == MANIFEST_ENTRY {
            let mut buf = Vec::new();
            entry
                .read_to_end(&mut buf)
                .map_err(|e| FbuildError::PackageError(format!("read manifest: {e}")))?;
            return CacheManifest::decode(buf.as_slice())
                .map_err(|e| FbuildError::PackageError(format!("decode manifest: {e}")));
        }
    }
    Err(FbuildError::PackageError(
        "archive has no FBUILD_CACHE_MANIFEST.pb — not an fbuild cache archive".into(),
    ))
}

/// Full integrity check: re-hash every slice's payload from the archive and
/// compare against the manifest's recorded `content_hash`. Returns the verified
/// manifest, or an error naming the first slice that fails.
pub fn verify(archive: &Path) -> Result<CacheManifest> {
    let manifest = read_manifest(archive)?;
    if manifest.format_version != FORMAT_VERSION {
        return Err(FbuildError::PackageError(format!(
            "archive format v{} not supported (this build understands v{FORMAT_VERSION})",
            manifest.format_version
        )));
    }
    // Rebuild per-slice (relpath, bytes) from the archive payload.
    let mut by_slice: BTreeMap<String, Vec<(String, Vec<u8>)>> = BTreeMap::new();
    let mut tar = open_tar(archive)?;
    for entry in tar
        .entries()
        .map_err(|e| FbuildError::PackageError(format!("tar entries: {e}")))?
    {
        let mut entry = entry.map_err(|e| FbuildError::PackageError(format!("tar entry: {e}")))?;
        let path = entry
            .path()
            .map_err(|e| FbuildError::PackageError(format!("entry path: {e}")))?
            .to_string_lossy()
            .to_string();
        if path == MANIFEST_ENTRY {
            continue;
        }
        let (slice_name, rel) = split_archive_path(&path);
        let mut bytes = Vec::new();
        entry
            .read_to_end(&mut bytes)
            .map_err(|e| FbuildError::PackageError(format!("read {path}: {e}")))?;
        by_slice.entry(slice_name).or_default().push((rel, bytes));
    }
    for info in &manifest.slices {
        let mut files = by_slice.remove(&info.name).unwrap_or_default();
        files.sort_by(|a, b| a.0.cmp(&b.0));
        let got = hash_slice(&files);
        if got != info.content_hash {
            return Err(FbuildError::PackageError(format!(
                "slice {:?} failed verification: manifest {} != archive {}",
                info.name, info.content_hash, got
            )));
        }
    }
    Ok(manifest)
}

/// Split `toolchains/a/b.txt` → (`toolchains`, `a/b.txt`); `index` → (`index`, ``).
fn split_archive_path(path: &str) -> (String, String) {
    match path.split_once('/') {
        Some((slice, rel)) => (slice.to_string(), rel.to_string()),
        None => (path.to_string(), String::new()),
    }
}

fn has_windows_drive_prefix(s: &str) -> bool {
    let bytes = s.as_bytes();
    bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':'
}

fn has_unsafe_components(s: &str) -> bool {
    Path::new(s)
        .components()
        .any(|c| !matches!(c, Component::Normal(_) | Component::CurDir))
}

/// Validate a raw archive entry path and split it into `(slice_name, rel)`.
///
/// Rejects empty paths, backslashes, NUL bytes, Windows drive prefixes, empty
/// leading segments after the slice prefix (e.g. `toolchains//tmp/escaped`),
/// and any `RootDir`, `Prefix`, or `ParentDir` component. Benign filenames
/// containing literal `..` inside a normal component (e.g. `foo..bar.h`) are
/// allowed.
fn parse_safe_archive_path(path: &str) -> Result<(String, String)> {
    let unsafe_err = || FbuildError::PackageError(format!("refusing unsafe archive path {path:?}"));
    if path.is_empty()
        || path.contains('\\')
        || path.contains('\0')
        || has_windows_drive_prefix(path)
        || has_unsafe_components(path)
    {
        return Err(unsafe_err());
    }
    let (slice_name, rel) = split_archive_path(path);
    if slice_name.is_empty()
        || rel.starts_with('/')
        || has_windows_drive_prefix(&rel)
        || has_unsafe_components(&rel)
    {
        return Err(unsafe_err());
    }
    Ok((slice_name, rel))
}

/// Resolve an entry's destination path inside `slice_source(slice, cache_dir)`
/// and verify that it stays within the slice root.
fn resolve_restore_dest(
    slice: &SliceDef,
    cache_dir: &Path,
    path: &str,
    rel: &str,
) -> Result<NormalizedPath> {
    let unsafe_err = || FbuildError::PackageError(format!("refusing unsafe archive path {path:?}"));
    let base = slice_source(slice, cache_dir);
    if slice.is_file {
        if !rel.is_empty() || path.contains('/') {
            return Err(unsafe_err());
        }
        return Ok(base);
    }
    if rel.is_empty() {
        return Err(unsafe_err());
    }
    let dest = base.join(rel);
    let within_slice = dest
        .relative_to(&base)
        .is_some_and(|tail| !tail.as_os_str().is_empty());
    if !within_slice {
        return Err(unsafe_err());
    }
    Ok(dest)
}

// ─── restore ─────────────────────────────────────────────────────────────────

/// Extract every slice in the archive back into `cache_dir` (and the fbuild
/// root for the `zccache` slice). Returns the manifest.
pub fn restore(archive: &Path, cache_dir: &Path) -> Result<CacheManifest> {
    let manifest = read_manifest(archive)?;
    if manifest.format_version != FORMAT_VERSION {
        return Err(FbuildError::PackageError(format!(
            "archive format v{} not supported (this build understands v{FORMAT_VERSION})",
            manifest.format_version
        )));
    }
    std::fs::create_dir_all(cache_dir).ok();

    let mut tar = open_tar(archive)?;
    for entry in tar
        .entries()
        .map_err(|e| FbuildError::PackageError(format!("tar entries: {e}")))?
    {
        let mut entry = entry.map_err(|e| FbuildError::PackageError(format!("tar entry: {e}")))?;
        let path = entry
            .path()
            .map_err(|e| FbuildError::PackageError(format!("entry path: {e}")))?
            .to_string_lossy()
            .to_string();
        if path == MANIFEST_ENTRY {
            continue;
        }
        let (slice_name, rel) = parse_safe_archive_path(&path)?;
        let Some(slice) = find_slice(&slice_name) else {
            // Unknown slice (forward-compat) — skip rather than fail.
            continue;
        };
        let dest = resolve_restore_dest(slice, cache_dir, &path, &rel)?;
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent).map_err(|e| {
                FbuildError::PackageError(format!("mkdir {}: {e}", parent.display()))
            })?;
        }
        let executable = entry.header().mode().is_ok_and(|mode| mode & 0o111 != 0);
        let mut bytes = Vec::new();
        entry
            .read_to_end(&mut bytes)
            .map_err(|e| FbuildError::PackageError(format!("read {path}: {e}")))?;
        std::fs::write(&dest, &bytes)
            .map_err(|e| FbuildError::PackageError(format!("write {}: {e}", dest.display())))?;
        if executable {
            fbuild_core::platform::fs::set_executable(&dest)
                .map_err(|e| FbuildError::PackageError(format!("chmod {}: {e}", dest.display())))?;
        } else {
            // `std::fs::write` truncates an existing inode without touching its
            // mode, so a destination left executable by a previous restore keeps
            // its `+x` bit unless we clear it here (FastLED/fbuild#2333).
            fbuild_core::platform::fs::clear_executable(&dest)
                .map_err(|e| FbuildError::PackageError(format!("chmod {}: {e}", dest.display())))?;
        }
    }
    Ok(manifest)
}

#[cfg(test)]
#[path = "cache_archive_tests.rs"]
mod tests;
