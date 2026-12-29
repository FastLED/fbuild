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

fn select_single_ino_cpp<S: AsRef<Path>>(sketch_sources: &[S]) -> Option<&Path> {
    let mut cxx_sources = sketch_sources
        .iter()
        .map(AsRef::as_ref)
        .filter(|p| is_cxx_source(p));
    let ino_cpp = cxx_sources.next()?;
    if cxx_sources.next().is_some() || !is_ino_cpp(ino_cpp) {
        return None;
    }
    Some(ino_cpp)
}

struct PchPaths {
    header: NormalizedPath,
    gch: NormalizedPath,
    dep: NormalizedPath,
    cmdhash: NormalizedPath,
}

fn build_pch_flags_and_signature(
    compiler: &Esp32Compiler,
    ino_cpp: &Path,
    src_overlay: &LanguageExtraFlags,
    compile_cwd: Option<&Path>,
    prefix_text: &str,
) -> (Vec<String>, String) {
    let extra_for_ino = src_overlay.for_source(ino_cpp);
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
    hasher.update(compiler.gxx_path().to_string_lossy().as_bytes());
    hasher.update(b"\0");
    for flag in &all_flags {
        hasher.update(flag.as_bytes());
        hasher.update(b"\0");
    }
    hasher.update(prefix_text.as_bytes());
    let signature = format!("{:x}", hasher.finalize());
    (all_flags, signature)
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

/// Prepare (or reuse) a precompiled header for an ESP32 `.ino.cpp` sketch and
/// return a sketch-scoped `LanguageExtraFlags` with `-include <sketch_pch.h>`
/// prepended when safe and beneficial.
///
/// Always returns a valid overlay (falls back to `src_overlay.clone()` on any
/// opt-out, ineligible sketch, or PCH compile failure).
pub(super) async fn prepare_sketch_pch_overlay<S: AsRef<Path>>(
    compiler: &Esp32Compiler,
    sketch_sources: &[S],
    src_dir: &Path,
    build_dir: &Path,
    src_overlay: &LanguageExtraFlags,
) -> LanguageExtraFlags {
    if std::env::var_os("FBUILD_DISABLE_SKETCH_PCH")
        .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        || overlay_has_forced_include(src_overlay)
    {
        return src_overlay.clone();
    }

    let Some(ino_cpp) = select_single_ino_cpp(sketch_sources) else {
        return src_overlay.clone();
    };
    let Ok(source_text) = std::fs::read_to_string(ino_cpp) else {
        return src_overlay.clone();
    };
    let Some(prefix_text) = extract_safe_include_prefix(&source_text, src_dir) else {
        return src_overlay.clone();
    };

    let abs_build_dir = crate::compiler::absolute_from_cwd(build_dir);
    let pch_dir = NormalizedPath::new(abs_build_dir.join("sketch_pch"));
    if std::fs::create_dir_all(pch_dir.as_path()).is_err() {
        return src_overlay.clone();
    }
    let gch = NormalizedPath::new(pch_dir.as_path().join("sketch_pch.h.gch"));
    let paths = PchPaths {
        header: NormalizedPath::new(pch_dir.as_path().join("sketch_pch.h")),
        dep: NormalizedPath::new(gch.as_path().with_extension("d")),
        cmdhash: NormalizedPath::new(gch.as_path().with_extension("cmdhash")),
        gch,
    };

    let header_changed = std::fs::read_to_string(paths.header.as_path())
        .map(|existing| existing != prefix_text)
        .unwrap_or(true);
    if header_changed && std::fs::write(paths.header.as_path(), &prefix_text).is_err() {
        return src_overlay.clone();
    }

    let compile_cwd = crate::zccache::compile_cwd_from_output(paths.gch.as_path());
    let (all_flags, signature) = build_pch_flags_and_signature(
        compiler,
        ino_cpp,
        src_overlay,
        compile_cwd.as_deref(),
        &prefix_text,
    );
    let header_count = prefix_text.lines().count();

    if CompilerBase::needs_rebuild_with_signature(
        paths.header.as_path(),
        paths.gch.as_path(),
        Some(&signature),
    ) {
        if !compile_sketch_pch(
            compiler.gxx_path(),
            all_flags,
            &paths,
            compile_cwd.as_deref(),
            &signature,
            header_count,
        )
        .await
        {
            return src_overlay.clone();
        }
    } else {
        tracing::info!(
            "sketch PCH hit ({header_count} headers): {}",
            paths.gch.as_path().display()
        );
    }

    let mut overlay = src_overlay.clone();
    let mut cxx_with_pch = Vec::with_capacity(overlay.cxx.len() + 2);
    cxx_with_pch.push("-include".to_string());
    cxx_with_pch.push(paths.header.display_slash());
    cxx_with_pch.extend(overlay.cxx);
    overlay.cxx = cxx_with_pch;
    overlay
}

/// Phase-marking wrapper around [`prepare_sketch_pch_overlay`] so the orchestrator
/// body keeps one statement per perf phase.
pub(super) async fn prepare_sketch_pch_overlay_phase<S: AsRef<Path>>(
    perf: &mut crate::perf_log::PerfTimer,
    compiler: &Esp32Compiler,
    sketch_sources: &[S],
    src_dir: &Path,
    build_dir: &Path,
    src_overlay: &LanguageExtraFlags,
) -> LanguageExtraFlags {
    let _g = perf.phase("sketch-pch");
    prepare_sketch_pch_overlay(compiler, sketch_sources, src_dir, build_dir, src_overlay).await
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
}
