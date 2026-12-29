//! Safe Precompiled Header (PCH) acceleration for single-tab ESP32 `.ino` sketches.
//!
//! Profiling ESP32-C6/S3 incremental builds shows ~72% of single-file `.ino`
//! compile time is spent re-parsing unchanged framework/library headers
//! (`Arduino.h`, `FastLED.h`, ESP-IDF headers). Building a `.gch` for the
//! leading `#include` prefix cuts warm 1-line edit compiles from ~4.2 s down
//! to ~1.5-1.7 s.
//!
//! Safety invariants:
//! - Only activates for single-C++-TU `.ino.cpp` sketches when the caller did
//!   not already supply `-include` / `-imacros` flags.
//! - Extracts `#include` directives strictly before the first non-comment,
//!   non-`#line`, non-`#include` token (`#define`, `#undef`, `#if`, `#pragma`,
//!   code, or any local header under `src_dir`) so sketch macros and editable
//!   local headers can never silently change a precompiled header's meaning.
//! - Validates `.gch` freshness via exact compiler+flags+header SHA-256
//!   signature AND GCC `-MMD` depfile header mtime checks.
//! - Fails open: any PCH build error logs a warning, cleans up partial `.gch`
//!   files, and falls back to normal compilation without `-include`.

use std::path::Path;
use std::time::Duration;

use fbuild_core::path::NormalizedPath;
use sha2::{Digest, Sha256};

use crate::compiler::{Compiler, CompilerBase, apply_compile_unflags};
use crate::flag_overlay::LanguageExtraFlags;

use super::super::esp32_compiler::Esp32Compiler;

const PCH_BUILD_TIMEOUT: Duration = Duration::from_secs(120);
const PCH_GLOBAL_CACHE_VERSION: &str = "fbuild-sketch-pch-v2";
const MAX_GLOBAL_PCH_ENTRIES: usize = 16;

/// Result of preparing a Sketch PCH: the `.ino.cpp` path that should receive
/// the `-include <pch>` overlay (even in multi-file sketches with sibling
/// `.cpp` files, FastLED/fbuild#2738) plus the PCH-augmented overlay.
pub(super) struct SketchPchOverlay {
    pub ino_cpp: Option<NormalizedPath>,
    pub pch_overlay: LanguageExtraFlags,
}

/// Extract the safe leading `#include` prefix from a generated `.ino.cpp` file.
///
/// Stops at the first `#define`, `#undef`, `#if*`, `#pragma`, C++ declaration,
/// or local `#include "..."` that resolves inside `src_dir`. Returns `None` if
/// no safe `#include` lines exist.
pub(crate) fn extract_safe_include_prefix(ino_cpp_source: &str, src_dir: &Path) -> Option<String> {
    let mut includes: Vec<String> = Vec::new();
    let mut in_block_comment = false;

    for raw_line in ino_cpp_source.lines() {
        let trimmed = raw_line.trim();
        if in_block_comment {
            if let Some(end_idx) = trimmed.find("*/") {
                in_block_comment = false;
                let rest = trimmed[end_idx + 2..].trim();
                if rest.is_empty() || rest.starts_with("//") {
                    continue;
                }
                break;
            }
            continue;
        }
        if trimmed.is_empty() || trimmed.starts_with("//") {
            continue;
        }
        if let Some(after_open) = trimmed.strip_prefix("/*") {
            if let Some(end_idx) = after_open.find("*/") {
                let rest = after_open[end_idx + 2..].trim();
                if rest.is_empty() || rest.starts_with("//") {
                    continue;
                }
                break;
            }
            in_block_comment = true;
            continue;
        }
        if trimmed.starts_with("#line ") || trimmed == "#line" {
            continue;
        }

        if let Some(after_hash) = trimmed.strip_prefix('#') {
            let directive = after_hash.trim_start();
            if let Some(rest) = directive.strip_prefix("include") {
                let rest = rest.trim_start();
                if rest.starts_with('<') || rest.starts_with('"') {
                    if let Some(quoted) = rest.strip_prefix('"') {
                        if let Some(end_q) = quoted.find('"') {
                            let rel = &quoted[..end_q];
                            if !rel.is_empty() && src_dir.join(rel).exists() {
                                break;
                            }
                        }
                    }
                    if trimmed.ends_with('\\') {
                        break;
                    }
                    // Bail out if the include line opens a multi-line block
                    // comment (`/*` without a closing `*/` on the same line).
                    if let Some(open_idx) = trimmed.find("/*") {
                        if !trimmed[open_idx + 2..].contains("*/") {
                            break;
                        }
                    }
                    includes.push(trimmed.to_string());
                    continue;
                }
            }
        }

        break;
    }

    if includes.is_empty() {
        return None;
    }
    let mut out = includes.join("\n");
    out.push('\n');
    Some(out)
}

