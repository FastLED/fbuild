//! Framework-library resolution shared across platform orchestrators.
//!
//! PlatformIO ships Arduino-style frameworks (Teensyduino, STM32duino, ...)
//! with a `libraries/` directory containing bundled libraries like `SPI` and
//! `Wire`. A sketch that does `#include <SPI.h>` must get the library's
//! include dirs on the compiler's search path and its sources linked in.
//!
//! Implementation delegates to `fbuild-library-select`, which runs a
//! PlatformIO-LDF-style two-pass walk backed by `fbuild-header-scan`. That
//! crate does path-prefix attribution (not basename matching), so libraries
//! with colliding header names no longer trample each other, and unreferenced
//! framework libraries (FNET/Snooze/RadioHead/mbedtls on teensyLC, for
//! example) stay out of the compile set. See FastLED/fbuild#205.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use fbuild_core::path::NormalizedPath;
use fbuild_library_select::cache::{CacheKeyInputs, FileKvStore, resolve_cached};
use fbuild_library_select::{declared_dep_name, resolve as resolve_library_selection};
use fbuild_packages::library::FrameworkLibrary;
use sha2::{Digest, Sha256};
use walkdir::{DirEntry, WalkDir};

/// Resolve framework library source files needed by a project.
pub fn resolve_framework_library_sources(
    libraries: &[FrameworkLibrary],
    project_dir: &Path,
    src_dir: &Path,
) -> fbuild_core::Result<Vec<PathBuf>> {
    let roots = framework_include_scan_roots(project_dir, src_dir);
    let filtered = filter_framework_libs_shadowed_by_project(libraries, &roots);
    resolve_framework_library_sources_from_libraries(&filtered, &roots)
}

/// Resolve framework libraries using active preprocessor branches only.
pub fn resolve_framework_library_sources_active(
    libraries: &[FrameworkLibrary],
    project_dir: &Path,
    src_dir: &Path,
    defines: &HashMap<String, String>,
) -> fbuild_core::Result<Vec<PathBuf>> {
    resolve_framework_library_sources_active_declared(libraries, project_dir, src_dir, defines, &[])
}

/// [`resolve_framework_library_sources_active`] honoring `lib_deps`.
///
/// `declared` are the `platformio.ini` `lib_deps` entries for the env being
/// built. A framework library named there is selected even though the header
/// scan never reaches it — the escape hatch for a dependency the finder
/// cannot infer, which previously had no lever at all on the Teensy/STM32
/// path (FastLED/fbuild#1214).
///
/// Seeds are every translation unit the build compiles — project sources and
/// local-library sources alike (FastLED/fbuild#1337). Headers are still never
/// seeds, which is what preserves #1094's "an inactive local library header
/// must not select a framework library".
pub fn resolve_framework_library_sources_active_declared(
    libraries: &[FrameworkLibrary],
    project_dir: &Path,
    src_dir: &Path,
    defines: &HashMap<String, String>,
    declared: &[String],
) -> fbuild_core::Result<Vec<PathBuf>> {
    Ok(resolve_framework_library_selection_active_declared(
        libraries,
        project_dir,
        src_dir,
        defines,
        declared,
    )?
    .source_files)
}

/// Resolve the selected framework-library records using active branches and
/// explicit declarations.
///
/// Most orchestrators only need the flattened source list. ESP32 also needs
/// the selected include roots and library names so it can retain its one-archive
/// per library layout without compiling every bundled Arduino library.
pub fn resolve_framework_library_selection_active_declared(
    libraries: &[FrameworkLibrary],
    project_dir: &Path,
    src_dir: &Path,
    defines: &HashMap<String, String>,
    declared: &[String],
) -> fbuild_core::Result<fbuild_library_select::Selection> {
    resolve_framework_library_selection_active_declared_with_extra(
        libraries,
        project_dir,
        src_dir,
        defines,
        declared,
        &[],
        &[],
    )
}

