//! Decoupled include-path & macro-overlay scoping for ESP32 core and bundled
//! framework libraries (FastLED/fbuild#2734, #2735).
//!
//! Previously `build.rs` passed the full sketch `compile_includes` (including
//! `lib_deps`, `lib/`, non-shadowing project `src/`, and every LDF-selected
//! framework library) into `Esp32Compiler` for core compilation and into
//! `fw_compiler` for bundled framework libraries. Adding `#include <Wire.h>`
//! or a `lib_dep` therefore mutated `Esp32Compiler::artifact_cache_signature()`
//! and busted all 165 `FrameworkCoreCache` objects and unrelated framework
//! libraries.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use fbuild_core::path::{NormalizedPath, normalize_for_key};
use fbuild_packages::Toolchain;
use fbuild_packages::library::FrameworkLibrary;
use sha2::{Digest, Sha256};
use walkdir::WalkDir;

use super::super::esp32_compiler::Esp32Compiler;
use super::super::mcu_config::Esp32McuConfig;
use super::helpers::{SdkIncludeFarm, compile_include_dirs};
use crate::flag_overlay::LanguageExtraFlags;

type HeaderNameSet = Arc<HashSet<String>>;

#[derive(Clone)]
struct CachedHeaderSet {
    stat_sig: String,
    owned: HeaderNameSet,
    included: HeaderNameSet,
}

#[derive(Clone)]
struct CachedHeaderTreeDigest {
    stat_sig: String,
    digest: String,
}

static HEADER_SET_CACHE: OnceLock<Mutex<HashMap<NormalizedPath, CachedHeaderSet>>> =
    OnceLock::new();
static HEADER_TREE_DIGEST_CACHE: OnceLock<Mutex<HashMap<NormalizedPath, CachedHeaderTreeDigest>>> =
    OnceLock::new();
static ATOMIC_TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

pub(super) fn is_header_file(path: &Path) -> bool {
    matches!(
        path.extension().and_then(|e| e.to_str()),
        Some("h" | "hh" | "hpp" | "hxx" | "inl" | "ipp" | "inc")
    )
}

fn is_scan_source(path: &Path) -> bool {
    is_header_file(path)
        || matches!(
            path.extension().and_then(|e| e.to_str()),
            Some("c" | "cc" | "cpp" | "cxx" | "s" | "S")
        )
}

pub(super) fn is_within_dir(path: &Path, dir: &Path) -> bool {
    let norm_path = NormalizedPath::new(path);
    let norm_dir = NormalizedPath::new(dir);
    norm_path == norm_dir || norm_path.relative_to(&norm_dir).is_some()
}

pub(super) fn relative_slash(path: &Path, root: &Path) -> String {
    let norm_path = NormalizedPath::new(path);
    let norm_root = NormalizedPath::new(root);
    norm_path
        .relative_to(&norm_root)
        .map(|r| r.display_slash())
        .unwrap_or_else(|| norm_path.display_slash())
}

/// Replace `project_dir` prefix occurrences in a flag or path string with
/// `$PROJECT` at path-component boundaries (case-aware on Windows) so `/tmp/a`
/// never corrupts `/tmp/ab`.
pub(super) fn replace_project_root(project_dir: &Path, text: &str) -> String {
    let mut out = text.to_string();
    let norm_slash = NormalizedPath::new(project_dir)
        .display_slash()
        .trim_end_matches('/')
        .to_string();
    let raw = project_dir
        .to_string_lossy()
        .trim_end_matches(['/', '\\'])
        .to_string();
    let mut candidates = Vec::new();
    if !norm_slash.is_empty() {
        candidates.push(norm_slash);
    }
    if !raw.is_empty() && !candidates.contains(&raw) {
        candidates.push(raw);
    }
    let case_insensitive = fbuild_core::platform::host::is_windows();
    for needle in candidates {
        out = replace_prefix_component_boundary(&out, &needle, "$PROJECT", case_insensitive);
    }
    out
}

fn is_boundary_after(s: &str, end_idx: usize) -> bool {
    match s.as_bytes().get(end_idx) {
        None => true,
        Some(b) => matches!(
            b,
            b'/' | b'\\'
                | b' '
                | b'\t'
                | b'\r'
                | b'\n'
                | b'"'
                | b'\''
                | b':'
                | b';'
                | b','
                | b'='
                | b'\x1f'
                | b'\0'
        ),
    }
}

