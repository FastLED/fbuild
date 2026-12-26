//! `fbuild symbols` — standalone fine-grained per-symbol bloat report.
//!
//! Accepts either an ELF or a project directory; runs the same
//! analysis the build orchestrator's `--symbol-analysis` flag emits,
//! but on any ELF the user points at — including one built by
//! PlatformIO or another out-of-band tool.

use std::path::Path;

use fbuild_build::symbol_analyzer::{
    MarkdownGraphOptions, SidecarOptions, format_markdown_report,
    format_markdown_report_with_graphs, format_text_report, write_sidecar_dot_files,
};
use fbuild_core::symbol_analysis::FineGrainedSymbolMap;
use fbuild_core::{FbuildError, Result};
use serde::Serialize;

use super::analysis_input::{Analysis, AnalysisInput, Tools};
use super::graph_cmd::parse_graph_config;
use crate::output;

/// Version of the JSON report. Raise it when a field changes its meaning or
/// goes away, not when one is added.
const SCHEMA_VERSION: u32 = 1;

/// The JSON report: the analysis, and what produced it.
#[derive(Serialize)]
struct JsonReport<'a> {
    schema_version: u32,
    fbuild_version: &'static str,
    tools: &'a Tools,
    #[serde(flatten)]
    report: &'a FineGrainedSymbolMap,
}

#[allow(clippy::too_many_arguments)]
#[expect(clippy::too_many_lines, reason = "baseline, zackees/ci.yml#229")]
pub async fn run_symbols(
    input: AnalysisInput,
    check: bool,
    json_out: Option<String>,
    output_dir: Option<String>,
    top: usize,
    no_graph: bool,
    graph_top: usize,
    graph_min_bytes: u64,
    graph_depth: String,
    graph_fan_out: usize,
    graph_collapse_archive: String,
    graph_exclude_archive: String,
) -> Result<()> {
    let analysis = input.analyze().await?;
    let report = &analysis.report;

    if check {
        let broken = fbuild_core::symbol_analysis::check_report(report);
        if !broken.is_empty() {
            return Err(FbuildError::BuildFailed(format!(
                "the symbol report of {} breaks {} rules:\n{}",
                report.elf_path,
                broken.len(),
                broken.join("\n")
            )));
        }
    }

    let mut wrote_anything = false;

    let json = to_json(&analysis)?;

    if let Some(json_path) = &json_out {
        if json_path == "-" {
            output::result(&json);
        } else {
            write_output(json_path, &json).await?;
            output::result(format!(
                "Wrote {} to {json_path} ({})",
                count(report),
                totals(report)
            ));
        }
        wrote_anything = true;
    }

    if let Some(dir_str) = output_dir {
        let dir = Path::new(&dir_str);
        let json_target = dir.join("report.json");
        let md_target = dir.join("report.md");
        let graph_config = parse_graph_config(
            &graph_depth,
            graph_fan_out,
            /*max_depth=*/ 4,
            &graph_collapse_archive,
            &graph_exclude_archive,
        )?;
        let md = if no_graph {
            format_markdown_report(report, top)
        } else {
            format_markdown_report_with_graphs(
                report,
                top,
                &MarkdownGraphOptions {
                    enabled: true,
                    graph_top,
                    config: graph_config.clone(),
                },
            )
        };
        write_output(&json_target, &json).await?;
        write_output(&md_target, &md).await?;
        let sidecar_count = write_sidecar_dot_files(
            report,
            dir,
            &SidecarOptions {
                enabled: !no_graph,
                min_bytes: graph_min_bytes,
                config: graph_config,
            },
        )?;
        let summary = format!(
            "Wrote {} to {} and {} ({}); {sidecar_count} sidecar graphs",
            count(report),
            json_target.display(),
            md_target.display(),
            totals(report),
        );
        if json_out.as_deref() == Some("-") {
            output::diagnostic(summary);
        } else {
            output::result(summary);
        }
        wrote_anything = true;
    }

    if !wrote_anything {
        output::result(format_text_report(report, top));
    }

    Ok(())
}

fn to_json(analysis: &Analysis) -> Result<String> {
    serde_json::to_string_pretty(&JsonReport {
        schema_version: SCHEMA_VERSION,
        fbuild_version: env!("CARGO_PKG_VERSION"),
        tools: &analysis.tools,
        report: &analysis.report,
    })
    .map_err(|e| FbuildError::Other(format!("json serialize: {e}")))
}

fn count(report: &FineGrainedSymbolMap) -> String {
    format!("{} symbols", report.symbols.len())
}

fn totals(report: &FineGrainedSymbolMap) -> String {
    format!(
        "flash={} B attributed, image_flash={} B, ram={} B, static_ram={} B",
        report.total_flash,
        report
            .image_flash
            .map_or_else(|| "?".to_string(), |b| b.to_string()),
        report.total_ram,
        report.static_ram.unwrap_or_default()
    )
}

/// Write a whole file or none, in a directory that need not exist yet.
pub(super) async fn write_output(path: impl AsRef<Path>, content: &str) -> Result<()> {
    let path = path.as_ref();
    let fail = |e: std::io::Error| {
        FbuildError::Io(std::io::Error::new(
            e.kind(),
            format!("write {}: {e}", path.display()),
        ))
    };
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent).map_err(fail)?;
    }
    // Atomic write — FastLED/fbuild#844 bridge pair 6 (symbol report).
    fbuild_core::fs::write_atomic(path, content)
        .await
        .map_err(fail)
}
