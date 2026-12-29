//! Cache fingerprints for framework-library resolution.
//!
//! Both selection passes memoize on a SHA-256 of every input that can change
//! the answer. Keeping the fingerprints here, apart from the selection logic,
//! leaves each module readable: [`ldf_selection_cache_key`] covers the active
//! framework selection (FastLED/fbuild#2726) and
//! [`local_lib_selection_cache_key`] the `lib/` library selection.
//!
//! The keys are deliberately conservative — every `#include`, `#define`,
//! `#if*`, `#undef`, defines map, declared dep, include path and library file
//! stat participates — because a stale key silently links the wrong archive.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use fbuild_core::path::NormalizedPath;
use fbuild_packages::library::FrameworkLibrary;
use sha2::{Digest, Sha256};
use walkdir::{DirEntry, WalkDir};

/// Fingerprint every input that can affect active LDF selection while ignoring
/// non-preprocessor edits inside function bodies (`setup()`/`loop()`).
/// Any change to `#include`, `#define`, `#if*`, `#undef`, defines, declared
/// deps, include paths, or library layout invalidates immediately
/// (FastLED/fbuild#2726).
pub(crate) fn ldf_selection_cache_key<P: AsRef<Path>>(
    libraries: &[FrameworkLibrary],
    roots: &[P],
    seeds: &[P],
    extra_source_files: &[P],
    search_paths: &[P],
    defines: &HashMap<String, String>,
    declared: &[String],
) -> String {
    let mut hasher = Sha256::new();
    hasher.update(env!("CARGO_PKG_VERSION").as_bytes());
    hasher.update([0]);

    let mut lib_keys: Vec<_> = libraries
        .iter()
        .map(|l| {
            let mut srcs: Vec<_> = l
                .source_files
                .iter()
                .map(|p| p.to_string_lossy().into_owned())
                .collect();
            srcs.sort();
            let mut incs: Vec<_> = l
                .include_dirs
                .iter()
                .map(|p| p.to_string_lossy().into_owned())
                .collect();
            incs.sort();
            format!(
                "{}|{}|{}|{}",
                l.name,
                l.dir.display(),
                srcs.join(","),
                incs.join(",")
            )
        })
        .collect();
    lib_keys.sort();
    for k in lib_keys {
        hasher.update(k.as_bytes());
        hasher.update([0]);
    }

    let mut decl_sorted: Vec<&str> = declared.iter().map(String::as_str).collect();
    decl_sorted.sort_unstable();
    for d in decl_sorted {
        hasher.update(d.as_bytes());
        hasher.update([0]);
    }

    let mut def_sorted: Vec<(&str, &str)> = defines
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    def_sorted.sort_unstable();
    for (k, v) in def_sorted {
        hasher.update(k.as_bytes());
        hasher.update(b"=");
        hasher.update(v.as_bytes());
        hasher.update([0]);
    }

    for sp in search_paths {
        let sp = sp.as_ref();
        hasher.update(sp.to_string_lossy().as_bytes());
        hasher.update([0]);
    }

    // Hash preprocessor directives of every project source/header under roots
    // plus any seed files, so body-only edits hit the cache in < 1 ms.
    let extra_set: HashSet<&Path> = extra_source_files.iter().map(AsRef::as_ref).collect();
    for file in scan_candidate_files(roots, seeds) {
        let file = file.as_path();
        hasher.update(file.to_string_lossy().as_bytes());
        hasher.update([0]);
        if extra_set.contains(file) {
            // External lib sources don't change during sketch edits; stat them fast.
            if let Ok(meta) = std::fs::metadata(file) {
                hasher.update(meta.len().to_le_bytes());
                if let Ok(mtime) = meta.modified() {
                    if let Ok(dur) = mtime.duration_since(std::time::UNIX_EPOCH) {
                        hasher.update(dur.as_nanos().to_le_bytes());
                    }
                }
            }
            hasher.update([0xff]);
            continue;
        }
        if let Ok(bytes) = std::fs::read(file) {
            hash_preprocessor_directives(&mut hasher, &bytes);
        }
        hasher.update([0xff]);
    }

    format!("{:x}", hasher.finalize())
}