fn is_boundary_before(s: &str, start_idx: usize) -> bool {
    if start_idx == 0 {
        return true;
    }
    let prev = s.as_bytes()[start_idx - 1];
    matches!(
        prev,
        b'=' | b' '
            | b'\t'
            | b'\r'
            | b'\n'
            | b'"'
            | b'\''
            | b'I'
            | b'L'
            | b','
            | b':'
            | b'\x1f'
            | b'\0'
            | b'm'
    )
}

fn replace_prefix_component_boundary(
    haystack: &str,
    needle: &str,
    replacement: &str,
    case_insensitive: bool,
) -> String {
    if needle.is_empty() || haystack.len() < needle.len() {
        return haystack.to_string();
    }
    let hay_cmp = if case_insensitive {
        haystack.to_ascii_lowercase()
    } else {
        haystack.to_string()
    };
    let needle_cmp = if case_insensitive {
        needle.to_ascii_lowercase()
    } else {
        needle.to_string()
    };
    let mut result = String::with_capacity(haystack.len());
    let mut cursor = 0usize;
    while let Some(rel) = hay_cmp[cursor..].find(&needle_cmp) {
        let start = cursor + rel;
        let end = start + needle_cmp.len();
        if is_boundary_before(haystack, start) && is_boundary_after(haystack, end) {
            result.push_str(&haystack[cursor..start]);
            result.push_str(replacement);
            cursor = end;
        } else {
            result.push_str(&haystack[cursor..start + 1]);
            cursor = start + 1;
        }
    }
    result.push_str(&haystack[cursor..]);
    result
}

/// Atomically deliver `src` into a global cache destination `dst` via a
/// sibling temp file + rename so concurrent builds never observe a torn file.
pub(super) fn atomic_deliver_to_cache(src: &Path, dst: &Path) -> std::io::Result<()> {
    let parent = dst.parent().unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)?;
    let seq = ATOMIC_TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let file_name = dst.file_name().and_then(|n| n.to_str()).unwrap_or("cache");
    let tmp = parent.join(format!(".{file_name}.tmp.{}.{seq}", std::process::id()));
    let _ = std::fs::remove_file(&tmp);
    let copy_res = crate::framework_core_cache::deliver_artifact_file(src, &tmp, false);
    if let Err(err) = copy_res {
        let _ = std::fs::remove_file(&tmp);
        return Err(err);
    }
    if let Err(err) = std::fs::rename(&tmp, dst) {
        let _ = std::fs::remove_file(&tmp);
        if dst.is_file() {
            // Another concurrent builder won the race and published `dst`.
            return Ok(());
        }
        return Err(err);
    }
    Ok(())
}

/// Collect both `#include` relative paths (e.g. `sys/foo.h`) and basenames
/// (`foo.h`) from raw source/header bytes.
pub(super) fn collect_includes_from_bytes(bytes: &[u8], out: &mut HashSet<String>) {
    for line in bytes.split(|&b| b == b'\n') {
        let mut idx = 0usize;
        while idx < line.len() && matches!(line[idx], b' ' | b'\t' | b'\r') {
            idx += 1;
        }
        if line.get(idx) != Some(&b'#') {
            continue;
        }
        idx += 1;
        while idx < line.len() && matches!(line[idx], b' ' | b'\t') {
            idx += 1;
        }
        let rest = &line[idx..];
        let Some(after_inc) = rest.strip_prefix(b"include") else {
            continue;
        };
        let text = String::from_utf8_lossy(after_inc);
        let text = text.trim_start();
        let inner = if let Some(q) = text.strip_prefix('"') {
            q.split('"').next()
        } else if let Some(a) = text.strip_prefix('<') {
            a.split('>').next()
        } else {
            None
        };
        if let Some(inc_path) = inner {
            let clean = normalize_for_key(Path::new(inc_path));
            if !clean.is_empty() {
                out.insert(clean.to_ascii_lowercase());
            }
            if let Some(base) = inc_path.rsplit(['/', '\\']).next() {
                if !base.is_empty() {
                    out.insert(base.to_ascii_lowercase());
                }
            }
        }
    }
}

