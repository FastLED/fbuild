//! Global content-addressed `.a` archive cache for compiled external and local
//! libraries (e.g. 45-file `libFastLED.a`), shared across projects and
//! worktrees (FastLED/fbuild#2739).
//!
//! Hydrates cached archives into `<build_dir>/lib/<name>/lib<name>.a` via
//! reflink/hardlink (with copy fallback) so a fresh project or worktree using
//! the same library + compiler + flags skips every TU compile and `ar rcs`.
//!
//! Soundness invariants:
//! - Content-hashes every source, header, and manifest inside `lib_dir`.
//! - Content-hashes every project-local include dir (e.g. `include/`, sibling
//!   `lib/*`, `build_dir/libs/*`), plus any header in `src_dir` that shadows a
//!   header owned or `#include`d by `lib_dir`.
//! - Hashes compiler & archiver binary identity (`path`, `len`, `mtime`).
//! - Persists the library's `-MMD` `.d` depfile prerequisites alongside the
//!   cached archive and verifies on hydrate that every external header (core,
//!   variant, SDK, toolchain) still exists and is no newer than the cached `.a`.
//! - Stages writes to a sibling temp file + atomic rename so concurrent builds
//!   never observe a torn archive.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::Path;
use std::sync::{Mutex, OnceLock};

use fbuild_core::path::NormalizedPath;
use sha2::{Digest, Sha256};
use walkdir::WalkDir;

use super::include_scope::{
    atomic_deliver_to_cache, header_tree_digest, is_header_file, is_within_dir, relative_slash,
    replace_project_root, shadowing_header_digest,
};

const LIB_ARCHIVE_CACHE_VERSION: &str = "fbuild-lib-archive-v2";
const MAX_CACHED_ARCHIVES: usize = 64;

#[derive(Clone)]
struct CachedLibTreeDigest {
    stat_sig: String,
    digest: String,
}

static LIB_TREE_DIGEST_CACHE: OnceLock<Mutex<HashMap<NormalizedPath, CachedLibTreeDigest>>> =
    OnceLock::new();

/// Borrowed descriptor of a library's full compile identity for global `.a`
/// caching (grouped to keep signatures compact and uniform).
pub(super) struct LibArchiveInputs<'a, S: AsRef<Path>, I: AsRef<Path>> {
    pub project_dir: &'a Path,
    pub src_dir: &'a Path,
    pub lib_name: &'a str,
    pub lib_dir: &'a Path,
    pub source_files: &'a [S],
    pub include_dirs: &'a [I],
    pub gcc_path: &'a Path,
    pub gxx_path: &'a Path,
    pub ar_path: &'a Path,
    pub c_flags: &'a [String],
    pub cpp_flags: &'a [String],
}

fn is_lib_input_file(path: &Path) -> bool {
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    if matches!(name, "library.json" | "library.properties") {
        return true;
    }
    is_header_file(path)
        || matches!(
            path.extension().and_then(|e| e.to_str()),
            Some("c" | "cc" | "cpp" | "cxx" | "s" | "S")
        )
}

fn should_skip_dir(name: &str) -> bool {
    matches!(
        name,
        ".git"
            | ".pio"
            | ".build"
            | "build"
            | "target"
            | "node_modules"
            | "examples"
            | "tests"
            | "test"
            | "docs"
            | fbuild_paths::FBUILD_DIR_NAME
    )
}