/// Hash active preprocessor directives from raw C/C++ source bytes while
/// tracking `/* ... */` block comments, `//` line comments, string/char
/// literals, and `\` line continuations. Commented-out directives are excluded
/// so toggling comments around `#include`/`#define` invalidates the cache key.
fn hash_preprocessor_directives(hasher: &mut Sha256, bytes: &[u8]) {
    let mut i = 0usize;
    let mut in_block_comment = false;
    let mut at_line_start = true;
    let mut in_directive = false;
    let mut quote: Option<u8> = None;

    while i < bytes.len() {
        let b = bytes[i];
        if in_block_comment {
            if b == b'*' && bytes.get(i + 1) == Some(&b'/') {
                in_block_comment = false;
                i += 2;
            } else {
                i += 1;
            }
            continue;
        }
        if let Some(q) = quote {
            if in_directive {
                hasher.update([b]);
            }
            if b == b'\\' && i + 1 < bytes.len() {
                if in_directive {
                    hasher.update([bytes[i + 1]]);
                }
                i += 2;
                continue;
            }
            if b == q || b == b'\n' {
                quote = None;
                if b == b'\n' {
                    at_line_start = true;
                    in_directive = false;
                }
            }
            i += 1;
            continue;
        }
        if b == b'/' && bytes.get(i + 1) == Some(&b'*') {
            in_block_comment = true;
            i += 2;
            continue;
        }
        if b == b'/' && bytes.get(i + 1) == Some(&b'/') {
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if b == b'\\' {
            let next = bytes.get(i + 1).copied();
            if next == Some(b'\n') {
                i += 2;
                continue;
            }
            if next == Some(b'\r') && bytes.get(i + 2) == Some(&b'\n') {
                i += 3;
                continue;
            }
        }
        if b == b'\n' {
            if in_directive {
                hasher.update(b"\n");
            }
            at_line_start = true;
            in_directive = false;
            i += 1;
            continue;
        }
        if at_line_start {
            if matches!(b, b' ' | b'\t' | b'\r') {
                i += 1;
                continue;
            }
            at_line_start = false;
            if b == b'#' {
                in_directive = true;
                hasher.update(b"#");
                i += 1;
                continue;
            }
        }
        if b == b'"' || b == b'\'' {
            quote = Some(b);
        }
        if in_directive && b != b'\r' {
            hasher.update([b]);
        }
        i += 1;
    }
    if in_directive {
        hasher.update(b"\n");
    }
}

pub(crate) fn should_skip_scan_dir(entry: &DirEntry) -> bool {
    if !entry.file_type().is_dir() {
        return false;
    }
    matches!(
        entry.file_name().to_str(),
        Some(
            ".git"
                | fbuild_paths::FBUILD_DIR_NAME
                | ".pio"
                | ".build"
                | "build"
                | "target"
                | "node_modules"
        )
    )
}

/// Project source and header files under `roots`, plus every seed file.
///
/// These are the only files whose *preprocessor* content the key fingerprints,
/// so a body-only edit (`setup()`/`loop()`) must leave them unchanged
/// (FastLED/fbuild#2726).
fn scan_candidate_files<P: AsRef<Path>>(roots: &[P], seeds: &[P]) -> Vec<NormalizedPath> {
    let mut scan_files: Vec<NormalizedPath> = seeds.iter().map(NormalizedPath::new).collect();
    for root in roots {
        let root = root.as_ref();
        if !root.is_dir() {
            continue;
        }
        for entry in WalkDir::new(root)
            .into_iter()
            .filter_entry(|e| !should_skip_scan_dir(e))
            .flatten()
        {
            if !entry.file_type().is_file() {
                continue;
            }
            let path = entry.path();
            if matches!(
                path.extension().and_then(|e| e.to_str()),
                Some("h" | "hpp" | "hh" | "hxx" | "ino" | "pde" | "c" | "cc" | "cpp" | "cxx")
            ) {
                scan_files.push(NormalizedPath::new(path));
            }
        }
    }
    scan_files.sort();
    scan_files.dedup();
    scan_files
}

pub(crate) fn local_lib_selection_cache_key<P: AsRef<Path>>(
    roots: &[P],
    declared: &[String],
) -> String {
    let mut hasher = Sha256::new();
    hasher.update(env!("CARGO_PKG_VERSION").as_bytes());
    hasher.update([0]);

    let mut decl_sorted: Vec<&str> = declared.iter().map(String::as_str).collect();
    decl_sorted.sort_unstable();
    for d in decl_sorted {
        hasher.update(d.as_bytes());
        hasher.update([0]);
    }

    for root in roots {
        let root = root.as_ref();
        hasher.update(root.to_string_lossy().as_bytes());
        hasher.update([0]);
        if crate::framework_libs::is_library_root(root) {
            if root.is_dir() {
                let mut lib_files = Vec::new();
                for entry in WalkDir::new(root)
                    .into_iter()
                    .filter_entry(|e| !should_skip_scan_dir(e))
                    .flatten()
                {
                    if entry.file_type().is_file() {
                        lib_files.push(entry.path().to_path_buf());
                    }
                }
                lib_files.sort();
                for path in lib_files {
                    hasher.update(path.to_string_lossy().as_bytes());
                    hasher.update([0]);
                    if let Ok(m) = std::fs::metadata(&path) {
                        hasher.update(m.len().to_le_bytes());
                        if let Ok(t) = m.modified() {
                            if let Ok(dur) = t.duration_since(std::time::UNIX_EPOCH) {
                                hasher.update(dur.as_nanos().to_le_bytes());
                            }
                        }
                    }
                    hasher.update([0]);
                }
            }
            continue;
        }
        if !root.is_dir() {
            continue;
        }
        let mut files = Vec::new();
        for entry in WalkDir::new(root)
            .into_iter()
            .filter_entry(|e| !should_skip_scan_dir(e))
            .flatten()
        {
            if !entry.file_type().is_file() {
                continue;
            }
            let p = entry.path();
            if matches!(
                p.extension().and_then(|e| e.to_str()),
                Some("h" | "hpp" | "hh" | "hxx" | "ino" | "pde" | "c" | "cc" | "cpp" | "cxx")
            ) {
                files.push(p.to_path_buf());
            }
        }
        files.sort();
        for file in files {
            hasher.update(file.to_string_lossy().as_bytes());
            hasher.update([0]);
            if let Ok(bytes) = std::fs::read(&file) {
                hash_preprocessor_directives(&mut hasher, &bytes);
            }
            hasher.update([0xff]);
        }
    }

    format!("{:x}", hasher.finalize())
}
