//! What `fbuild symbols` and `fbuild bloat graph|lookup` analyze: the ELF, its
//! map and the toolchain, chosen in the same way by all of them.
//!
//! `c++filt` and `objdump` come from the first of these that has them:
//!   1. `--cppfilt`, and the siblings of `--nm`.
//!   2. The ELF's environment in `--build-info <file>`, or in the nearest
//!      `build_info.json` or `build_info_<env>.json` above the ELF.
//!   3. The siblings of the `nm` on PATH.

use std::path::Path;

use fbuild_build::build_info::sibling_tool;
use fbuild_build::symbol_analyzer::{
    AnalyzeConfig, BuildInfoFile, analyze_elf, find_build_info, find_project_elf,
};
use fbuild_core::path::NormalizedPath;
use fbuild_core::symbol_analysis::FineGrainedSymbolMap;
use fbuild_core::{FbuildError, Result};
use serde::Serialize;

use super::map_source::MapSource;
use crate::output;

#[derive(Debug, Clone, clap::Args)]
pub struct AnalysisInput {
    /// ELF file or project directory.
    #[arg(default_value = ".")]
    input: String,
    /// The environment to analyze, when the project has several.
    #[arg(short = 'e', long)]
    environment: Option<String>,
    #[command(flatten)]
    map: MapSource,
    /// List the symbols with this `nm` (e.g. `xtensa-esp32s3-elf-nm`) instead
    /// of reading them from the ELF. Its sibling `c++filt` and `objdump` are
    /// used too, before those named in `build_info.json`.
    #[arg(long)]
    nm: Option<String>,
    /// The `c++filt` to demangle names with.
    #[arg(long = "cppfilt")]
    cppfilt: Option<String>,
    /// The `build_info.json` or `build_info_<env>.json` with the toolchain's
    /// paths. The nearest one above the ELF is used if omitted.
    #[arg(long = "build-info")]
    build_info: Option<String>,
}

/// The programs the analysis ran.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize)]
pub struct Tools {
    /// Only with `--nm`; without it the symbols are read from the ELF.
    pub nm: Option<NormalizedPath>,
    pub cppfilt: Option<NormalizedPath>,
    pub objdump: Option<NormalizedPath>,
}

pub struct Analysis {
    pub report: FineGrainedSymbolMap,
    pub tools: Tools,
}

impl AnalysisInput {
    pub async fn analyze(&self) -> Result<Analysis> {
        let (elf, environment) = self.resolve_elf().await?;
        let (tools, notes) = self.resolve_tools(&elf, environment.as_deref()).await?;
        for note in notes {
            output::diagnostic(note);
        }
        let map_path = self.map.resolve(&elf);
        let report = analyze_elf(AnalyzeConfig {
            elf_path: &elf,
            map_path: map_path.as_deref(),
            nm_path: tools.nm.as_deref(),
            cppfilt_path: tools.cppfilt.as_deref(),
            objdump_path: tools.objdump.as_deref(),
        })
        .await?;
        for warning in &report.warnings {
            output::visible_warning(warning);
        }
        Ok(Analysis { report, tools })
    }

    async fn resolve_elf(&self) -> Result<(NormalizedPath, Option<String>)> {
        let input = Path::new(&self.input);
        if input.is_dir() {
            let found = find_project_elf(input, self.environment.as_deref()).await?;
            for note in found.notes {
                output::diagnostic(note);
            }
            Ok((found.elf, found.environment))
        } else if input.exists() {
            Ok((NormalizedPath::new(input), self.environment.clone()))
        } else {
            Err(FbuildError::BuildFailed(format!(
                "input not found: {}",
                self.input
            )))
        }
    }

    /// The tools, and what to tell the user about them.
    async fn resolve_tools(
        &self,
        elf: &Path,
        environment: Option<&str>,
    ) -> Result<(Tools, Vec<String>)> {
        let nm = given("--nm", self.nm.as_deref())?;
        let mut cppfilt = given("--cppfilt", self.cppfilt.as_deref())?;
        let mut objdump = None;
        let mut notes = Vec::new();
        // Names the directory and prefix of the toolchain; it is not run.
        let mut toolchain_nm = nm.clone();

        // `--nm` selects a whole toolchain.
        let file = match (&nm, &self.build_info) {
            (Some(_), _) => None,
            (None, Some(file)) => Some(NormalizedPath::new(file)),
            (None, None) => find_build_info(elf, environment)?,
        };
        if let Some(file) = &file {
            let info = BuildInfoFile::read(file).await?;
            let (env, note) = info.environment_of(elf, environment).await?;
            notes.extend(note);
            toolchain_nm = env.tool("nm");
            let mut named = |name| {
                let path = env.tool(name)?;
                if path.exists() {
                    return Some(path);
                }
                notes.push(format!(
                    "WARNING: {name} is not at {path}, where {file} says it is"
                ));
                None
            };
            if cppfilt.is_none() {
                cppfilt = named("c++filt");
            }
            objdump = named("objdump");
        } else if nm.is_none() {
            toolchain_nm = nm_on_path();
            if let Some(nm) = &toolchain_nm {
                notes.push(format!(
                    "note: no build_info.json above {}; using the tools beside {nm}, found on PATH",
                    elf.display()
                ));
            }
        }

        let sibling = |name| {
            let tool = sibling_tool(toolchain_nm.as_ref()?, "nm", name);
            tool.exists().then(|| NormalizedPath::new(tool))
        };
        let tools = Tools {
            nm,
            cppfilt: cppfilt.or_else(|| sibling("c++filt")),
            objdump: objdump.or_else(|| sibling("objdump")),
        };
        Ok((tools, notes))
    }
}

/// A tool from the command line; it must exist.
fn given(flag: &str, path: Option<&str>) -> Result<Option<NormalizedPath>> {
    match path.map(NormalizedPath::new) {
        Some(path) if !path.exists() => Err(FbuildError::BuildFailed(format!(
            "{flag}: there is no {path}"
        ))),
        path => Ok(path),
    }
}

fn nm_on_path() -> Option<NormalizedPath> {
    let path = std::env::var_os("PATH")?;
    fbuild_core::platform::executable::find_tool_on_paths(std::env::split_paths(&path), "nm")
}

#[cfg(test)]
#[path = "analysis_input_tests.rs"]
mod tests;