fn dir_header_sets(root: &Path) -> Option<(HeaderNameSet, HeaderNameSet)> {
    if !root.is_dir() {
        return None;
    }
    let key = NormalizedPath::new(root);
    let mut files: BTreeMap<String, (NormalizedPath, u64, u128)> = BTreeMap::new();
    for entry in WalkDir::new(root).into_iter().flatten() {
        if !entry.file_type().is_file() || !is_scan_source(entry.path()) {
            continue;
        }
        let norm = NormalizedPath::new(entry.path());
        let rel = norm
            .relative_to(&key)
            .map(|r| r.display_slash())
            .unwrap_or_else(|| norm.display_slash());
        let (len, mtime) = entry
            .metadata()
            .ok()
            .map(|meta| {
                let m = meta
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map(|d| d.as_nanos())
                    .unwrap_or(0);
                (meta.len(), m)
            })
            .unwrap_or((0, 0));
        files.insert(rel, (norm, len, mtime));
    }
    let mut stat_hasher = Sha256::new();
    for (rel, (_, len, mtime)) in &files {
        stat_hasher.update(rel.as_bytes());
        stat_hasher.update([0]);
        stat_hasher.update(len.to_le_bytes());
        stat_hasher.update(mtime.to_le_bytes());
    }
    let stat_sig = format!("{:x}", stat_hasher.finalize());
    let cache = HEADER_SET_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(guard) = cache.lock() {
        if let Some(hit) = guard.get(&key) {
            if hit.stat_sig == stat_sig {
                return Some((Arc::clone(&hit.owned), Arc::clone(&hit.included)));
            }
        }
    }

    let mut owned = HashSet::new();
    let mut included = HashSet::new();
    for (rel, (file, _, _)) in &files {
        if is_header_file(file.as_path()) {
            owned.insert(rel.to_ascii_lowercase());
            if let Some(base) = file.as_path().file_name().and_then(|n| n.to_str()) {
                owned.insert(base.to_ascii_lowercase());
            }
        }
        if let Ok(bytes) = std::fs::read(file.as_path()) {
            collect_includes_from_bytes(&bytes, &mut included);
        }
    }
    let entry = CachedHeaderSet {
        stat_sig,
        owned: Arc::new(owned),
        included: Arc::new(included),
    };
    let result = (Arc::clone(&entry.owned), Arc::clone(&entry.included));
    if let Ok(mut guard) = cache.lock() {
        if guard.len() >= 256 {
            guard.clear();
        }
        guard.insert(key, entry);
    }
    Some(result)
}

fn dir_contains_matching_header<P: AsRef<Path>>(
    dir: &Path,
    referenced: &HashSet<String>,
    sdk_include_dirs: &[P],
) -> bool {
    if !dir.is_dir() {
        return false;
    }
    let norm_dir = NormalizedPath::new(dir);
    for entry in WalkDir::new(dir).into_iter().flatten() {
        if !entry.file_type().is_file() || !is_header_file(entry.path()) {
            continue;
        }
        let rel = NormalizedPath::new(entry.path())
            .relative_to(&norm_dir)
            .map(|r| r.display_slash())
            .unwrap_or_default();
        if !rel.is_empty() && referenced.contains(&rel.to_ascii_lowercase()) {
            return true;
        }
        if let Some(base) = entry.path().file_name().and_then(|n| n.to_str()) {
            if referenced.contains(&base.to_ascii_lowercase()) {
                return true;
            }
        }
        // Check whether this project header shadows a transitive SDK header
        // (e.g. `include/freertos/FreeRTOSConfig.h`) via O(1) stat per SDK dir.
        if !rel.is_empty() {
            for sdk_dir in sdk_include_dirs {
                if sdk_dir.as_ref().join(&rel).is_file() {
                    return true;
                }
            }
        }
    }
    false
}

/// Return only those project include directories containing a header that
/// shadows a header owned or `#include`d by `target_roots`, or directly shadows
/// a header under `sdk_include_dirs`.
pub(super) fn project_shadowing_include_dirs<P: AsRef<Path>, Q: AsRef<Path>>(
    project_inc_dirs: &[P],
    target_roots: &[&Path],
    sdk_include_dirs: &[Q],
) -> Vec<NormalizedPath> {
    let mut referenced = HashSet::new();
    for root in target_roots {
        if let Some((owned, included)) = dir_header_sets(root) {
            referenced.extend(owned.iter().cloned());
            referenced.extend(included.iter().cloned());
        }
    }
    project_inc_dirs
        .iter()
        .filter(|dir| dir_contains_matching_header(dir.as_ref(), &referenced, sdk_include_dirs))
        .map(|dir| NormalizedPath::new(dir.as_ref()))
        .collect()
}