/// Active framework selection with additional translation-unit seeds and the
/// compiler's complete include path.
///
/// An external library can include a framework header from one of its own
/// `.cpp` files. The compiler sees that dependency, so the LDF must see it as
/// well or the selected framework archive is omitted from the final link.
/// The complete include path also lets the scanner resolve SDK headers that
/// define capability macros guarding later framework-library includes (for
/// example `soc/soc_caps.h` guarding ESP32's `LittleFS.h`).
pub fn resolve_framework_library_selection_active_declared_with_extra(
    libraries: &[FrameworkLibrary],
    project_dir: &Path,
    src_dir: &Path,
    defines: &HashMap<String, String>,
    declared: &[String],
    extra_source_files: &[PathBuf],
    compiler_include_dirs: &[PathBuf],
) -> fbuild_core::Result<fbuild_library_select::Selection> {
    let roots = framework_include_scan_roots(project_dir, src_dir);
    let filtered = filter_framework_libs_shadowed_by_project(libraries, &roots);
    let mut seeds = collect_project_seeds(&roots, declared)?;
    seeds.extend_from_slice(extra_source_files);
    // Preserve the compiler's observable include order. In particular, ESP32
    // searches core/variant/SDK headers before project headers; reversing that
    // order can make the LDF inspect a shadowing header the compiler never
    // sees and derive the wrong capability set.
    let mut search_paths = Vec::new();
    for include_dir in compiler_include_dirs {
        push_existing_unique(&mut search_paths, include_dir.clone());
    }
    for project_path in project_search_paths(&roots)? {
        push_existing_unique(&mut search_paths, project_path);
    }
    let cache_key = ldf_selection_cache_key(
        &filtered,
        &roots,
        &seeds,
        extra_source_files,
        &search_paths,
        defines,
        declared,
    );
    let cache = LDF_SELECTION_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(guard) = cache.lock() {
        if let Some(hit) = guard.get(&cache_key) {
            tracing::debug!(
                libraries = hit.required_libraries.len(),
                "LDF selection cache hit"
            );
            return Ok(hit.clone());
        }
    }
    let selection = fbuild_library_select::resolve_with_stats_active_declared(
        &seeds,
        &search_paths,
        &filtered,
        defines,
        declared,
    )
    .0;
    if let Ok(mut guard) = cache.lock() {
        if guard.len() >= 64 {
            guard.clear();
        }
        guard.insert(cache_key, selection.clone());
    }
    Ok(selection)
}

static LDF_SELECTION_CACHE: OnceLock<Mutex<HashMap<String, fbuild_library_select::Selection>>> =
    OnceLock::new();