fn is_cxx_source(path: &Path) -> bool {
    let ext = path
        .extension()
        .unwrap_or_default()
        .to_string_lossy()
        .to_lowercase();
    matches!(ext.as_str(), "cpp" | "cc" | "cxx" | "c++")
}

fn is_ino_cpp(path: &Path) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|name| name.ends_with(".ino.cpp"))
}

fn overlay_has_forced_include(overlay: &LanguageExtraFlags) -> bool {
    let has_flag = |flags: &[String]| {
        flags.iter().any(|f| {
            f == "-include"
                || f.starts_with("-include")
                || f == "-imacros"
                || f.starts_with("-imacros")
        })
    };
    has_flag(&overlay.common) || has_flag(&overlay.cxx)
}

/// Select the `.ino.cpp` translation unit in `sketch_sources` (supporting
/// multi-file sketches where sibling `.cpp` files also exist — only `.ino.cpp`
/// receives `-include <pch>`, FastLED/fbuild#2738).
fn select_ino_cpp<S: AsRef<Path>>(sketch_sources: &[S]) -> Option<&Path> {
    let mut ino_sources = sketch_sources
        .iter()
        .map(AsRef::as_ref)
        .filter(|p| is_cxx_source(p) && is_ino_cpp(p));
    let ino_cpp = ino_sources.next()?;
    if ino_sources.next().is_some() {
        return None;
    }
    Some(ino_cpp)
}

#[derive(Clone)]
struct PchPaths {
    header: NormalizedPath,
    gch: NormalizedPath,
    dep: NormalizedPath,
    cmdhash: NormalizedPath,
}

fn normalize_flag_for_global_pch(project_dir: &Path, flag: &str) -> String {
    super::include_scope::replace_project_root(project_dir, flag)
}

