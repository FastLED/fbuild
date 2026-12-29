//! `fbuild bloat retained` — "removing X frees N bytes" (#2676).
//!
//! Runs the immediate-dominator retained-size analysis over the same typed
//! reference evidence `fbuild bloat graph` renders, so the answer is computed
//! from address-qualified edges and confirmed retention roots rather than from
//! a flat size table. The reachable share of sized bytes is printed as a
//! confidence figure: a partial reference graph is never presented as a precise
//! answer.

use std::path::Path;

use crate::output;
use fbuild_build::symbol_analyzer::{AnalyzeConfig, analyze_elf, discover_elf_in_project};
use fbuild_core::symbol_analysis::retained_analysis;
use fbuild_core::{FbuildError, Result};

use super::map_source::MapSource;
use super::symbols_cmd::resolve_tool_paths_public;

#[allow(clippy::too_many_arguments)]
pub async fn run_bloat_retained(
    input: String,
    top: usize,
    json: bool,
    map: MapSource,
    nm: Option<String>,
    cppfilt: Option<String>,
    build_info: Option<String>,
) -> Result<()> {
    let input_path = Path::new(&input);
    if !input_path.exists() {
        return Err(FbuildError::BuildFailed(format!(
            "input not found: {input}"
        )));
    }
    let elf_path = if input_path.is_dir() {
        discover_elf_in_project(input_path)
            .ok_or_else(|| FbuildError::BuildFailed(format!("no ELF found under {input}")))?
    } else {
        input_path.to_path_buf()
    };

    let (nm_path, cppfilt_path, objdump_path) = resolve_tool_paths_public(
        &elf_path,
        nm.as_deref(),
        cppfilt.as_deref(),
        build_info.as_deref(),
    )
    .await?;

    let map_path = map.resolve(&elf_path);
    let cfg = AnalyzeConfig {
        elf_path: &elf_path,
        map_path: map_path.as_deref(),
        nm_path: nm_path.as_deref(),
        cppfilt_path: cppfilt_path.as_deref(),
        objdump_path: objdump_path.as_deref(),
    };
    let report = analyze_elf(cfg).await?;

    // A degradation changes the confidence figure, so it may not be silent.
    for warning in &report.warnings {
        output::visible_warning(warning);
    }

    let retained = retained_analysis(&report, top);
    if json {
        let rendered = serde_json::to_string_pretty(&retained)
            .map_err(|e| FbuildError::Other(format!("json serialize: {e}")))?;
        output::result(rendered);
    } else {
        output::result(retained.text().trim_end_matches('\n'));
    }
    Ok(())
}