fn lib_tree_digest(lib_dir: &Path) -> Option<CachedLibTreeDigest> {
    if !lib_dir.is_dir() {
        return None;
    }
    let key = NormalizedPath::new(lib_dir);
    let mut files: BTreeMap<String, (NormalizedPath, u64, u128)> = BTreeMap::new();
    for entry in WalkDir::new(lib_dir)
        .follow_links(true)
        .into_iter()
        .filter_entry(|e| {
            !e.file_type().is_dir()
                || e.path() == lib_dir
                || !e.file_name().to_str().is_some_and(should_skip_dir)
        })
        .flatten()
    {
        if !entry.file_type().is_file() || !is_lib_input_file(entry.path()) {
            continue;
        }
        let norm = NormalizedPath::new(entry.path());
        let rel = relative_slash(entry.path(), lib_dir);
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
    if files.is_empty() {
        return None;
    }
    let mut stat_hasher = Sha256::new();
    for (rel, (_, len, mtime)) in &files {
        stat_hasher.update(rel.as_bytes());
        stat_hasher.update([0]);
        stat_hasher.update(len.to_le_bytes());
        stat_hasher.update(mtime.to_le_bytes());
    }
    let stat_sig = format!("{:x}", stat_hasher.finalize());
    let cache = LIB_TREE_DIGEST_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(guard) = cache.lock() {
        if let Some(hit) = guard.get(&key) {
            if hit.stat_sig == stat_sig {
                return Some(hit.clone());
            }
        }
    }

    let mut hasher = Sha256::new();
    for (rel, (file, _, _)) in &files {
        hasher.update(rel.as_bytes());
        hasher.update([0]);
        let Ok(bytes) = std::fs::read(file.as_path()) else {
            return None;
        };
        hasher.update(&bytes);
        hasher.update([0xff]);
    }
    let computed = CachedLibTreeDigest {
        stat_sig,
        digest: format!("{:x}", hasher.finalize()),
    };
    if let Ok(mut guard) = cache.lock() {
        if guard.len() >= 128 {
            guard.clear();
        }
        guard.insert(key, computed.clone());
    }
    Some(computed)
}

fn hash_tool_identity(hasher: &mut Sha256, tool_path: &Path) {
    hasher.update(NormalizedPath::new(tool_path).display_slash().as_bytes());
    hasher.update([0]);
    if let Ok(meta) = std::fs::metadata(tool_path) {
        hasher.update(meta.len().to_le_bytes());
        if let Ok(mtime) = meta.modified() {
            if let Ok(dur) = mtime.duration_since(std::time::UNIX_EPOCH) {
                hasher.update(dur.as_nanos().to_le_bytes());
            }
        }
    }
    hasher.update([0]);
}

pub(super) fn archive_cache_key<S: AsRef<Path>, I: AsRef<Path>>(
    inputs: &LibArchiveInputs<'_, S, I>,
) -> Option<String> {
    let tree = lib_tree_digest(inputs.lib_dir)?;
    let mut hasher = Sha256::new();
    hasher.update(LIB_ARCHIVE_CACHE_VERSION.as_bytes());
    hasher.update([0]);
    hasher.update(env!("CARGO_PKG_VERSION").as_bytes());
    hasher.update([0]);
    hasher.update(inputs.lib_name.to_ascii_lowercase().as_bytes());
    hasher.update([0]);
    hash_tool_identity(&mut hasher, inputs.gcc_path);
    hash_tool_identity(&mut hasher, inputs.gxx_path);
    hash_tool_identity(&mut hasher, inputs.ar_path);

    for flag in inputs.c_flags {
        hasher.update(replace_project_root(inputs.project_dir, flag).as_bytes());
        hasher.update([0]);
    }
    hasher.update([0xfe]);
    for flag in inputs.cpp_flags {
        hasher.update(replace_project_root(inputs.project_dir, flag).as_bytes());
        hasher.update([0]);
    }
    hasher.update([0xfe]);

    // Hash normalized include dirs AND content digests of every project-local
    // include directory (e.g. `include/`, sibling `lib/*`, `build_dir/libs/*`)
    // except non-shadowing private sketch headers in `src_dir`.
    let norm_src = NormalizedPath::new(inputs.src_dir);
    let norm_lib = NormalizedPath::new(inputs.lib_dir);
    let mut seen_proj_inc: HashSet<NormalizedPath> = HashSet::new();
    for inc in inputs.include_dirs {
        let inc_path = inc.as_ref();
        let s = NormalizedPath::new(inc_path).display_slash();
        hasher.update(replace_project_root(inputs.project_dir, &s).as_bytes());
        hasher.update([0]);

        let norm_inc = NormalizedPath::new(inc_path);
        if is_within_dir(inc_path, inputs.project_dir)
            && !is_within_dir(inc_path, norm_lib.as_path())
            && seen_proj_inc.insert(norm_inc.clone())
        {
            let digest = if norm_inc == norm_src {
                shadowing_header_digest(inputs.src_dir, &[inputs.lib_dir])
            } else {
                header_tree_digest(inc_path)
            };
            if !digest.is_empty() {
                hasher.update(b"proj-inc:");
                hasher.update(digest.as_bytes());
                hasher.update([0]);
            }
        }
    }
    hasher.update([0xfe]);

    // Also hash any shadowing header in `src_dir` even if `src_dir` was not
    // explicitly listed in `include_dirs`, plus any `include/` header matching
    // `lib_dir`'s owned/`#include`d headers.
    let src_shadow = shadowing_header_digest(inputs.src_dir, &[inputs.lib_dir]);
    if !src_shadow.is_empty() {
        hasher.update(b"src-shadow:");
        hasher.update(src_shadow.as_bytes());
        hasher.update([0]);
    }
    let proj_inc_dir = inputs.project_dir.join("include");
    let norm_proj_inc = NormalizedPath::new(&proj_inc_dir);
    if proj_inc_dir.is_dir() && !seen_proj_inc.contains(&norm_proj_inc) {
        let inc_digest = header_tree_digest(&proj_inc_dir);
        if !inc_digest.is_empty() {
            hasher.update(b"default-inc:");
            hasher.update(inc_digest.as_bytes());
            hasher.update([0]);
        }
    }

    let mut rel_sources: Vec<String> = inputs
        .source_files
        .iter()
        .map(|s| relative_slash(s.as_ref(), inputs.lib_dir))
        .collect();
    rel_sources.sort();
    for s in rel_sources {
        hasher.update(s.as_bytes());
        hasher.update([0]);
    }
    hasher.update(tree.digest.as_bytes());
    hasher.update([0xff]);
    Some(format!("{:x}", hasher.finalize()))
}

fn cache_entry_paths(
    cache_root: &Path,
    key: &str,
    lib_name: &str,
) -> (NormalizedPath, NormalizedPath) {
    let dir = cache_root.join(key);
    let lower = lib_name.to_lowercase();
    (
        NormalizedPath::new(dir.join(format!("lib{lower}.a"))),
        NormalizedPath::new(dir.join(format!("lib{lower}.deps"))),
    )
}

fn collect_lib_depfile_prereqs(lib_build_dir: &Path, project_dir: &Path) -> Vec<String> {
    let mut prereqs = BTreeSet::new();
    if !lib_build_dir.is_dir() {
        return Vec::new();
    }
    for entry in WalkDir::new(lib_build_dir).into_iter().flatten() {
        if !entry.file_type().is_file()
            || entry.path().extension().and_then(|e| e.to_str()) != Some("d")
        {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(entry.path()) else {
            continue;
        };
        for dep in fbuild_core::depfile::parse_dependencies(&text) {
            prereqs.insert(replace_project_root(project_dir, &dep));
        }
    }
    prereqs.into_iter().collect()
}

fn cached_deps_are_fresh(deps_file: &Path, cached_archive: &Path, project_dir: &Path) -> bool {
    let Ok(archive_mtime) = std::fs::metadata(cached_archive).and_then(|m| m.modified()) else {
        return false;
    };
    let Ok(raw) = std::fs::read_to_string(deps_file) else {
        return false;
    };
    let proj_slash = NormalizedPath::new(project_dir).display_slash();
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let expanded = trimmed.replace("$PROJECT", &proj_slash);
        let raw_path = Path::new(&expanded);
        let resolved = if raw_path.is_absolute() {
            NormalizedPath::new(raw_path)
        } else {
            NormalizedPath::new(project_dir.join(raw_path))
        };
        let Ok(meta) = std::fs::metadata(resolved.as_path()) else {
            return false;
        };
        // Project-local headers are content-hashed into the cache key; external
        // headers (core, variant, SDK, toolchain) must not be newer than the `.a`.
        if !is_within_dir(resolved.as_path(), project_dir) {
            let Ok(mtime) = meta.modified() else {
                return false;
            };
            if mtime > archive_mtime {
                return false;
            }
        }
    }
    true
}

pub(super) fn try_hydrate_library<S: AsRef<Path>, I: AsRef<Path>>(
    inputs: &LibArchiveInputs<'_, S, I>,
    lib_build_dir: &Path,
) -> Option<NormalizedPath> {
    let cache_root = fbuild_packages::Cache::new(inputs.project_dir).library_archives_dir();
    try_hydrate_library_in(&cache_root, inputs, lib_build_dir)
}

pub(super) fn try_hydrate_library_in<S: AsRef<Path>, I: AsRef<Path>>(
    cache_root: &Path,
    inputs: &LibArchiveInputs<'_, S, I>,
    lib_build_dir: &Path,
) -> Option<NormalizedPath> {
    let key = archive_cache_key(inputs)?;
    let (cached_archive, cached_deps) = cache_entry_paths(cache_root, &key, inputs.lib_name);
    if !cached_archive.as_path().is_file() || !cached_deps.as_path().is_file() {
        return None;
    }
    if !cached_deps_are_fresh(
        cached_deps.as_path(),
        cached_archive.as_path(),
        inputs.project_dir,
    ) {
        return None;
    }
    std::fs::create_dir_all(lib_build_dir).ok()?;
    let dest = lib_build_dir.join(format!("lib{}.a", inputs.lib_name.to_lowercase()));
    let _ = std::fs::remove_file(&dest);
    crate::framework_core_cache::deliver_artifact_file(cached_archive.as_path(), &dest, true)
        .ok()?;
    tracing::info!(
        "library archive cache hit '{}' (key={}): {}",
        inputs.lib_name,
        &key[..12.min(key.len())],
        dest.display()
    );
    Some(NormalizedPath::new(dest))
}

pub(super) fn store_library<S: AsRef<Path>, I: AsRef<Path>>(
    inputs: &LibArchiveInputs<'_, S, I>,
    lib_build_dir: &Path,
    archive_path: &Path,
) {
    let cache_root = fbuild_packages::Cache::new(inputs.project_dir).library_archives_dir();
    store_library_in(&cache_root, inputs, lib_build_dir, archive_path);
}

pub(super) fn store_library_in<S: AsRef<Path>, I: AsRef<Path>>(
    cache_root: &Path,
    inputs: &LibArchiveInputs<'_, S, I>,
    lib_build_dir: &Path,
    archive_path: &Path,
) {
    if !archive_path.is_file() {
        return;
    }
    let Some(key) = archive_cache_key(inputs) else {
        return;
    };
    let (dest_archive, dest_deps) = cache_entry_paths(cache_root, &key, inputs.lib_name);
    if dest_archive.as_path().is_file() && dest_deps.as_path().is_file() {
        return;
    }
    let Some(parent) = dest_archive.as_path().parent() else {
        return;
    };
    if std::fs::create_dir_all(parent).is_err() {
        return;
    }
    let prereqs = collect_lib_depfile_prereqs(lib_build_dir, inputs.project_dir);
    let deps_content = prereqs.join("\n");
    if atomic_deliver_to_cache(archive_path, dest_archive.as_path()).is_ok()
        && fbuild_core::fs::write_atomic_sync(dest_deps.as_path(), deps_content.as_bytes()).is_ok()
    {
        tracing::info!(
            "library archive cache stored '{}' (key={}): {}",
            inputs.lib_name,
            &key[..12.min(key.len())],
            dest_archive.as_path().display()
        );
        prune_archive_cache(cache_root, MAX_CACHED_ARCHIVES);
    }
}

fn prune_archive_cache(root: &Path, max_entries: usize) {
    let Ok(read_dir) = std::fs::read_dir(root) else {
        return;
    };
    let mut dirs: Vec<(u128, NormalizedPath)> = read_dir
        .flatten()
        .filter(|e| e.file_type().map(|t| t.is_dir()).unwrap_or(false))
        .map(|e| {
            let mtime = e
                .metadata()
                .ok()
                .and_then(|m| m.modified().ok())
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            (mtime, NormalizedPath::new(e.path()))
        })
        .collect();
    if dirs.len() <= max_entries {
        return;
    }
    dirs.sort_by_key(|(mtime, _)| *mtime);
    let remove_count = dirs.len() - max_entries;
    for (_, old_dir) in dirs.into_iter().take(remove_count) {
        let _ = std::fs::remove_dir_all(old_dir.as_path());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setup_lib_project(root: &Path, private_header: &str) {
        let lib_src = root.join("lib/FastLED/src");
        let src_dir = root.join("src");
        let inc_dir = root.join("include");
        for d in [&lib_src, &src_dir, &inc_dir] {
            std::fs::create_dir_all(d).unwrap();
        }
        std::fs::write(
            lib_src.join("FastLED.cpp"),
            "#include \"app_cfg.h\"\nint fastled_init() { return 1; }\n",
        )
        .unwrap();
        std::fs::write(inc_dir.join("app_cfg.h"), "#define MODE 1\n").unwrap();
        std::fs::write(src_dir.join(private_header), "int p = 1;\n").unwrap();
    }

    #[test]
    fn hydrates_library_archive_across_projects_and_invalidates_on_source_or_include_edit() {
        let tmp = tempfile::tempdir().unwrap();
        let cache_root = tmp.path().join("lib-archives");
        let (proj_a, proj_b) = (tmp.path().join("proj-a"), tmp.path().join("proj-b"));
        setup_lib_project(&proj_a, "private_a.h");
        setup_lib_project(&proj_b, "private_b.h");

        let (lib_a, lib_b) = (proj_a.join("lib/FastLED"), proj_b.join("lib/FastLED"));
        let (src_a, src_b) = (lib_a.join("src/FastLED.cpp"), lib_b.join("src/FastLED.cpp"));
        let (inc_a, inc_b) = (proj_a.join("include"), proj_b.join("include"));
        let (build_a, build_b) = (
            proj_a.join("build/lib/FastLED"),
            proj_b.join("build/lib/FastLED"),
        );
        std::fs::create_dir_all(&build_a).unwrap();
        let produced_a = build_a.join("libfastled.a");
        std::fs::write(&produced_a, b"compiled-fastled-archive").unwrap();
        std::fs::write(
            build_a.join("FastLED.cpp.d"),
            format!(
                "FastLED.cpp.o: {} {}\n",
                NormalizedPath::new(&src_a).display_slash(),
                NormalizedPath::new(inc_a.join("app_cfg.h")).display_slash()
            ),
        )
        .unwrap();

        let c_flags = vec!["-Os".to_string()];
        let cpp_flags = vec!["-Os".to_string(), "-std=gnu++17".to_string()];
        let (gcc, gxx, ar) = (
            Path::new("/toolchain/gcc"),
            Path::new("/toolchain/g++"),
            Path::new("/toolchain/ar"),
        );
        let (lib_a_src, lib_b_src) = (lib_a.join("src"), lib_b.join("src"));
        let (proj_a_src, proj_b_src) = (proj_a.join("src"), proj_b.join("src"));
        let incs_a = [inc_a.as_path(), lib_a_src.as_path()];
        let incs_b = [inc_b.as_path(), lib_b_src.as_path()];
        let inputs_a = LibArchiveInputs {
            project_dir: &proj_a,
            src_dir: &proj_a_src,
            lib_name: "FastLED",
            lib_dir: &lib_a,
            source_files: std::slice::from_ref(&src_a),
            include_dirs: &incs_a,
            gcc_path: gcc,
            gxx_path: gxx,
            ar_path: ar,
            c_flags: &c_flags,
            cpp_flags: &cpp_flags,
        };
        let inputs_b = LibArchiveInputs {
            project_dir: &proj_b,
            src_dir: &proj_b_src,
            lib_name: "FastLED",
            lib_dir: &lib_b,
            source_files: std::slice::from_ref(&src_b),
            include_dirs: &incs_b,
            gcc_path: gcc,
            gxx_path: gxx,
            ar_path: ar,
            c_flags: &c_flags,
            cpp_flags: &cpp_flags,
        };

        store_library_in(&cache_root, &inputs_a, &build_a, &produced_a);
        let hydrated = try_hydrate_library_in(&cache_root, &inputs_b, &build_b)
            .expect("second project with identical libFastLED + include/app_cfg.h must hit cache");
        assert_eq!(
            std::fs::read(hydrated.as_path()).unwrap(),
            b"compiled-fastled-archive"
        );

        std::fs::write(inc_b.join("app_cfg.h"), "#define MODE 2\n").unwrap();
        assert!(try_hydrate_library_in(&cache_root, &inputs_b, &build_b).is_none());

        std::fs::write(inc_b.join("app_cfg.h"), "#define MODE 1\n").unwrap();
        assert!(try_hydrate_library_in(&cache_root, &inputs_b, &build_b).is_some());
        std::fs::write(
            &src_b,
            "#include \"app_cfg.h\"\nint fastled_init() { return 2; }\n",
        )
        .unwrap();
        assert!(try_hydrate_library_in(&cache_root, &inputs_b, &build_b).is_none());
    }
}