#[allow(clippy::too_many_arguments)]
fn build_pch_flags_and_signature(
    compiler: &Esp32Compiler,
    project_dir: &Path,
    src_dir: &Path,
    ino_cpp: &Path,
    pch_macro_overlay: &LanguageExtraFlags,
    pch_filter_roots: &[&Path],
    compile_cwd: Option<&Path>,
    prefix_text: &str,
) -> (Vec<String>, String) {
    let extra_for_ino = pch_macro_overlay.for_source(ino_cpp);
    let (base_flags, extra_flags) = apply_compile_unflags(
        compiler.cpp_flags(),
        &extra_for_ino,
        Compiler::build_unflags(compiler),
    );
    let include_flags = compiler.base.build_include_flags();

    let mut all_flags: Vec<String> = Vec::new();
    if let Some(cwd) = compile_cwd {
        all_flags.extend(crate::zccache::normalize_flags_for_compile_cwd(
            &base_flags,
            cwd,
        ));
        all_flags.extend(crate::zccache::normalize_flags_for_compile_cwd(
            &include_flags,
            cwd,
        ));
        all_flags.extend(crate::zccache::normalize_flags_for_compile_cwd(
            &extra_flags,
            cwd,
        ));
    } else {
        all_flags.extend(base_flags);
        all_flags.extend(include_flags);
        all_flags.extend(extra_flags);
    }
    let all_flags = crate::compiler::prepare_flags_for_exec(all_flags);

    let mut hasher = Sha256::new();
    hasher.update(PCH_GLOBAL_CACHE_VERSION.as_bytes());
    hasher.update(b"\0");
    hasher.update(compiler.gxx_path().to_string_lossy().as_bytes());
    hasher.update(b"\0");
    for flag in &all_flags {
        hasher.update(normalize_flag_for_global_pch(project_dir, flag).as_bytes());
        hasher.update(b"\0");
    }
    // Hash project-local include roots (excluding non-shadowing private sketch
    // headers in `src_dir`) so two projects with different local library
    // headers never collide on the global PCH cache (FastLED/fbuild#2738).
    let norm_src = NormalizedPath::new(src_dir);
    for inc in &compiler.base.include_dirs {
        if !super::include_scope::is_within_dir(inc, project_dir) {
            continue;
        }
        let norm_inc = NormalizedPath::new(inc);
        let digest = if norm_inc == norm_src {
            super::include_scope::shadowing_header_digest(src_dir, pch_filter_roots)
        } else {
            super::include_scope::header_tree_digest(inc)
        };
        if !digest.is_empty() {
            hasher.update(b"proj-inc:");
            hasher.update(digest.as_bytes());
            hasher.update(b"\0");
        }
    }
    hasher.update(prefix_text.as_bytes());
    let signature = format!("{:x}", hasher.finalize());
    (all_flags, signature)
}

fn rewrite_dep_for_store(dep_text: &str, project_dir: &Path) -> String {
    super::include_scope::replace_project_root(project_dir, dep_text)
}

fn rewrite_dep_for_hydrate(dep_text: &str, project_dir: &Path) -> String {
    let norm = NormalizedPath::new(project_dir).display_slash();
    dep_text.replace("$PROJECT", &norm)
}

fn depfile_headers_fresh_for_global_hydrate(
    rewritten_dep: &str,
    project_dir: &Path,
    compile_cwd: Option<&Path>,
    cached_gch: &Path,
) -> bool {
    let Ok(gch_mtime) = std::fs::metadata(cached_gch).and_then(|m| m.modified()) else {
        return false;
    };
    let base_dir = compile_cwd.unwrap_or(project_dir);
    for dep in fbuild_core::depfile::parse_dependencies(rewritten_dep) {
        let p = Path::new(&dep);
        if p.file_name().and_then(|n| n.to_str()) == Some("sketch_pch.h") {
            continue;
        }
        let resolved = if p.is_absolute() {
            NormalizedPath::new(p)
        } else {
            NormalizedPath::new(base_dir.join(p))
        };
        let Ok(meta) = std::fs::metadata(resolved.as_path()) else {
            return false;
        };
        // Project-local headers are content-hashed into the signature; non-project
        // (framework/toolchain) headers must not be newer than the cached `.gch`.
        if !super::include_scope::is_within_dir(resolved.as_path(), project_dir) {
            let Ok(mtime) = meta.modified() else {
                return false;
            };
            if mtime > gch_mtime {
                return false;
            }
        }
    }
    true
}