/// Build the minimal core compile include list (`core + variant + SDK +
/// toolchain + shadowing-only project dirs`) and macro-filtered core overlay
/// (FastLED/fbuild#2734, #2735).
pub(super) fn prepare_core_scope<P: AsRef<Path>>(
    base_sdk_includes: &[P],
    toolchain_includes: &[P],
    project_includes: &[P],
    sdk_farm: Option<&SdkIncludeFarm>,
    core_dir: &Path,
    variant_dir: &Path,
    user_overlay: &LanguageExtraFlags,
) -> (Vec<NormalizedPath>, LanguageExtraFlags) {
    let mut raw = Vec::with_capacity(base_sdk_includes.len() + toolchain_includes.len() + 4);
    for p in base_sdk_includes {
        raw.push(p.as_ref().to_path_buf());
    }
    for p in toolchain_includes {
        raw.push(p.as_ref().to_path_buf());
    }
    let mut target_roots = vec![core_dir];
    if variant_dir.is_dir() {
        target_roots.push(variant_dir);
    }
    for shadow in project_shadowing_include_dirs(project_includes, &target_roots, base_sdk_includes)
    {
        raw.push(shadow.into_path_buf());
    }
    let farmed = compile_include_dirs(sdk_farm, &raw)
        .into_iter()
        .map(NormalizedPath::new)
        .collect();
    let (filtered_overlay, stripped) =
        crate::macro_scope::filter_overlay_for_roots(user_overlay, &target_roots);
    crate::log_scoped_private_build_flags(&stripped);
    (farmed, filtered_overlay)
}

/// Compute the deterministic minimal include directories for a single bundled
/// framework library `library`: `library`'s own include dirs plus transitive
/// bundled framework libraries whose headers `library` `#include`s — completely
/// independent of what other framework libraries or `lib_deps` the sketch uses
/// (FastLED/fbuild#2735).
pub(super) fn framework_lib_transitive_include_dirs(
    library: &FrameworkLibrary,
    all_framework_libs: &[FrameworkLibrary],
) -> Vec<NormalizedPath> {
    let mut header_owners: HashMap<String, Vec<usize>> = HashMap::new();
    let mut lib_includes: Vec<HeaderNameSet> = Vec::with_capacity(all_framework_libs.len());
    for (idx, fw_lib) in all_framework_libs.iter().enumerate() {
        if let Some((owned, included)) = dir_header_sets(&fw_lib.dir) {
            for hdr in owned.iter() {
                header_owners.entry(hdr.clone()).or_default().push(idx);
            }
            lib_includes.push(included);
        } else {
            lib_includes.push(Arc::new(HashSet::new()));
        }
    }

    let mut visited: HashSet<usize> = HashSet::new();
    let mut queue: VecDeque<usize> = VecDeque::new();
    if let Some(start_idx) = all_framework_libs
        .iter()
        .position(|candidate| candidate.name.eq_ignore_ascii_case(&library.name))
    {
        visited.insert(start_idx);
        queue.push_back(start_idx);
    }
    while let Some(cur) = queue.pop_front() {
        for inc in lib_includes[cur].iter() {
            if let Some(owners) = header_owners.get(inc) {
                for &owner in owners {
                    if visited.insert(owner) {
                        queue.push_back(owner);
                    }
                }
            }
        }
    }

    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for inc in &library.include_dirs {
        let norm = NormalizedPath::new(inc);
        if seen.insert(norm.clone()) {
            out.push(norm);
        }
    }
    let mut dep_indices: Vec<usize> = visited.into_iter().collect();
    dep_indices.sort_unstable();
    for idx in dep_indices {
        for inc in &all_framework_libs[idx].include_dirs {
            let norm = NormalizedPath::new(inc);
            if seen.insert(norm.clone()) {
                out.push(norm);
            }
        }
    }
    out
}