/// Fingerprint every input that can affect active LDF selection while ignoring
/// non-preprocessor edits inside function bodies (`setup()`/`loop()`).
/// Any change to `#include`, `#define`, `#if*`, `#undef`, defines, declared
/// deps, include paths, or library layout invalidates immediately
/// (FastLED/fbuild#2726).
fn ldf_selection_cache_key(
    libraries: &[FrameworkLibrary],
    roots: &[PathBuf],
    seeds: &[PathBuf],
    extra_source_files: &[PathBuf],
    search_paths: &[PathBuf],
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
        hasher.update(sp.to_string_lossy().as_bytes());
        hasher.update([0]);
    }

    // Hash preprocessor directives of every project source/header under roots
    // plus any seed files, so body-only edits hit the cache in < 1 ms.
    let mut scan_files: Vec<PathBuf> = seeds.to_vec();
    for root in roots {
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
            let p = entry.path();
            if matches!(
                p.extension().and_then(|e| e.to_str()),
                Some("h" | "hpp" | "hh" | "hxx" | "ino" | "pde" | "c" | "cc" | "cpp" | "cxx")
            ) {
                scan_files.push(p.to_path_buf());
            }
        }
    }
    let extra_set: HashSet<&Path> = extra_source_files.iter().map(PathBuf::as_path).collect();
    scan_files.sort();
    scan_files.dedup();
    for file in scan_files {
        hasher.update(file.to_string_lossy().as_bytes());
        hasher.update([0]);
        if extra_set.contains(file.as_path()) {
            // External lib sources don't change during sketch edits; stat them fast.
            if let Ok(meta) = std::fs::metadata(&file) {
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
        if let Ok(bytes) = std::fs::read(&file) {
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

fn should_skip_scan_dir(entry: &DirEntry) -> bool {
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

/// Warn when a project sets `lib_ldf_mode`, which fbuild does not implement.
///
/// The resolver is fixed at a `chain`-style scan seeded from project sources.
/// Accepting the key silently lets a project believe `deep` is in effect and
/// spend a debugging session wondering why it changed nothing
/// (FastLED/fbuild#1214). `chain` and `off` are close enough to the actual
/// behavior to pass without noise.
pub fn warn_if_lib_ldf_mode_unsupported(mode: Option<&str>) {
    let Some(mode) = mode.map(str::trim).filter(|m| !m.is_empty()) else {
        return;
    };
    if mode.eq_ignore_ascii_case("chain") || mode.eq_ignore_ascii_case("off") {
        return;
    }
    tracing::warn!(
        lib_ldf_mode = %mode,
        "lib_ldf_mode is not implemented and has no effect; fbuild always \
         resolves libraries with a chain-style scan seeded from project \
         sources. Declare the dependency with `lib_deps` instead."
    );
}

/// Drop framework libraries whose primary header (`<lib_name>.h`) is
/// shadowed by a same-basename header anywhere under the supplied
/// `shadowing_roots`. See FastLED/fbuild#263.
///
/// Why this exists: the LDF resolver's path-prefix attribution can
/// mis-select a framework library when the user's own project also
/// owns that library's headers — even with the project's include
/// roots searched first, a transitive `#include` from the user's
/// header (e.g. `noise.h`) can resolve into the framework's bundled
/// copy if the project doesn't ship the transitive header itself.
/// That pulls the bundled library's `.cpp` files into the build set,
/// producing `multiple definition` link errors for every symbol that
/// exists in both copies.
///
/// The filter is intentionally conservative: it only drops a library
/// when the project itself ships a header matching the library's
/// canonical name. Other libraries are unaffected.
pub fn filter_framework_libs_shadowed_by_project(
    libraries: &[FrameworkLibrary],
    shadowing_roots: &[PathBuf],
) -> Vec<FrameworkLibrary> {
    let project_headers = collect_header_basenames(shadowing_roots);
    libraries
        .iter()
        .filter(|lib| {
            let primary = format!("{}.h", lib.name).to_lowercase();
            if project_headers.contains(&primary) {
                tracing::info!(
                    library = %lib.name,
                    "dropping framework library: shadowed by project header `{}.h` — see #263",
                    lib.name,
                );
                false
            } else {
                true
            }
        })
        .cloned()
        .collect()
}

/// Collect the lowercased basename of every project header that is
/// reachable as a bare `<basename>` include — i.e., a header that sits
/// at an include-root level the compiler would actually consult when
/// resolving `<SPI.h>`-style includes.
///
/// Why this is not a plain recursive walk: nested headers like
/// `lib/FastLED/fl/channels/spi.h` are includeable only as
/// `<fl/channels/spi.h>` (relative to the FastLED library's include
/// root), never as `<spi.h>`. A recursive walk would lowercase that
/// nested basename to `"spi.h"` and incorrectly mark the framework
/// `SPI` library as shadowed, dropping it from the link set and
/// causing `undefined reference to SPIClass::*` failures on Teensy 4.x.
/// See FastLED/fbuild#284.
///
/// Rules per Arduino library include resolution:
/// * For a `lib/` root (PIO library meta-directory), walk the top
///   level of each direct subdirectory plus that subdirectory's `src/`
///   (Arduino 1.5 layout). Headers deeper in the tree are skipped —
///   they can only be included via their full sub-path.
/// * For any other root (sketch dir, project `src/`, project
///   `include/`), walk only the root's top level.
fn collect_header_basenames(roots: &[PathBuf]) -> HashSet<String> {
    let mut out = HashSet::new();
    for root in roots {
        if !root.exists() {
            continue;
        }
        let is_lib_dir = root
            .file_name()
            .and_then(|n| n.to_str())
            .map(|n| n.eq_ignore_ascii_case("lib"))
            .unwrap_or(false);
        if is_lib_dir {
            let Ok(entries) = std::fs::read_dir(root) else {
                continue;
            };
            for entry in entries.flatten() {
                let dir = entry.path();
                if !dir.is_dir() {
                    continue;
                }
                let name = dir
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or_default()
                    .to_lowercase();
                if matches!(
                    name.as_str(),
                    ".git"
                        | ".pio"
                        | fbuild_paths::FBUILD_DIR_NAME
                        | ".zap"
                        | ".build"
                        | "build"
                        | "target"
                ) {
                    continue;
                }
                collect_top_level_headers(&dir, &mut out);
                let src = dir.join("src");
                if src.is_dir() {
                    collect_top_level_headers(&src, &mut out);
                }
            }
        } else {
            collect_top_level_headers(root, &mut out);
        }
    }
    out
}

/// Insert the lowercased basename of every header file located directly
/// inside `dir` (non-recursive).
fn collect_top_level_headers(dir: &Path, out: &mut HashSet<String>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or_default()
            .to_lowercase();
        if matches!(ext.as_str(), "h" | "hh" | "hpp" | "hxx") {
            if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
                out.insert(name.to_lowercase());
            }
        }
    }
}

/// Walk project roots for source seeds, delegate to the LDF-style resolver,
/// and flatten the selection into the orchestrator-expected `Vec<PathBuf>`
/// of compile-set source files.
pub fn resolve_framework_library_sources_from_libraries(
    libraries: &[FrameworkLibrary],
    roots: &[PathBuf],
) -> fbuild_core::Result<Vec<PathBuf>> {
    if libraries.is_empty() {
        return Ok(Vec::new());
    }

    let seeds = collect_project_seeds(roots, &[])?;
    let search_paths = project_search_paths(roots)?;
    let selection = resolve_library_selection(&seeds, &search_paths, libraries);

    for name in &selection.required_libraries {
        if let Some(lib) = libraries.iter().find(|l| &l.name == name) {
            tracing::info!(
                "selected framework library '{}': {} source files",
                lib.name,
                lib.source_files.len()
            );
        }
    }

    Ok(selection.source_files)
}

/// Cached counterpart to [`resolve_framework_library_sources`].
///
/// Routes the same `(libraries, project_dir, src_dir)` resolution through
/// `fbuild_library_select::cache::resolve_cached` using the supplied
/// `FileKvStore`. On a backend failure (open, read, write) we log a warning and
/// fall back to the uncached `resolve(...)` so a degraded cache can never
/// poison a build — same philosophy as the corrupt-entry handling already
/// inside `cache.rs`.
pub fn resolve_framework_library_sources_cached(
    libraries: &[FrameworkLibrary],
    project_dir: &Path,
    src_dir: &Path,
    key_inputs: &CacheKeyInputs<'_>,
    store: &FileKvStore,
) -> fbuild_core::Result<Vec<PathBuf>> {
    let (sources, _hit) = resolve_framework_library_sources_cached_with_hit(
        libraries,
        project_dir,
        src_dir,
        key_inputs,
        store,
    )?;
    Ok(sources)
}

/// Internal helper that returns `(sources, from_cache)` so tests can assert
/// hit/miss without the public API surfacing that bit. The hit flag is
/// `false` whenever the cache backend errored and we fell back to the
/// uncached resolver.
#[expect(clippy::cognitive_complexity, reason = "baseline, zackees/ci.yml#229")]
pub(crate) fn resolve_framework_library_sources_cached_with_hit(
    libraries: &[FrameworkLibrary],
    project_dir: &Path,
    src_dir: &Path,
    key_inputs: &CacheKeyInputs<'_>,
    store: &FileKvStore,
) -> fbuild_core::Result<(Vec<PathBuf>, bool)> {
    let roots = framework_include_scan_roots(project_dir, src_dir);
    if libraries.is_empty() {
        return Ok((Vec::new(), false));
    }

    // Defensive filter: drop framework libraries whose primary header
    // is shadowed by a project-owned header. See #263.
    let filtered = filter_framework_libs_shadowed_by_project(libraries, &roots);
    if filtered.is_empty() {
        return Ok((Vec::new(), false));
    }

    let seeds = collect_project_seeds(&roots, key_inputs.declared_deps)?;
    let search_paths = project_search_paths(&roots)?;

    Ok(
        match resolve_cached(&seeds, &search_paths, &filtered, key_inputs, store) {
            Ok(cached) => {
                for name in &cached.selection.required_libraries {
                    if let Some(lib) = filtered.iter().find(|l| &l.name == name) {
                        tracing::info!(
                            "selected framework library '{}': {} source files",
                            lib.name,
                            lib.source_files.len()
                        );
                    }
                }
                tracing::info!(
                    cache = if cached.from_cache { "hit" } else { "miss" },
                    key = %cached.key.to_hex(),
                    "library-select cache: {}",
                    if cached.from_cache { "hit" } else { "miss" }
                );
                (cached.selection.source_files, cached.from_cache)
            }
            Err(err) => {
                tracing::warn!(
                    error = %err,
                    "library-select cache backend error; falling back to uncached resolve"
                );
                (
                    resolve_framework_library_sources_active(
                        &filtered,
                        project_dir,
                        src_dir,
                        key_inputs.preprocessor_defines,
                    )?,
                    false,
                )
            }
        },
    )
}

/// Process-shared file store for the library-selection cache.
///
/// Opens lazily on first call and caches the handle for the rest of the
/// process. Returns `None` on open failure — callers must skip caching
/// (and route through the uncached resolver) rather than crash.
pub fn library_select_kv_store() -> Option<&'static FileKvStore> {
    static STORE: OnceLock<Option<FileKvStore>> = OnceLock::new();
    STORE
        .get_or_init(|| {
            let dir = library_select_cache_dir();
            match FileKvStore::open(&dir) {
                Ok(store) => {
                    tracing::info!(
                        path = %dir.display(),
                        "library-select cache: opened file store"
                    );
                    Some(store)
                }
                Err(err) => {
                    tracing::warn!(
                        path = %dir.display(),
                        error = %err,
                        "library-select cache: failed to open file store; \
                         resolution will run uncached"
                    );
                    None
                }
            }
        })
        .as_ref()
}

/// Filesystem location of the library-selection file store.
///
/// Routes through `fbuild_paths::get_cache_root()` so the cache obeys the
/// dev/prod isolation contract (`FBUILD_DEV_MODE=1` → `~/.fbuild/dev/cache`)
/// and any `FBUILD_CACHE_DIR` override.
fn library_select_cache_dir() -> PathBuf {
    fbuild_paths::get_cache_root().join("library-selection")
}

/// Project directories to scan for `#include` directives and local headers.
pub fn framework_include_scan_roots(project_dir: &Path, src_dir: &Path) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    push_existing_unique(&mut roots, src_dir.to_path_buf());
    push_existing_unique(&mut roots, project_dir.join("src"));
    push_existing_unique(&mut roots, project_dir.join("include"));
    push_existing_unique(&mut roots, project_dir.join("lib"));
    roots
}

fn push_existing_unique(roots: &mut Vec<PathBuf>, path: PathBuf) {
    if !path.exists() {
        return;
    }
    if !roots.iter().any(|existing| existing == &path) {
        roots.push(path);
    }
}

/// Include search paths for the project and its local Arduino libraries.
///
/// Local libraries live under `lib/<name>/` (or `lib/<name>/src/`), but the
/// `lib/` directory itself cannot resolve `<FastLED.h>`. Add each library's
/// public root while retaining the project roots ahead of framework libraries.
fn project_search_paths(roots: &[PathBuf]) -> fbuild_core::Result<Vec<PathBuf>> {
    let mut paths = roots.to_vec();
    for root in roots {
        if crate::pipeline::is_project_a_library(root) {
            let library =
                fbuild_packages::library::library_info::InstalledLibrary::new(root, "project");
            for include in library.get_include_dirs_filtered()? {
                push_existing_unique(&mut paths, include);
            }
        }
        if !is_library_root(root) {
            continue;
        }
        let Ok(entries) = std::fs::read_dir(root) else {
            continue;
        };
        for entry in entries.flatten() {
            let dir = entry.path();
            if !dir.is_dir() {
                continue;
            }
            push_existing_unique(&mut paths, dir.clone());
            let library =
                fbuild_packages::library::library_info::InstalledLibrary::new(&dir, "search");
            for include in library.get_include_dirs_filtered()? {
                push_existing_unique(&mut paths, include);
            }
        }
    }
    Ok(paths)
}

/// Local `lib/` libraries the project's include graph reaches, plus any named
/// in `lib_deps` (FastLED/fbuild#1410).
///
/// PlatformIO's LDF compiles a `lib/` library only when something includes
/// it. fbuild compiled every one, so a SAMD-only library sitting in `lib/`
/// failed an AVR build whose sketch never included it. The walk starts at the
/// project's translation units and follows library-to-library includes, so a
/// library reached only through another local library is still selected.
///
/// The scan is textual — every `#if` arm — on purpose. The active scan treats
/// a compiler-builtin macro (`__XTENSA__`, `__AVR__`) as defined nowhere, so
/// it would prune a guarded include the compiler does take and drop a library
/// the link needs. Scanning every arm can only over-select, which is the
/// behavior every local library had before this.
pub fn select_local_libraries(
    project_dir: &Path,
    src_dir: &Path,
    declared: &[String],
) -> fbuild_core::Result<Vec<FrameworkLibrary>> {
    select_local_libraries_in(
        &framework_include_scan_roots(project_dir, src_dir),
        declared,
    )
}

static LOCAL_LIB_SELECTION_CACHE: OnceLock<Mutex<HashMap<String, Vec<FrameworkLibrary>>>> =
    OnceLock::new();

fn local_lib_selection_cache_key(roots: &[PathBuf], declared: &[String]) -> String {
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
        hasher.update(root.to_string_lossy().as_bytes());
        hasher.update([0]);
        if is_library_root(root) {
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

fn select_local_libraries_in(
    roots: &[PathBuf],
    declared: &[String],
) -> fbuild_core::Result<Vec<FrameworkLibrary>> {
    let cache_key = local_lib_selection_cache_key(roots, declared);
    let cache = LOCAL_LIB_SELECTION_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(guard) = cache.lock() {
        if let Some(hit) = guard.get(&cache_key) {
            return Ok(hit.clone());
        }
    }
    let libraries: Vec<FrameworkLibrary> = roots
        .iter()
        .filter(|root| is_library_root(root))
        .map(|root| discover_local_libraries(root))
        .collect::<fbuild_core::Result<Vec<_>>>()?
        .into_iter()
        .flatten()
        .collect();
    if libraries.is_empty() {
        return Ok(libraries);
    }
    let mut search_paths = project_search_paths(roots)?;
    for library in &libraries {
        search_paths.extend(library.include_dirs.iter().cloned());
    }
    let selection = fbuild_library_select::resolve_declared(
        &collect_sketch_seeds(roots),
        &search_paths,
        &libraries,
        declared,
    );
    let result: Vec<FrameworkLibrary> = libraries
        .into_iter()
        .filter(|library| {
            let used = selection.required_libraries.contains(&library.name);
            if !used {
                tracing::info!(
                    library = %library.name,
                    "skipping local library: no project source includes it and lib_deps does not name it"
                );
            }
            used
        })
        .collect();
    if let Ok(mut guard) = cache.lock() {
        if guard.len() >= 64 {
            guard.clear();
        }
        guard.insert(cache_key, result.clone());
    }
    Ok(result)
}

/// Every library directory under a `lib/` root, described by what the build
/// compiles for it ([`InstalledLibrary::get_source_files_filtered`]).
///
/// The library root is always an attribution dir, so a header anywhere in the
/// library — not only under the `src/` the compiler searches first — counts as
/// reaching it.
///
/// [`InstalledLibrary::get_source_files_filtered`]: fbuild_packages::library::library_info::InstalledLibrary::get_source_files_filtered
fn discover_local_libraries(lib_root: &Path) -> fbuild_core::Result<Vec<FrameworkLibrary>> {
    let entries = match std::fs::read_dir(lib_root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    };
    let mut libraries = Vec::new();
    for entry in entries {
        let entry = entry?;
        let dir = entry.path();
        if !dir.is_dir() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        let library = fbuild_packages::library::library_info::InstalledLibrary::new(&dir, &name);
        let mut include_dirs = library.get_include_dirs_filtered()?;
        if !include_dirs.contains(&dir) {
            include_dirs.push(dir.clone());
        }
        let source_files = library.get_source_files_filtered()?;
        libraries.push(FrameworkLibrary {
            name,
            dir,
            include_dirs,
            source_files,
        });
    }
    libraries.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(libraries)
}

/// Collect translation units as walker seeds.
///
/// Headers are never seeds: they must be reached through some TU's include
/// graph, or an inactive header anywhere under `lib/` turns into a false
/// framework-library dependency (FastLED/fbuild#1094).
///
/// Translation units of a local library the build compiles *are* seeds. A
/// local library's `.cpp` files are compiled and linked, so an include one of
/// them makes is a real dependency — FastLED expresses its Adafruit_NeoPixel
/// and Audio dependencies exactly there, and seeding only the sketch meant
/// those libraries were on the include path but never on the link line,
/// failing all eight Teensy boards with `undefined reference`
/// (FastLED/fbuild#1337, the #1214 class).
///
/// The invariant is *"what compiles is what seeds"*: the scanner's view of the
/// build has to match the compiler's, or the two disagree about a dependency
/// and the link breaks. That is why only the local libraries
/// [`select_local_libraries`] picks seed — an unselected one is not compiled
/// (FastLED/fbuild#1410).
fn collect_project_seeds(
    roots: &[PathBuf],
    declared: &[String],
) -> fbuild_core::Result<Vec<PathBuf>> {
    let mut seeds = collect_sketch_seeds(roots);
    for library in select_local_libraries_in(roots, declared)? {
        seeds.extend(library.source_files);
    }
    Ok(seeds)
}

/// Translation units outside every `lib/` root. The project directory itself
/// is a root when the sketch has no `src/`, so `lib/` is pruned from the walk
/// rather than left to [`is_library_root`].
fn collect_sketch_seeds(roots: &[PathBuf]) -> Vec<PathBuf> {
    let lib_roots: Vec<&PathBuf> = roots.iter().filter(|r| is_library_root(r)).collect();
    let mut seeds = Vec::new();
    for root in roots {
        if !root.exists() || is_library_root(root) {
            continue;
        }
        for entry in WalkDir::new(root)
            .into_iter()
            .filter_entry(|e| {
                should_scan_entry(e) && !lib_roots.iter().any(|l| e.path() == l.as_path())
            })
            .flatten()
        {
            if entry.file_type().is_file() && is_translation_unit(entry.path()) {
                seeds.push(entry.path().to_path_buf());
            }
        }
    }
    seeds
}

fn is_library_root(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .map(|name| name.eq_ignore_ascii_case("lib"))
        .unwrap_or(false)
}

fn should_scan_entry(entry: &DirEntry) -> bool {
    let name = entry.file_name().to_string_lossy().to_lowercase();
    !matches!(
        name.as_str(),
        ".git"
            | ".pio"
            | fbuild_paths::FBUILD_DIR_NAME
            | ".zap"
            | ".build"
            | "build"
            | "target"
            | ".venv"
            | "venv"
            | "node_modules"
            | "__pycache__"
    )
}

fn is_translation_unit(path: &Path) -> bool {
    let ext = path
        .extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or_default()
        .to_lowercase();
    matches!(ext.as_str(), "c" | "cpp" | "cc" | "cxx" | "s" | "ino")
}

/// Bundled (framework-shipped) Arduino libraries a project actually reaches.
///
/// An Arduino core ships `libraries/` next to `cores/` — `Wire`, `SPI`,
/// `EEPROM`, `SoftwareSerial` on `atmelavr`, `WiFiS3` on `renesas_uno`. Unless
/// those include dirs are on the search path and their sources are compiled,
/// `#include <Wire.h>` dies at the include itself with
/// `fatal error: Wire.h: No such file or directory`
/// (FastLED/fbuild#2358, #2020).
///
/// This carries what [`select_bundled_libraries`] resolved so an orchestrator
/// can fold it into its own include path and compile set without re-deriving
/// which library each path came from.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct BundledLibraries {
    /// Reached library names, sorted and deduplicated (logging and tests).
    pub names: Vec<String>,
    /// Sources of those libraries, to be added to the compile set.
    pub sources: Vec<NormalizedPath>,
    /// Include dirs of those libraries, to be added to the search path.
    pub include_dirs: Vec<NormalizedPath>,
}

impl BundledLibraries {
    /// Whether the project reaches no bundled library at all.
    pub fn is_empty(&self) -> bool {
        self.sources.is_empty() && self.include_dirs.is_empty()
    }
}

/// Whether a framework library is named by the environment's `lib_ignore`.
///
/// Matching is ASCII-case-insensitive on the library's manifest name, the same
/// comparison `parse_lib_specs` applies to `lib_deps` entries. Entries naming
/// something that is not a framework library (an external `lib_deps`
/// dependency) simply never match here; the installer path already drops them.
fn is_ignored_name(name: &str, ignore: &[String]) -> bool {
    ignore
        .iter()
        .any(|entry| entry.trim().eq_ignore_ascii_case(name))
}

/// Resolve which bundled framework libraries `project_dir` reaches.
///
/// `libraries` comes from the framework package's `get_framework_libraries`;
/// `compiler_include_dirs` must be the include path built so far (core,
/// variant, project, toolchain) so the finder resolves headers exactly as the
/// compiler will. Only reached libraries contribute include dirs and sources,
/// so an unreached one (`HID`, `Arduino_FreeRTOS`, ...) can never shadow a core
/// header.
///
/// `ignore` is the environment's `lib_ignore` list. PlatformIO semantics make
/// it outrank reachability: a library named there is never on the include path
/// and its sources are never compiled, even when the finder would reach one of
/// its headers (FastLED/fbuild#2548 — an ATmega8A build compiled MiniCore's
/// bundled `SoftwareSerial.cpp` and died on the missing `PCICR`/`PCMSK*`
/// registers although the project set `lib_ignore = SoftwareSerial`). A
/// `lib_deps` declaration of an ignored library is dropped for the same
/// reason, so the `lib_deps` escape hatch cannot resurrect it.
pub fn select_bundled_libraries(
    libraries: &[FrameworkLibrary],
    project_dir: &Path,
    src_dir: &Path,
    defines: &HashMap<String, String>,
    declared: &[String],
    compiler_include_dirs: &[NormalizedPath],
    ignore: &[String],
) -> fbuild_core::Result<BundledLibraries> {
    let libraries: Vec<FrameworkLibrary> = libraries
        .iter()
        .filter(|library| !is_ignored_name(&library.name, ignore))
        .cloned()
        .collect();
    if libraries.is_empty() {
        return Ok(BundledLibraries::default());
    }
    let declared: Vec<String> = declared
        .iter()
        .filter(|entry| match declared_dep_name(entry) {
            Some(name) => !is_ignored_name(&name, ignore),
            None => true,
        })
        .cloned()
        .collect();
    let search_path = compiler_include_dirs
        .iter()
        .map(|dir| dir.as_path().to_path_buf())
        .collect::<Vec<_>>();
    let selection = resolve_framework_library_selection_active_declared_with_extra(
        &libraries,
        project_dir,
        src_dir,
        defines,
        &declared,
        &[],
        &search_path,
    )?;
    Ok(BundledLibraries {
        names: selection.required_libraries,
        sources: selection
            .source_files
            .into_iter()
            .map(NormalizedPath::from)
            .collect(),
        include_dirs: selection
            .include_dirs
            .into_iter()
            .map(NormalizedPath::from)
            .collect(),
    })
}

/// Fold a resolved selection into an orchestrator's include path and compile
/// set, skipping entries already present.
///
/// Returns the number of source files that were actually added, so a caller can
/// log the delta instead of re-counting.
pub fn apply_bundled_libraries(
    bundled: &BundledLibraries,
    include_dirs: &mut Vec<PathBuf>,
    compile_sources: &mut Vec<PathBuf>,
) -> usize {
    for dir in &bundled.include_dirs {
        let dir = dir.as_path().to_path_buf();
        if !include_dirs.contains(&dir) {
            include_dirs.push(dir);
        }
    }
    let mut added = 0;
    for source in &bundled.sources {
        let source = source.as_path().to_path_buf();
        if !compile_sources.contains(&source) {
            compile_sources.push(source);
            added += 1;
        }
    }
    added
}

#[cfg(test)]
#[path = "framework_libs_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "framework_libs_local_tests.rs"]
mod local_tests;

#[cfg(test)]
#[path = "framework_libs_bundled_tests.rs"]
mod bundled_tests;

#[cfg(test)]
mod local_manifest_selection_tests {
    #[test]
    fn reached_local_library_selection_honors_manifest_filter() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("src");
        let library = temp.path().join("lib/Actual/src");
        std::fs::create_dir_all(&source).unwrap();
        std::fs::create_dir_all(&library).unwrap();
        std::fs::write(
            source.join("main.cpp"),
            "#include <Actual.h>\nint main(){return permitted();}\n",
        )
        .unwrap();
        std::fs::write(library.join("Actual.h"), "int permitted();\n").unwrap();
        std::fs::write(
            library.join("permitted.cpp"),
            "int permitted(){return 1;}\n",
        )
        .unwrap();
        std::fs::write(library.join("poison.cpp"), "#error excluded\n").unwrap();
        std::fs::write(
            temp.path().join("lib/Actual/library.json"),
            r#"{"name":"Actual","build":{"srcFilter":"+<*> -<poison.cpp>"}}"#,
        )
        .unwrap();
        let libraries = super::select_local_libraries(temp.path(), &source, &[]).unwrap();
        assert_eq!(libraries.len(), 1);
        assert_eq!(
            libraries[0].source_files,
            vec![library.join("permitted.cpp")]
        );
    }
}

#[cfg(test)]
mod local_manifest_error_tests {
    #[test]
    fn local_selection_propagates_invalid_metadata_and_resolves_custom_include_root() {
        let temp = tempfile::tempdir().unwrap();
        let src = temp.path().join("src");
        let library = temp.path().join("lib/Actual/code");
        std::fs::create_dir_all(&library).unwrap();
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("main.cpp"), "#include <Actual.h>\n").unwrap();
        std::fs::write(library.join("Actual.h"), "int actual();\n").unwrap();
        std::fs::write(library.join("actual.cpp"), "int actual(){return 1;}\n").unwrap();
        let manifest = temp.path().join("lib/Actual/library.json");
        std::fs::write(&manifest, r#"{"build":{"srcDir":"code"}}"#).unwrap();
        let selected = super::select_local_libraries(temp.path(), &src, &[]).unwrap();
        assert_eq!(selected.len(), 1);
        assert!(selected[0].include_dirs.contains(&library));
        assert_eq!(selected[0].source_files, vec![library.join("actual.cpp")]);
        std::fs::write(&manifest, r#"{"build":{"srcFilter":false}}"#).unwrap();
        assert!(super::select_local_libraries(temp.path(), &src, &[]).is_err());
    }
}

#[cfg(test)]
mod manifest_example_search_tests {
    #[test]
    fn project_library_custom_source_root_reaches_dependency_search() {
        let temp = tempfile::tempdir().unwrap();
        let code = temp.path().join("code");
        std::fs::create_dir_all(&code).unwrap();
        std::fs::write(code.join("Actual.h"), "int actual();\n").unwrap();
        std::fs::write(
            temp.path().join("library.json"),
            r#"{"name":"Actual","build":{"srcDir":"code"}}"#,
        )
        .unwrap();
        let search = super::project_search_paths(&[temp.path().to_path_buf()]).unwrap();
        assert!(
            search.contains(&code),
            "example dependency scan must see project library headers: {search:?}"
        );
    }

    #[test]
    fn ldf_selection_cache_key_ignores_body_edits_and_invalidates_on_include_change() {
        let temp = tempfile::tempdir().unwrap();
        let src = temp.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        let sketch = src.join("Blink.ino");
        std::fs::write(
            &sketch,
            "#include <FastLED.h>\nvoid setup() {}\nvoid loop() { delay(10); }\n",
        )
        .unwrap();
        let roots = vec![temp.path().to_path_buf(), src.clone()];
        let seeds = vec![sketch.clone()];
        let defines = std::collections::HashMap::new();

        let key1 = super::ldf_selection_cache_key(&[], &roots, &seeds, &[], &[], &defines, &[]);

        // Editing function bodies only must keep the exact same LDF cache key.
        std::fs::write(
            &sketch,
            "#include <FastLED.h>\nvoid setup() { Serial.begin(115200); }\nvoid loop() { delay(42); }\n",
        )
        .unwrap();
        let key2 = super::ldf_selection_cache_key(&[], &roots, &seeds, &[], &[], &defines, &[]);
        assert_eq!(key1, key2);

        // Adding a preprocessor directive must immediately invalidate the cache key.
        std::fs::write(
            &sketch,
            "#include <FastLED.h>\n#include <WiFi.h>\nvoid setup() {}\nvoid loop() {}\n",
        )
        .unwrap();
        let key3 = super::ldf_selection_cache_key(&[], &roots, &seeds, &[], &[], &defines, &[]);
        assert_ne!(key1, key3);

        // Commenting out an #include inside a block comment must invalidate the cache key.
        std::fs::write(
            &sketch,
            "#include <FastLED.h>\n/*\n#include <WiFi.h>\n*/\nvoid setup() {}\nvoid loop() {}\n",
        )
        .unwrap();
        let key4 = super::ldf_selection_cache_key(&[], &roots, &seeds, &[], &[], &defines, &[]);
        assert_ne!(key3, key4);
        assert_eq!(key1, key4);

        // Multiline backslash-continued #define and non-UTF-8 comments must invalidate cleanly.
        let mut raw =
            b"#include <FastLED.h>\n#define FOO \\\n  1\n// caf\xe9\nvoid setup() {}\n".to_vec();
        std::fs::write(&sketch, &raw).unwrap();
        let key5 = super::ldf_selection_cache_key(&[], &roots, &seeds, &[], &[], &defines, &[]);
        raw = b"#include <FastLED.h>\n#define FOO \\\n  2\n// caf\xe9\nvoid setup() {}\n".to_vec();
        std::fs::write(&sketch, &raw).unwrap();
        let key6 = super::ldf_selection_cache_key(&[], &roots, &seeds, &[], &[], &defines, &[]);
        assert_ne!(key5, key6);
    }
}