fn try_hydrate_global_pch(
    global_cache_root: &Path,
    project_dir: &Path,
    compile_cwd: Option<&Path>,
    signature: &str,
    prefix_text: &str,
    paths: &PchPaths,
) -> bool {
    let entry_dir = global_cache_root.join(signature);
    let cached_header = entry_dir.join("sketch_pch.h");
    let cached_gch = entry_dir.join("sketch_pch.h.gch");
    let cached_dep = entry_dir.join("sketch_pch.h.d");
    if !cached_gch.is_file() || !cached_dep.is_file() || !cached_header.is_file() {
        return false;
    }
    if std::fs::read_to_string(&cached_header).ok().as_deref() != Some(prefix_text) {
        return false;
    }
    let Ok(dep_raw) = std::fs::read_to_string(&cached_dep) else {
        return false;
    };
    let rewritten_dep = rewrite_dep_for_hydrate(&dep_raw, project_dir);
    if !depfile_headers_fresh_for_global_hydrate(
        &rewritten_dep,
        project_dir,
        compile_cwd,
        &cached_gch,
    ) {
        return false;
    }
    let _ = std::fs::remove_file(paths.gch.as_path());
    // Use `alias_ok = false` so the hydrated `.gch` has its own inode, then
    // bump its mtime to `now` (`deliver_artifact_file` preserves the cached
    // entry's older mtime, which would otherwise look stale against newly
    // written `paths.header` and project headers on the next warm build).
    if crate::framework_core_cache::deliver_artifact_file(&cached_gch, paths.gch.as_path(), false)
        .is_err()
    {
        return false;
    }
    if let Ok(f) = std::fs::File::options()
        .write(true)
        .open(paths.gch.as_path())
    {
        let _ = f.set_modified(std::time::SystemTime::now());
    }
    let _ = std::fs::write(paths.dep.as_path(), rewritten_dep);
    let _ = std::fs::write(paths.cmdhash.as_path(), signature);
    true
}

fn store_global_pch(
    global_cache_root: &Path,
    project_dir: &Path,
    signature: &str,
    paths: &PchPaths,
) {
    if !paths.gch.as_path().is_file() || !paths.dep.as_path().is_file() {
        return;
    }
    let entry_dir = global_cache_root.join(signature);
    if std::fs::create_dir_all(&entry_dir).is_err() {
        return;
    }
    let dest_header = entry_dir.join("sketch_pch.h");
    let dest_gch = entry_dir.join("sketch_pch.h.gch");
    let dest_dep = entry_dir.join("sketch_pch.h.d");
    let dest_hash = entry_dir.join("sketch_pch.h.cmdhash");
    if !dest_gch.is_file() {
        if let Ok(hdr_bytes) = std::fs::read(paths.header.as_path()) {
            let _ = fbuild_core::fs::write_atomic_sync(&dest_header, &hdr_bytes);
        }
        if super::include_scope::atomic_deliver_to_cache(paths.gch.as_path(), &dest_gch).is_ok() {
            if let Ok(dep_raw) = std::fs::read_to_string(paths.dep.as_path()) {
                let rewritten = rewrite_dep_for_store(&dep_raw, project_dir);
                let _ = fbuild_core::fs::write_atomic_sync(&dest_dep, rewritten.as_bytes());
            }
            let _ = fbuild_core::fs::write_atomic_sync(&dest_hash, signature.as_bytes());
            prune_global_pch_cache(global_cache_root, MAX_GLOBAL_PCH_ENTRIES);
        }
    }
}

