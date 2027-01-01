//! Where a `fbuild symbols` / `fbuild bloat` report is written, and how it
//! gets there.
//!
//! Split out of `symbols_cmd.rs` (the LOC gate caps a `.rs` at 1000 lines):
//! one implementation of "write `report.json` + `report.md` (plus a sidecar
//! `.dot` per graph-eligible symbol) into a directory" serves both the
//! explicit `--output-dir` and the default directory chosen when the user
//! names no destination — `<project>/.fbuild/build/<env>/bloat-report/`, or
//! `<elf-parent>/bloat-report/` for a bare ELF. Phase 3 of FastLED/fbuild#434,
//! re-landed on `main` for #2654 (originally #439 / #445).

use std::path::Path;

use fbuild_build::symbol_analyzer::{
    MarkdownGraphOptions, SidecarOptions, format_markdown_report,
    format_markdown_report_with_graphs, write_sidecar_dot_files,
};
use fbuild_core::path::NormalizedPath;
use fbuild_core::symbol_analysis::FineGrainedSymbolMap;
use fbuild_core::{FbuildError, Result};
use fbuild_paths::get_project_build_root;

use super::graph_cmd::parse_graph_config;
use super::symbols_metadata::elf_environment;

/// Directory the report is written to when the user names no destination.
const REPORT_DIR_NAME: &str = "bloat-report";

/// The destination a `--json` flag means by `-`: stdout rather than a file,
/// so `fbuild symbols <elf> --json - | jq .symbols` needs no temporary file
/// (FastLED/fbuild#2660 item 5).
pub(super) const STDOUT_PATH: &str = "-";

/// Whether a destination flag names stdout instead of a path.
pub(super) fn writes_to_stdout(destination: &str) -> bool {
    destination == STDOUT_PATH
}

/// The report as pretty JSON: one body for the file writer and the stdout
/// writer, so both emit the same document.
pub(super) fn report_json(report: &FineGrainedSymbolMap) -> Result<String> {
    serde_json::to_string_pretty(report)
        .map_err(|e| FbuildError::Other(format!("json serialize: {e}")))
}

/// The `--graph-*` surface exactly as the CLI parsed it.
///
/// Passed around as one value so the default-destination and the
/// `--output-dir` path share one writer, and so `symbols_cmd.rs` keeps its
/// argument list (and its LOC count) unchanged.
pub(super) struct ReportGraphFlags<'a> {
    pub(super) no_graph: bool,
    pub(super) graph_top: usize,
    pub(super) min_bytes: u64,
    pub(super) depth: &'a str,
    pub(super) fan_out: usize,
    pub(super) collapse_archive: &'a str,
    pub(super) exclude_archive: &'a str,
}

/// What [`write_report_dir`] left on disk.
pub(super) struct WrittenReport {
    /// `<dir>/report.json`.
    pub(super) json: NormalizedPath,
    /// `<dir>/report.md`.
    pub(super) markdown: NormalizedPath,
    /// How many `graphs/*.dot` sidecars were written (0 with `--no-graph`).
    pub(super) sidecar_graphs: usize,
}

/// Write `report.json` and `report.md` into `dir`, creating it when missing,
/// and a sidecar `.dot` per graph-eligible symbol unless `no_graph`.
pub(super) async fn write_report_dir(
    report: &FineGrainedSymbolMap,
    dir: &Path,
    top: usize,
    flags: &ReportGraphFlags<'_>,
) -> Result<WrittenReport> {
    std::fs::create_dir_all(dir).map_err(|e| {
        FbuildError::Io(std::io::Error::new(
            e.kind(),
            format!("create {}: {e}", dir.display()),
        ))
    })?;
    let graph_config = parse_graph_config(
        flags.depth,
        flags.fan_out,
        /*max_depth=*/ 4,
        flags.collapse_archive,
        flags.exclude_archive,
    )?;
    let json_path = dir.join("report.json");
    write_report_json(report, &json_path.to_string_lossy()).await?;
    let markdown = if flags.no_graph {
        format_markdown_report(report, top)
    } else {
        format_markdown_report_with_graphs(
            report,
            top,
            &MarkdownGraphOptions {
                enabled: true,
                graph_top: flags.graph_top,
                config: graph_config.clone(),
            },
        )
    };
    let markdown_path = dir.join("report.md");
    fbuild_core::fs::write_atomic(&markdown_path, markdown.as_bytes())
        .await
        .map_err(|e| {
            FbuildError::Io(std::io::Error::new(
                e.kind(),
                format!("write {}: {e}", markdown_path.display()),
            ))
        })?;
    let sidecar_graphs = if flags.no_graph {
        0
    } else {
        write_sidecar_dot_files(
            report,
            dir,
            &SidecarOptions {
                enabled: true,
                min_bytes: flags.min_bytes,
                config: graph_config,
            },
        )?
    };
    Ok(WrittenReport {
        json: NormalizedPath::new(json_path),
        markdown: NormalizedPath::new(markdown_path),
        sidecar_graphs,
    })
}