/// Construct the `(core_compiler, sketch_compiler)` pair with the common
/// orchestrator policy flags.
#[allow(clippy::too_many_arguments)]
pub(super) fn build_esp32_compiler_pair<P: AsRef<Path>, Q: AsRef<Path>>(
    toolchain: &fbuild_packages::toolchain::Esp32Toolchain,
    mcu_config: &Esp32McuConfig,
    f_cpu: &str,
    defines: HashMap<String, String>,
    core_includes: &[P],
    sketch_includes: &[Q],
    profile: fbuild_core::BuildProfile,
    verbose: bool,
    build_dir: &Path,
    build_unflags: &[String],
    eh_frame_policy: crate::eh_frame_policy::EhFramePolicy,
) -> (Esp32Compiler, Esp32Compiler) {
    let make = |incs, defs: HashMap<String, String>| {
        Esp32Compiler::with_temp_dir(
            toolchain.get_gcc_path(),
            toolchain.get_gxx_path(),
            mcu_config.clone(),
            f_cpu,
            defs,
            incs,
            profile,
            verbose,
            build_dir.join("tmp"),
        )
        .with_build_unflags(build_unflags.to_vec())
        .with_eh_frame_policy(eh_frame_policy)
    };
    let core = make(
        core_includes
            .iter()
            .map(|p| p.as_ref().to_path_buf())
            .collect(),
        defines.clone(),
    );
    let sketch = make(
        sketch_includes
            .iter()
            .map(|p| p.as_ref().to_path_buf())
            .collect(),
        defines,
    );
    (core, sketch)
}

/// Memoized content digest of all header files under a project-local include
/// directory so global PCH and library archive signatures cannot collide
/// across projects with different local library headers.
pub(super) fn header_tree_digest(root: &Path) -> String {
    if !root.is_dir() {
        return String::new();
    }
    let key = NormalizedPath::new(root);
    let mut entries: BTreeMap<String, (NormalizedPath, u64, u128)> = BTreeMap::new();
    for entry in WalkDir::new(root).into_iter().flatten() {
        if !entry.file_type().is_file() || !is_header_file(entry.path()) {
            continue;
        }
        let norm = NormalizedPath::new(entry.path());
        let rel = norm
            .relative_to(&key)
            .map(|r| r.display_slash())
            .unwrap_or_else(|| norm.display_slash());
        let (len, mtime) = entry
            .metadata()
            .ok()
            .map(|meta| {
                let m = meta
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map(|d| d.as_nanos())
                    .unwrap_or(0);
                (meta.len(), m)
            })
            .unwrap_or((0, 0));
        entries.insert(rel, (norm, len, mtime));
    }
    if entries.is_empty() {
        return String::new();
    }
    let mut stat_hasher = Sha256::new();
    for (rel, (_, len, mtime)) in &entries {
        stat_hasher.update(rel.as_bytes());
        stat_hasher.update([0]);
        stat_hasher.update(len.to_le_bytes());
        stat_hasher.update(mtime.to_le_bytes());
    }
    let stat_sig = format!("{:x}", stat_hasher.finalize());
    let cache = HEADER_TREE_DIGEST_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(guard) = cache.lock() {
        if let Some(hit) = guard.get(&key) {
            if hit.stat_sig == stat_sig {
                return hit.digest.clone();
            }
        }
    }
    let mut hasher = Sha256::new();
    for (rel, (path, _, _)) in entries {
        hasher.update(rel.as_bytes());
        hasher.update([0]);
        if let Ok(bytes) = std::fs::read(path.as_path()) {
            hasher.update(bytes);
        }
        hasher.update([0xff]);
    }
    let digest = format!("{:x}", hasher.finalize());
    if let Ok(mut guard) = cache.lock() {
        if guard.len() >= 256 {
            guard.clear();
        }
        guard.insert(
            key,
            CachedHeaderTreeDigest {
                stat_sig,
                digest: digest.clone(),
            },
        );
    }
    digest
}