fn prune_global_pch_cache(root: &Path, max_entries: usize) {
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

fn build_pch_flag_args(
    all_flags: Vec<String>,
    paths: &PchPaths,
    compile_cwd: Option<&Path>,
) -> Vec<String> {
    let (header_arg, gch_arg, dep_arg) = if let Some(cwd) = compile_cwd {
        (
            crate::zccache::path_arg_for_compile_cwd(paths.header.as_path(), cwd),
            crate::zccache::path_arg_for_compile_cwd(paths.gch.as_path(), cwd),
            crate::zccache::path_arg_for_compile_cwd(paths.dep.as_path(), cwd),
        )
    } else {
        (
            paths.header.display_slash(),
            paths.gch.display_slash(),
            paths.dep.display_slash(),
        )
    };

    let has_dep_flag = all_flags
        .iter()
        .any(|f| matches!(f.as_str(), "-MMD" | "-MD" | "-MM" | "-M"));
    let mut flag_args: Vec<String> = Vec::with_capacity(all_flags.len() + 10);
    flag_args.push("-x".to_string());
    flag_args.push("c++-header".to_string());
    flag_args.extend(all_flags);
    if !has_dep_flag {
        flag_args.push("-MMD".to_string());
    }
    flag_args.push("-MF".to_string());
    flag_args.push(dep_arg);
    flag_args.push("-c".to_string());
    flag_args.push(header_arg);
    flag_args.push("-o".to_string());
    flag_args.push(gch_arg);
    flag_args
}

fn cleanup_stale_pch(paths: &PchPaths) {
    let _ = std::fs::remove_file(paths.gch.as_path());
    let _ = std::fs::remove_file(paths.cmdhash.as_path());
}

async fn build_pch_exec_args(
    gxx_path: &Path,
    all_flags: Vec<String>,
    paths: &PchPaths,
    compile_cwd: Option<&Path>,
) -> Option<Vec<String>> {
    let flag_args = build_pch_flag_args(all_flags, paths, compile_cwd);
    let mut owned_args: Vec<String> = Vec::with_capacity(flag_args.len() + 1);
    owned_args.push(gxx_path.to_string_lossy().to_string());
    // On Windows, 305+ ESP-IDF `-I` flags can exceed CreateProcessW's 32 KiB
    // command-line limit; pass them through a `@response_file`.
    if fbuild_core::platform::host::is_windows() {
        let rsp_dir = paths
            .gch
            .as_path()
            .parent()
            .unwrap_or_else(|| Path::new("."));
        match fbuild_core::response_file::write_response_file(&flag_args, rsp_dir, "sketch_pch")
            .await
        {
            Ok(rsp_path) => {
                owned_args.push(format!(
                    "@{}",
                    NormalizedPath::new(rsp_path).display_slash()
                ));
            }
            Err(err) => {
                tracing::warn!(
                    "sketch PCH response file failed ({err}); falling back to normal compile"
                );
                return None;
            }
        }
    } else {
        owned_args.extend(flag_args);
    }
    Some(owned_args)
}

fn handle_pch_compile_result(
    result: fbuild_core::Result<fbuild_core::subprocess::ToolOutput>,
    paths: &PchPaths,
    signature: &str,
    header_count: usize,
    elapsed_secs: f64,
) -> bool {
    match result {
        Ok(out) if out.success() && paths.gch.as_path().exists() => {
            let _ = std::fs::write(paths.cmdhash.as_path(), signature);
            tracing::info!(
                "sketch PCH built in {elapsed_secs:.2}s ({header_count} headers): {}",
                paths.gch.as_path().display()
            );
            true
        }
        Ok(out) => {
            cleanup_stale_pch(paths);
            tracing::warn!(
                "sketch PCH compile failed (exit {}); falling back to normal compile: {}",
                out.exit_code,
                out.stderr.lines().next().unwrap_or("")
            );
            false
        }
        Err(err) => {
            cleanup_stale_pch(paths);
            tracing::warn!("sketch PCH spawn failed ({err}); falling back to normal compile");
            false
        }
    }
}

async fn compile_sketch_pch(
    gxx_path: &Path,
    all_flags: Vec<String>,
    paths: &PchPaths,
    compile_cwd: Option<&Path>,
    signature: &str,
    header_count: usize,
) -> bool {
    let Some(owned_args) = build_pch_exec_args(gxx_path, all_flags, paths, compile_cwd).await
    else {
        return false;
    };

    let arg_refs: Vec<&str> = owned_args.iter().map(String::as_str).collect();
    let started = std::time::Instant::now();
    let result =
        fbuild_core::subprocess::run_command(&arg_refs, compile_cwd, None, Some(PCH_BUILD_TIMEOUT))
            .await;
    handle_pch_compile_result(
        result,
        paths,
        signature,
        header_count,
        started.elapsed().as_secs_f64(),
    )
}

async fn ensure_pch_artifact(
    compiler: &Esp32Compiler,
    project_dir: &Path,
    paths: &PchPaths,
    all_flags: Vec<String>,
    compile_cwd: Option<&Path>,
    signature: &str,
    prefix_text: &str,
) -> bool {
    let header_count = prefix_text.lines().count();
    let global_cache_root = fbuild_packages::Cache::new(project_dir).pch_artifacts_dir();
    if !CompilerBase::needs_rebuild_with_signature(
        paths.header.as_path(),
        paths.gch.as_path(),
        Some(signature),
    ) {
        tracing::info!(
            "sketch PCH hit ({header_count} headers): {}",
            paths.gch.as_path().display()
        );
        return true;
    }
    let hydrated = {
        let cache_root = global_cache_root.clone();
        let proj = project_dir.to_path_buf();
        let cwd = compile_cwd.map(Path::to_path_buf);
        let sig = signature.to_string();
        let prefix = prefix_text.to_string();
        let paths_owned = paths.clone();
        tokio::task::spawn_blocking(move || {
            try_hydrate_global_pch(
                &cache_root,
                &proj,
                cwd.as_deref(),
                &sig,
                &prefix,
                &paths_owned,
            )
        })
        .await
        .unwrap_or(false)
    };
    if hydrated {
        tracing::info!(
            "sketch PCH global cache hit ({header_count} headers): {}",
            paths.gch.as_path().display()
        );
        return true;
    }
    if compile_sketch_pch(
        compiler.gxx_path(),
        all_flags,
        paths,
        compile_cwd,
        signature,
        header_count,
    )
    .await
    {
        let cache_root = global_cache_root;
        let proj = project_dir.to_path_buf();
        let sig = signature.to_string();
        let paths_owned = paths.clone();
        let _ = tokio::task::spawn_blocking(move || {
            store_global_pch(&cache_root, &proj, &sig, &paths_owned);
        })
        .await;
        return true;
    }
    false
}

/// Prepare (or reuse) a precompiled header for an ESP32 `.ino.cpp` sketch and
/// return a [`SketchPchOverlay`] identifying the `.ino.cpp` TU and the
/// `-include <sketch_pch.h>` overlay when safe and beneficial.
///
/// Shares `.gch` artifacts globally across projects/worktrees under
/// `~/.fbuild/<mode>/cache/pch/<sig>/`, supports multi-file sketches by
/// scoping `-include` to `.ino.cpp` only, and filters sketch-only `-D` macros
/// not referenced by `pch_filter_roots` out of the `.gch` build/signature
/// (FastLED/fbuild#2738).
#[allow(clippy::too_many_arguments)]
pub(super) async fn prepare_sketch_pch_overlay<S: AsRef<Path>>(
    compiler: &Esp32Compiler,
    project_dir: &Path,
    sketch_sources: &[S],
    src_dir: &Path,
    build_dir: &Path,
    src_overlay: &LanguageExtraFlags,
    pch_filter_roots: &[&Path],
) -> SketchPchOverlay {
    let fallback = || SketchPchOverlay {
        ino_cpp: None,
        pch_overlay: src_overlay.clone(),
    };
    if std::env::var_os("FBUILD_DISABLE_SKETCH_PCH")
        .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        || overlay_has_forced_include(src_overlay)
    {
        return fallback();
    }

    let Some(ino_cpp) = select_ino_cpp(sketch_sources) else {
        return fallback();
    };
    let Ok(source_text) = fbuild_core::fs::read_to_string(ino_cpp).await else {
        return fallback();
    };
    let Some(prefix_text) = extract_safe_include_prefix(&source_text, src_dir) else {
        return fallback();
    };

    let abs_build_dir = crate::compiler::absolute_from_cwd(build_dir);
    let pch_dir = NormalizedPath::new(abs_build_dir.join("sketch_pch"));
    if fbuild_core::fs::create_dir_all(pch_dir.as_path())
        .await
        .is_err()
    {
        return fallback();
    }
    let gch = NormalizedPath::new(pch_dir.as_path().join("sketch_pch.h.gch"));
    let paths = PchPaths {
        header: NormalizedPath::new(pch_dir.as_path().join("sketch_pch.h")),
        dep: NormalizedPath::new(gch.as_path().with_extension("d")),
        cmdhash: NormalizedPath::new(gch.as_path().with_extension("cmdhash")),
        gch,
    };

    let header_changed = fbuild_core::fs::read_to_string(paths.header.as_path())
        .await
        .map(|existing| existing != prefix_text)
        .unwrap_or(true);
    if header_changed
        && fbuild_core::fs::write(paths.header.as_path(), &prefix_text)
            .await
            .is_err()
    {
        return fallback();
    }

    let (pch_macro_overlay, _) = if pch_filter_roots.is_empty() {
        (src_overlay.clone(), Vec::new())
    } else {
        crate::macro_scope::filter_overlay_for_roots(src_overlay, pch_filter_roots)
    };
    let compile_cwd = crate::zccache::compile_cwd_from_output(paths.gch.as_path());
    let (all_flags, signature) = build_pch_flags_and_signature(
        compiler,
        project_dir,
        src_dir,
        ino_cpp,
        &pch_macro_overlay,
        pch_filter_roots,
        compile_cwd.as_deref(),
        &prefix_text,
    );
    if !ensure_pch_artifact(
        compiler,
        project_dir,
        &paths,
        all_flags,
        compile_cwd.as_deref(),
        &signature,
        &prefix_text,
    )
    .await
    {
        return fallback();
    }

    let mut overlay = src_overlay.clone();
    let mut cxx_with_pch = Vec::with_capacity(overlay.cxx.len() + 2);
    cxx_with_pch.push("-include".to_string());
    cxx_with_pch.push(paths.header.display_slash());
    cxx_with_pch.extend(overlay.cxx);
    overlay.cxx = cxx_with_pch;
    SketchPchOverlay {
        ino_cpp: Some(NormalizedPath::new(ino_cpp)),
        pch_overlay: overlay,
    }
}

/// Phase-marking wrapper around [`prepare_sketch_pch_overlay`] so the orchestrator
/// body keeps one statement per perf phase.
#[allow(clippy::too_many_arguments)]
pub(super) async fn prepare_sketch_pch_overlay_phase<S: AsRef<Path>>(
    perf: &mut crate::perf_log::PerfTimer,
    compiler: &Esp32Compiler,
    project_dir: &Path,
    sketch_sources: &[S],
    src_dir: &Path,
    build_dir: &Path,
    src_overlay: &LanguageExtraFlags,
    pch_filter_roots: &[&Path],
) -> SketchPchOverlay {
    let _g = perf.phase("sketch-pch");
    prepare_sketch_pch_overlay(
        compiler,
        project_dir,
        sketch_sources,
        src_dir,
        build_dir,
        src_overlay,
        pch_filter_roots,
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_leading_includes_before_if_and_local_header() {
        let tmp = tempfile::TempDir::new().unwrap();
        let src_dir = tmp.path().join("src");
        std::fs::create_dir_all(&src_dir).unwrap();
        std::fs::write(src_dir.join("local_app.h"), "// local\n").unwrap();

        let ino_cpp = r#"#include <Arduino.h>
/// Doc comment
/* multi-line
   comment */
#include "FastLED.h"
#include "fl/net/link.h"
#include "local_app.h"
#include "fl/net/world_clock.h"
void setup() {}
"#;
        let prefix = extract_safe_include_prefix(ino_cpp, &src_dir).unwrap();
        assert_eq!(
            prefix,
            "#include <Arduino.h>\n#include \"FastLED.h\"\n#include \"fl/net/link.h\"\n"
        );
    }

    #[test]
    fn stops_before_define_so_config_macros_stay_accurate() {
        let tmp = tempfile::TempDir::new().unwrap();
        let ino_cpp = r#"#include <Arduino.h>
#define FASTLED_ESP32_FLASH_LOCK 1
#include "FastLED.h"
void setup() {}
"#;
        let prefix = extract_safe_include_prefix(ino_cpp, tmp.path()).unwrap();
        assert_eq!(prefix, "#include <Arduino.h>\n");
    }

    #[test]
    fn stops_before_ifdef_and_skips_line_directives() {
        let tmp = tempfile::TempDir::new().unwrap();
        let ino_cpp = r#"#include <Arduino.h>
#line 1 "src/Blink.ino"
#include <FastLED.h>
#if defined(ESP32)
#include <esp_ota_ops.h>
#endif
"#;
        let prefix = extract_safe_include_prefix(ino_cpp, tmp.path()).unwrap();
        assert_eq!(prefix, "#include <Arduino.h>\n#include <FastLED.h>\n");
    }

    #[test]
    fn returns_none_when_no_leading_includes() {
        let tmp = tempfile::TempDir::new().unwrap();
        assert!(
            extract_safe_include_prefix("#define X 1\n#include <Arduino.h>\n", tmp.path())
                .is_none()
        );
    }

    #[test]
    fn selects_ino_cpp_in_multi_file_sketch() {
        let sources = vec![
            Path::new("/proj/src/helper.cpp"),
            Path::new("/proj/build/src/Main.ino.cpp"),
        ];
        assert_eq!(
            select_ino_cpp(&sources),
            Some(Path::new("/proj/build/src/Main.ino.cpp"))
        );
    }

    #[test]
    fn global_pch_cache_hydrates_across_projects() {
        let tmp = tempfile::tempdir().unwrap();
        let global_cache = tmp.path().join("global-pch");
        let sig = "abcdef0123456789";

        let proj_a_root = tmp.path().join("proj-a");
        let proj_b_root = tmp.path().join("proj-b");
        let proj_a = proj_a_root.join("pch");
        let proj_b = proj_b_root.join("pch");
        std::fs::create_dir_all(&proj_a).unwrap();
        std::fs::create_dir_all(&proj_b).unwrap();
        let make_paths = |dir: &Path| {
            let gch = NormalizedPath::new(dir.join("sketch_pch.h.gch"));
            PchPaths {
                header: NormalizedPath::new(dir.join("sketch_pch.h")),
                dep: NormalizedPath::new(gch.as_path().with_extension("d")),
                cmdhash: NormalizedPath::new(gch.as_path().with_extension("cmdhash")),
                gch,
            }
        };
        let pa = make_paths(&proj_a);
        let pb = make_paths(&proj_b);
        let prefix = "#include <Arduino.h>\n";
        std::fs::write(pa.header.as_path(), prefix).unwrap();
        std::fs::write(pb.header.as_path(), prefix).unwrap();
        std::fs::write(pa.gch.as_path(), b"fake-gch-bytes").unwrap();
        std::fs::write(pa.dep.as_path(), "sketch_pch.h.gch: \n").unwrap();
        store_global_pch(&global_cache, &proj_a_root, sig, &pa);

        assert!(try_hydrate_global_pch(
            &global_cache,
            &proj_b_root,
            None,
            sig,
            prefix,
            &pb
        ));
        assert_eq!(std::fs::read(pb.gch.as_path()).unwrap(), b"fake-gch-bytes");
        // Verify hydrated `.gch` mtime was refreshed so immediate warm rebuild check hits.
        assert!(
            !CompilerBase::needs_rebuild_with_signature(
                pb.header.as_path(),
                pb.gch.as_path(),
                Some(sig),
            ),
            "hydrated PCH must stay fresh on subsequent warm builds"
        );
    }
}