/// Serialize `report` to `json_path` as pretty JSON, atomically.
///
/// A missing parent is created, exactly as `--output-dir` creates the directory
/// it is handed: a destination flag must not be stricter than its sibling about
/// a parent the user named but has not made yet (FastLED/fbuild#2660 item 6).
/// `fbuild_core::fs::write_atomic` leaves that policy to the caller on purpose.
pub(super) async fn write_report_json(
    report: &FineGrainedSymbolMap,
    json_path: &str,
) -> Result<()> {
    let json = report_json(report)?;
    if let Some(parent) = Path::new(json_path).parent() {
        if !parent.as_os_str().is_empty() {
            fbuild_core::fs::create_dir_all(parent).await.map_err(|e| {
                FbuildError::Io(std::io::Error::new(
                    e.kind(),
                    format!("create {}: {e}", parent.display()),
                ))
            })?;
        }
    }
    // Atomic write — FastLED/fbuild#844 bridge pair 6 (symbol report).
    fbuild_core::fs::write_atomic(json_path, json)
        .await
        .map_err(|e| {
            FbuildError::Io(std::io::Error::new(
                e.kind(),
                format!("write {json_path}: {e}"),
            ))
        })
}

/// The report directory when the user passes neither `--json` nor
/// `--output-dir` (FastLED/fbuild#2654 phase 3).
///
/// A directory input is a project, so the report lands under its build tree —
/// `<project>/.fbuild/build/<env>/bloat-report/`, beside the artefacts it
/// describes. An ELF input keeps the report next to the ELF,
/// `<elf-parent>/bloat-report/`. The environment comes from the `-e` flag
/// when given, otherwise from the ELF's own build directory, so
/// `fbuild symbols .fbuild/build/uno/firmware.elf` still names `uno`.
pub(super) fn default_report_dir(
    input: &Path,
    elf_path: &Path,
    environment: Option<&str>,
) -> NormalizedPath {
    let input = absolute(input);
    if input.as_path().is_dir() {
        let mut dir = NormalizedPath::new(get_project_build_root(input.as_path()));
        let environment = environment.or_else(|| elf_environment(elf_path));
        if let Some(environment) = environment {
            dir = dir.join(environment);
        }
        return dir.join(REPORT_DIR_NAME);
    }
    let elf = absolute(elf_path);
    let parent = elf.as_path().parent().unwrap_or(elf.as_path());
    NormalizedPath::new(parent).join(REPORT_DIR_NAME)
}

/// Best-effort absolutize, so the paths printed on exit are stable for
/// downstream tools (`grep -E "report\.(json|md)"`) even when the input was
/// relative. `std::fs::canonicalize` is deliberately not used: it fails on a
/// path that does not exist yet, which is exactly the default directory.
fn absolute(path: &Path) -> NormalizedPath {
    if path.is_absolute() {
        return NormalizedPath::new(path);
    }
    match std::env::current_dir() {
        Ok(current) => NormalizedPath::new(current.join(path)),
        Err(_) => NormalizedPath::new(path),
    }
}

#[cfg(test)]
#[path = "bloat_report_files_tests.rs"]
mod bloat_report_files_tests;