/// Content digest of only those headers inside `src_dir` (recursively) whose
/// relative path or basename shadows a header owned or `#include`d by
/// `target_roots`.
pub(super) fn shadowing_header_digest(src_dir: &Path, target_roots: &[&Path]) -> String {
    if !src_dir.is_dir() {
        return String::new();
    }
    let mut referenced = HashSet::new();
    for root in target_roots {
        if let Some((owned, included)) = dir_header_sets(root) {
            referenced.extend(owned.iter().cloned());
            referenced.extend(included.iter().cloned());
        }
    }
    if referenced.is_empty() {
        return String::new();
    }
    let norm_src = NormalizedPath::new(src_dir);
    let mut entries: BTreeMap<String, NormalizedPath> = BTreeMap::new();
    for entry in WalkDir::new(src_dir).into_iter().flatten() {
        if !entry.file_type().is_file() || !is_header_file(entry.path()) {
            continue;
        }
        let norm = NormalizedPath::new(entry.path());
        let rel = norm
            .relative_to(&norm_src)
            .map(|r| r.display_slash())
            .unwrap_or_else(|| norm.display_slash());
        let base_match = entry
            .path()
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|b| referenced.contains(&b.to_ascii_lowercase()));
        if base_match || referenced.contains(&rel.to_ascii_lowercase()) {
            entries.insert(rel, norm);
        }
    }
    if entries.is_empty() {
        return String::new();
    }
    let mut hasher = Sha256::new();
    for (rel, path) in entries {
        hasher.update(rel.as_bytes());
        hasher.update([0]);
        if let Ok(bytes) = std::fs::read(path.as_path()) {
            hasher.update(bytes);
        }
        hasher.update([0xff]);
    }
    format!("{:x}", hasher.finalize())
}

/// Compute scoped include directories for a project-local `lib/` library so
/// adding an unrelated bundled framework library (e.g. `#include <Wire.h>`) to
/// the sketch never mutates `lib/FastLED`'s include list or busts its archive
/// cache (FastLED/fbuild#2735, #2739).
pub(super) fn scoped_local_lib_includes<P: AsRef<Path>, Q: AsRef<Path>>(
    library: &FrameworkLibrary,
    core_compile_includes: &[P],
    all_framework_libs: &[FrameworkLibrary],
    all_local_libs: &[FrameworkLibrary],
    extra_include_dirs: &[Q],
    src_dir: &Path,
) -> Vec<NormalizedPath> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let mut push = |p: &Path| {
        let norm = NormalizedPath::new(p);
        if seen.insert(norm.clone()) {
            out.push(norm);
        }
    };

    for inc in core_compile_includes {
        push(inc.as_ref());
    }
    for inc in &library.include_dirs {
        push(inc);
    }
    for other in all_local_libs {
        for inc in &other.include_dirs {
            push(inc);
        }
    }
    let norm_src = NormalizedPath::new(src_dir);
    for inc in extra_include_dirs {
        let p = inc.as_ref();
        if NormalizedPath::new(p) != norm_src {
            push(p);
        }
    }
    // Include `src_dir` only if a header inside `src_dir` shadows a header
    // owned or `#include`d by this library.
    if !shadowing_header_digest(src_dir, &[library.dir.as_path()]).is_empty() {
        push(src_dir);
    }

    // Add only bundled framework libraries transitively `#include`d by `library`
    // (independent of what other framework libraries the sketch selected).
    if let Some((_, lib_included)) = dir_header_sets(&library.dir) {
        for fw_lib in all_framework_libs {
            if let Some((owned, _)) = dir_header_sets(&fw_lib.dir) {
                if owned.iter().any(|h| lib_included.contains(h)) {
                    for inc in framework_lib_transitive_include_dirs(fw_lib, all_framework_libs) {
                        push(inc.as_path());
                    }
                }
            }
        }
    }
    out
}

/// Assemble the roots whose referenced identifiers determine which `-D` flags
/// affect the Sketch PCH or a local library, including `core`, `variant`,
/// bundled framework libraries, local `lib/` libraries, external `lib_deps`
/// dirs, and project `include/` dirs (excluding private `src_dir`)
/// (FastLED/fbuild#2734, #2738).
pub(super) fn collect_header_macro_roots<'a, P: AsRef<Path>>(
    core_dir: &'a Path,
    builtin_libs_dir: &'a Path,
    variant_dir: &'a Path,
    local_libraries: &'a [fbuild_packages::library::FrameworkLibrary],
    extra_include_dirs: &'a [P],
    src_dir: &'a Path,
) -> Vec<&'a Path> {
    let norm_src = NormalizedPath::new(src_dir);
    let mut roots: Vec<&'a Path> = Vec::new();
    let mut push_unique = |p: &'a Path| {
        if p.is_dir() && !roots.contains(&p) {
            roots.push(p);
        }
    };
    push_unique(core_dir);
    push_unique(builtin_libs_dir);
    push_unique(variant_dir);
    for lib in local_libraries {
        push_unique(lib.dir.as_path());
    }
    for dir in extra_include_dirs {
        let p = dir.as_ref();
        if NormalizedPath::new(p) != norm_src {
            push_unique(p);
        }
    }
    roots
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn private_sketch_header_does_not_leak_into_core_includes_but_shadow_does() {
        let tmp = tempfile::tempdir().unwrap();
        let core = tmp.path().join("core");
        let sdk = tmp.path().join("sdk");
        let proj_src = tmp.path().join("src");
        let proj_inc = tmp.path().join("include");
        std::fs::create_dir_all(&core).unwrap();
        std::fs::create_dir_all(sdk.join("freertos")).unwrap();
        std::fs::create_dir_all(&proj_src).unwrap();
        std::fs::create_dir_all(&proj_inc).unwrap();
        std::fs::write(core.join("Arduino.h"), "#include <esp_system.h>\n").unwrap();
        std::fs::write(sdk.join("freertos/FreeRTOSConfig.h"), "// sdk\n").unwrap();
        std::fs::write(proj_src.join("sea_shell_water.h"), "int x;\n").unwrap();

        let shadows = project_shadowing_include_dirs(
            &[proj_src.as_path(), proj_inc.as_path()],
            &[core.as_path()],
            &[sdk.as_path()],
        );
        assert!(
            shadows.is_empty(),
            "private sketch header must not pull src/ into core includes: {shadows:?}"
        );

        // Subdirectory SDK shadow (e.g. include/freertos/FreeRTOSConfig.h) must be caught.
        std::fs::create_dir_all(proj_inc.join("freertos")).unwrap();
        std::fs::write(proj_inc.join("freertos/FreeRTOSConfig.h"), "// override\n").unwrap();
        let shadows = project_shadowing_include_dirs(
            &[proj_src.as_path(), proj_inc.as_path()],
            &[core.as_path()],
            &[sdk.as_path()],
        );
        assert_eq!(shadows, vec![NormalizedPath::new(&proj_inc)]);
    }

    #[test]
    fn replace_project_root_respects_component_boundaries() {
        let proj = Path::new("/tmp/a");
        assert_eq!(replace_project_root(proj, "-I/tmp/a/src"), "-I$PROJECT/src");
        assert_eq!(
            replace_project_root(proj, "-ffile-prefix-map=/tmp/a=."),
            "-ffile-prefix-map=$PROJECT=."
        );
        assert_eq!(
            replace_project_root(
                proj,
                "i\x1f/tmp/a/include\x1fc\x1f-fdebug-prefix-map=/tmp/a=."
            ),
            "i\x1f$PROJECT/include\x1fc\x1f-fdebug-prefix-map=$PROJECT=."
        );
        assert_eq!(
            replace_project_root(proj, "-I/tmp/ab/src"),
            "-I/tmp/ab/src",
            "must not corrupt sibling prefix /tmp/ab"
        );
    }

    #[test]
    fn framework_lib_includes_are_invariant_to_unrelated_libraries() {
        let tmp = tempfile::tempdir().unwrap();
        let wifi_dir = tmp.path().join("WiFi");
        let net_dir = tmp.path().join("Network");
        let wire_dir = tmp.path().join("Wire");
        for d in [&wifi_dir, &net_dir, &wire_dir] {
            std::fs::create_dir_all(d.join("src")).unwrap();
        }
        std::fs::write(wifi_dir.join("src/WiFi.h"), "#include <Network.h>\n").unwrap();
        std::fs::write(net_dir.join("src/Network.h"), "struct Net {};\n").unwrap();
        std::fs::write(wire_dir.join("src/Wire.h"), "struct TwoWire {};\n").unwrap();

        let make = |name: &str, dir: &Path| FrameworkLibrary {
            name: name.to_string(),
            dir: dir.to_path_buf(),
            include_dirs: vec![dir.join("src")],
            source_files: Vec::new(),
        };
        let wifi = make("WiFi", &wifi_dir);
        let net = make("Network", &net_dir);
        let wire = make("Wire", &wire_dir);

        let without_wire =
            framework_lib_transitive_include_dirs(&wifi, &[wifi.clone(), net.clone()]);
        let with_wire = framework_lib_transitive_include_dirs(&wifi.clone(), &[wifi, net, wire]);
        assert_eq!(without_wire, with_wire);
        assert!(without_wire.contains(&NormalizedPath::new(wifi_dir.join("src"))));
        assert!(without_wire.contains(&NormalizedPath::new(net_dir.join("src"))));
        assert!(!without_wire.contains(&NormalizedPath::new(wire_dir.join("src"))));
    }
}
