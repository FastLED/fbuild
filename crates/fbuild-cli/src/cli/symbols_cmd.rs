//! `fbuild symbols` — standalone fine-grained per-symbol bloat report.
//!
//! Accepts either an ELF or a project directory; runs the same
//! analysis the build orchestrator's `--symbol-analysis` flag emits,
//! but on any ELF the user points at — including one built by
//! PlatformIO or another out-of-band tool.
//!
//! Toolchain resolution (see #428):
//!   1. `--nm` / `--cppfilt` CLI flags (user wins).
//!   2. `--build-info <path>` if provided — `nm_path` / `cppfilt_path`
//!      or PlatformIO aliases read from that file.
//!   3. Auto-discovery: walk up from the ELF directory looking for
//!      `build_info.json` or `build_info_<env>.json`.
//!   4. PATH-based lookup of `nm`, with `c++filt` derived by stem.
//!
//! The symbols themselves come from the ELF's own symbol table; `nm` is run
//! only when `--nm` names one (FastLED/fbuild#2686). Every `nm` path resolved
//! here is therefore a *hint* that says which toolchain is in play, so
//! `c++filt` / `objdump` can be found beside it — a stale or missing hint is
//! reported, never an error, and the report is the same either way.
//!
//! `--max-image-flash` / `--max-image-ram` turn the report into a size gate:
//! the two section-header measurements are compared against the budgets and a
//! violation exits non-zero (FastLED/fbuild#2661). The report itself is still
//! printed/written first, so a red run carries its artifact.

use std::path::{Path, PathBuf};

use crate::output;
use fbuild_build::symbol_analyzer::{
    AnalyzeConfig, analyze_elf, derive_cppfilt_path, discover_elf_in_project_for_environment,
    format_text_report,
};
use fbuild_core::{FbuildError, Result};

use super::args::{
    BLOAT_SUBCOMMANDS, SYMBOLS_GRAPH_COLLAPSE_DEFAULT, SYMBOLS_GRAPH_DEPTH_DEFAULT,
    SYMBOLS_GRAPH_EXCLUDE_DEFAULT, SYMBOLS_GRAPH_FAN_OUT_DEFAULT, SYMBOLS_GRAPH_MIN_BYTES_DEFAULT,
    SYMBOLS_GRAPH_TOP_DEFAULT, SYMBOLS_TOP_DEFAULT,
};
use super::bloat_budget::check_budgets;
use super::map_source::MapSource;

use fbuild_core::path::NormalizedPath;

use super::symbols_metadata::{discover_tool_metadata, read_tool_metadata};

use super::bloat_report_files::{
    ReportGraphFlags, ReportTools, default_report_dir, report_json, write_report_dir,
    write_report_json, writes_to_stdout,
};

/// `fbuild bloat <input>` — the report shorthand (FastLED/fbuild#2654).
///
/// `docs/symbols.md` calls `fbuild bloat .` the sanctioned command for a
/// bloat audit, so the parent command has to run the report with no nested
/// subcommand, not just `graph` / `lookup`. The defaults are the very
/// constants `fbuild symbols` declares as its clap defaults; the richer
/// flag surface (`--json`, `--output-dir`, the graph options) stays on
/// `fbuild symbols`.
pub async fn run_bloat_report(input: Option<String>, environment: Option<String>) -> Result<()> {
    let input = input.ok_or_else(|| {
        FbuildError::BuildFailed(format!(
            "fbuild bloat: pass an ELF file or project directory (`fbuild bloat .`), \
             or one of the subcommands: {}",
            BLOAT_SUBCOMMANDS.join(", ")
        ))
    })?;
    run_symbols(
        input,
        environment,
        MapSource::default(),
        None,
        None,
        None,
        false,
        None,
        None,
        SYMBOLS_TOP_DEFAULT,
        false,
        SYMBOLS_GRAPH_TOP_DEFAULT,
        SYMBOLS_GRAPH_MIN_BYTES_DEFAULT,
        SYMBOLS_GRAPH_DEPTH_DEFAULT.to_string(),
        SYMBOLS_GRAPH_FAN_OUT_DEFAULT,
        SYMBOLS_GRAPH_COLLAPSE_DEFAULT.to_string(),
        SYMBOLS_GRAPH_EXCLUDE_DEFAULT.to_string(),
        None,
        None,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
#[expect(clippy::too_many_lines, reason = "baseline, zackees/ci.yml#229")]
pub async fn run_symbols(
    input: String,
    environment: Option<String>,
    map: MapSource,
    nm: Option<String>,
    cppfilt: Option<String>,
    build_info: Option<String>,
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
    max_image_flash: Option<u64>,
    max_image_ram: Option<u64>,
) -> Result<()> {
    let input_path = PathBuf::from(&input);
    if !input_path.exists() {
        return Err(FbuildError::BuildFailed(format!(
            "input not found: {}",
            input_path.display()
        )));
    }

    let elf_path = resolve_elf(&input_path, environment.as_deref())?;

    let tool_paths = ToolPaths::resolve(
        &elf_path,
        nm.as_deref(),
        cppfilt.as_deref(),
        build_info.as_deref(),
        environment.as_deref(),
    )
    .await?;
    warn_stale_cppfilt(&tool_paths);
    let nm_path = external_nm(nm.as_deref())?;
    if let Some(stale) = &tool_paths.stale_nm {
        output::visible_warning(format!(
            "symbols: build_info nm_path {} does not exist; the symbol table is read from the ELF, so nothing was run (pass --nm to run one)",
            stale.display()
        ));
    }

    let map_path_owned = map.resolve(&elf_path);
    let map_path_ref: Option<&Path> = map_path_owned.as_deref();

    let cfg = AnalyzeConfig {
        elf_path: &elf_path,
        map_path: map_path_ref,
        nm_path: nm_path.as_deref(),
        cppfilt_path: tool_paths.cppfilt.as_deref(),
        objdump_path: tool_paths.objdump.as_deref(),
    };

    let tools = ReportTools::of(&cfg);
    let report = analyze_elf(cfg).await?;

    // A degradation changes the numbers below, so it may not be silent: stderr
    // carries it and stdout keeps the report alone (FastLED/fbuild#2680).
    for warning in &report.warnings {
        output::visible_warning(warning);
    }

    // A budget that has nothing to measure is an error here, before any work
    // is spent printing a report nobody can trust (#2661).
    let budget_violations = check_budgets(
        report.image_flash,
        report.static_ram,
        max_image_flash,
        max_image_ram,
    )?;

    if check {
        let broken = fbuild_core::symbol_analysis::check_report(&report);
        if !broken.is_empty() {
            return Err(FbuildError::BuildFailed(format!(
                "the symbol report of {} breaks {} rules:\n{}",
                elf_path.display(),
                broken.len(),
                broken.join("\n")
            )));
        }
    }

    let mut wrote_anything = false;

    if let Some(json_path) = json_out {
        // `--json -` names stdout, not a file called `-`: the document lands on
        // stdout alone so a pipeline can parse it (FastLED/fbuild#2660 item 5).
        // The symbol count would pollute that stream, so stdout mode says
        // nothing else.
        if writes_to_stdout(&json_path) {
            output::result(report_json(&report, &tools)?);
        } else {
            write_report_json(&report, &json_path, &tools).await?;
            output::result(format!(
                "Wrote {} symbols to {} (flash={} B attributed, image_flash={} B, ram={} B, static_ram={} B)",
                report.symbols.len(),
                json_path,
                report.total_flash,
                report
                    .image_flash
                    .map_or_else(|| "?".to_string(), |b| b.to_string()),
                report.total_ram,
                report.static_ram.unwrap_or_default()
            ));
        }
        wrote_anything = true;
    }

    // The `--graph-*` surface, resolved once for whichever destination wins.
    let graph_flags = ReportGraphFlags {
        no_graph,
        graph_top,
        min_bytes: graph_min_bytes,
        depth: &graph_depth,
        fan_out: graph_fan_out,
        collapse_archive: &graph_collapse_archive,
        exclude_archive: &graph_exclude_archive,
    };

    if let Some(dir_str) = output_dir {
        let written =
            write_report_dir(&report, Path::new(&dir_str), top, &graph_flags, &tools).await?;
        output::result(format!(
            "Wrote {} symbols to {} and {} (flash={} B attributed, image_flash={} B, ram={} B, static_ram={} B); {} sidecar graphs",
            report.symbols.len(),
            written.json,
            written.markdown,
            report.total_flash,
            report
                .image_flash
                .map_or_else(|| "?".to_string(), |b| b.to_string()),
            report.total_ram,
            report.static_ram.unwrap_or_default(),
            written.sidecar_graphs,
        ));
        wrote_anything = true;
    }

    // Neither `--json` nor `--output-dir`: the report still lands on disk, in
    // the default directory, so a later tool can pick it up by path — and the
    // text table stays on stdout for the human reading it (FastLED/fbuild#2654,
    // phase 3 of #434 / #439).
    if !wrote_anything {
        let dir = default_report_dir(&input_path, &elf_path, environment.as_deref());
        let written = write_report_dir(&report, dir.as_path(), top, &graph_flags, &tools).await?;
        output::result(format_text_report(&report, top));
        output::result(format!(
            "Wrote {} symbols to the default report directory (flash={} B attributed, image_flash={} B, ram={} B, static_ram={} B); {} sidecar graphs\nWritten to:\n  {}\n  {}",
            report.symbols.len(),
            report.total_flash,
            report
                .image_flash
                .map_or_else(|| "?".to_string(), |b| b.to_string()),
            report.total_ram,
            report.static_ram.unwrap_or_default(),
            written.sidecar_graphs,
            written.json,
            written.markdown,
        ));
    }

    if !budget_violations.is_empty() {
        let lines: Vec<String> = budget_violations.iter().map(|v| v.describe()).collect();
        return Err(FbuildError::BuildFailed(format!(
            "over the image size budget ({} violation(s)):\n{}",
            lines.len(),
            lines.join("\n")
        )));
    }

    Ok(())
}

/// Map the CLI input (either an ELF file or a project directory) to
/// an ELF path. Directory inputs go through
/// `discover_elf_in_project` which honours build_info.json,
/// `.fbuild/build/*/firmware.elf`, `.pio/build/*/firmware.elf`, and
/// loose `.elf` files directly inside the directory.
fn resolve_elf(input: &Path, environment: Option<&str>) -> Result<PathBuf> {
    if input.is_dir() {
        discover_elf_in_project_for_environment(input, environment).ok_or_else(|| {
            let scoped = environment
                .map(|env| format!(" for environment '{env}'"))
                .unwrap_or_default();
            FbuildError::BuildFailed(format!(
                "no ELF found under {}{scoped} (looked for build_info.json's prog_path, \
                 {}/{}/**/firmware.elf, .pio/build/**/firmware.elf, and *.elf at \
                 top level)",
                input.display(),
                fbuild_paths::FBUILD_DIR_NAME,
                fbuild_paths::BUILD_DIR_NAME
            ))
        })
    } else {
        Ok(input.to_path_buf())
    }
}

/// The `nm` to run instead of reading the ELF's symbol table: only the one
/// given with `--nm` (FastLED/fbuild#2686).
fn external_nm(nm: Option<&str>) -> Result<Option<PathBuf>> {
    match nm.map(PathBuf::from) {
        Some(path) if !path.exists() => Err(FbuildError::BuildFailed(format!(
            "nm not found at {}; without --nm, fbuild reads the symbols itself",
            path.display()
        ))),
        path => Ok(path),
    }
}

/// `nm` among `entries` (a PATH, usually), as the hint for where the other
/// tools are. Not finding one is not an error: no `nm` is run without `--nm`
/// (FastLED/fbuild#2686).
pub(super) fn find_nm_in(entries: impl IntoIterator<Item = PathBuf>) -> PathBuf {
    fbuild_core::platform::executable::find_tool_on_paths(entries, "nm")
        .map_or_else(|| PathBuf::from("nm"), |found| found.into_path_buf())
}

/// `nm` on PATH, as the hint for where the other tools are.
fn find_nm_on_path() -> PathBuf {
    find_nm_in(
        std::env::var_os("PATH")
            .map(|path| std::env::split_paths(&path).collect::<Vec<_>>())
            .into_iter()
            .flatten(),
    )
}

/// Resolved toolchain paths for the symbol analyzer.
struct ToolPaths {
    /// Names the directory and prefix of the toolchain. It is not run, and may
    /// not exist.
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "tests check which toolchain won")
    )]
    nm: PathBuf,
    cppfilt: Option<PathBuf>,
    /// The `nm_path` build metadata named that is not on disk. It is a hint
    /// only, so it cannot abort the report — naming it lets the CLI say the
    /// stale path was ignored (FastLED/fbuild#2686).
    stale_nm: Option<PathBuf>,
    /// The `cppfilt_path` build metadata named that is not on disk (#2660 item 4).
    stale_cppfilt: Option<PathBuf>,
    /// `objdump`, when discoverable. Populated from build_info.json
    /// (`objdump_path`) or by deriving it from the nm path using the
    /// GCC cross-tool naming convention. `None` when neither path
    /// can be found — the analyzer falls back to an empty
    /// `references_to` (instruction references are unavailable; map
    /// object references are unaffected).
    objdump: Option<PathBuf>,
}

impl ToolPaths {
    /// Resolve `nm` / `c++filt` / `objdump` using the precedence
    /// documented in the module header. `build_info_arg` is the
    /// explicit `--build-info` path; when absent, walk up from
    /// `elf_path`.
    async fn resolve(
        elf_path: &Path,
        nm: Option<&str>,
        cppfilt: Option<&str>,
        build_info_arg: Option<&str>,
        environment: Option<&str>,
    ) -> Result<Self> {
        let build_info_path = match build_info_arg {
            Some(path) => Some(NormalizedPath::new(path)),
            None if nm.is_some() => None,
            None => discover_tool_metadata(elf_path)?,
        };
        let (bi_nm, bi_cppfilt, bi_objdump) = match build_info_path {
            Some(path) => {
                let info = read_tool_metadata(path.as_path(), elf_path, environment).await?;
                tracing::info!(
                    "symbols: read toolchain paths from {}",
                    path.as_path().display()
                );
                (
                    info.tool("nm", &info.nm_path),
                    info.tool("c++filt", &info.cppfilt_path),
                    info.tool("objdump", &info.objdump_path),
                )
            }
            None => (None, None, None),
        };
        let explicit_nm = nm.is_some();

        let nm = match nm {
            Some(p) => PathBuf::from(p),
            None => match bi_nm.as_ref() {
                Some(p) => p.as_path().to_path_buf(),
                None => find_nm_on_path(),
            },
        };
        // A stale `nm_path` is the toolchain cache moving, not a broken ELF:
        // nothing runs `nm` here, so the report cannot change (FastLED/fbuild#2686).
        let stale_nm = (!explicit_nm && bi_nm.is_some() && !nm.exists()).then(|| nm.clone());

        // A stale `cppfilt_path` must not shadow the resolved `nm`'s sibling (#2686).
        let named = (if explicit_nm || cppfilt.is_some() {
            None
        } else {
            bi_cppfilt
        })
        .map(|path| path.into_path_buf());
        let stale_cppfilt = named.as_ref().filter(|path| !path.exists()).cloned();
        let cppfilt = match cppfilt {
            Some(p) => Some(PathBuf::from(p)),
            None => named.filter(|path| path.exists()).or_else(|| {
                let derived = derive_cppfilt_path(&nm);
                derived.exists().then_some(derived)
            }),
        };

        // objdump: prefer build_info, else derive from nm using the
        // GCC cross-tool prefix (`<prefix>-nm` → `<prefix>-objdump`).
        // Same prefix-replacement strategy `derive_cppfilt_path`
        // uses; inlined here to keep symbol_analyzer's public surface
        // minimal — objdump derivation isn't useful outside this CLI.
        let objdump = if explicit_nm {
            derive_sibling_tool(&nm, "objdump")
        } else {
            bi_objdump
                .map(NormalizedPath::into_path_buf)
                .or_else(|| derive_sibling_tool(&nm, "objdump"))
        };

        Ok(Self {
            nm,
            cppfilt,
            objdump,
            stale_nm,
            stale_cppfilt,
        })
    }
}

/// Says that a `cppfilt_path` build metadata holds is not on disk, and what
/// demangled the names instead (FastLED/fbuild#2660 item 4).
fn warn_stale_cppfilt(tools: &ToolPaths) {
    let Some(stale) = tools.stale_cppfilt.as_ref() else {
        return;
    };
    let used = match tools.cppfilt.as_ref() {
        Some(path) => format!("using {} instead", path.display()),
        None => "names come from the built-in demangler (pass --cppfilt to run one)".to_string(),
    };
    output::visible_warning(format!(
        "symbols: build_info cppfilt_path {} does not exist; {used}",
        stale.display()
    ));
}

/// Replace the `nm` suffix on the file stem with `target` (e.g.
/// `arm-none-eabi-nm` → `arm-none-eabi-objdump`). Returns `None`
/// when the result doesn't exist on disk — caller treats absent as
/// "skip the feature", not as an error.
fn derive_sibling_tool(nm_path: &Path, target: &str) -> Option<PathBuf> {
    let parent = nm_path.parent().unwrap_or(Path::new("."));
    let stem = nm_path
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_default();
    let ext = nm_path
        .extension()
        .map(|e| e.to_string_lossy().to_string())
        .unwrap_or_default();
    let new_stem = if let Some(prefix) = stem.strip_suffix("nm") {
        format!("{prefix}{target}")
    } else {
        target.to_string()
    };
    let candidate = if ext.is_empty() {
        parent.join(new_stem)
    } else {
        parent.join(format!("{new_stem}.{ext}"))
    };
    if candidate.exists() {
        Some(candidate)
    } else {
        None
    }
}

/// Public wrapper around the internal toolchain resolver — used by
/// `fbuild bloat graph` (`graph_cmd.rs`) so it shares the exact
/// `--nm` / `--cppfilt` / `--build-info` resolution semantics as
/// `fbuild symbols`. Returns `(nm given with --nm, optional_cppfilt_path,
/// optional_objdump_path)` — the third field added in #471 carries
/// the objdump used to populate per-symbol forward refs
/// (`references_to`). Callers that don't care about forward graphs
/// can discard the third field.
pub async fn resolve_tool_paths_public(
    elf_path: &Path,
    nm: Option<&str>,
    cppfilt: Option<&str>,
    build_info_arg: Option<&str>,
) -> Result<(Option<PathBuf>, Option<PathBuf>, Option<PathBuf>)> {
    let resolved = ToolPaths::resolve(elf_path, nm, cppfilt, build_info_arg, None).await?;
    warn_stale_cppfilt(&resolved);
    Ok((external_nm(nm)?, resolved.cppfilt, resolved.objdump))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::symbols_metadata::elf_environment;
    use fbuild_build::build_info::{BuildInfo, emit_build_info};

    fn dummy_build_info(nm: &str, cppfilt: &str) -> BuildInfo {
        // size_path drives the four derived tool paths; pretend size has
        // a name that won't match anything on disk so derivation alone
        // doesn't fool the test — we explicitly override nm/cppfilt below.
        let mut info = BuildInfo::new(
            Path::new("/build/firmware.elf"),
            Some(Path::new("/bin/gcc")),
            Some(Path::new("/bin/g++")),
            None,
            None,
            Path::new("/bin/size"),
            vec![],
            vec![],
            vec![],
            vec![],
            "test".to_string(),
            "test".to_string(),
            "test".to_string(),
        );
        info.nm_path = fbuild_core::path::NormalizedPath::new(nm);
        info.cppfilt_path = fbuild_core::path::NormalizedPath::new(cppfilt);
        info
    }

    /// #428: when `build_info.json` lives near the ELF and carries
    /// `nm_path`, the symbols CLI must pick it up automatically.
    #[tokio::test(flavor = "multi_thread")]
    async fn resolve_reads_nm_from_build_info_auto_discovery() {
        let tmp = tempfile::TempDir::new().unwrap();
        let project = tmp.path();
        let build_dir = fbuild_paths::get_project_fbuild_dir(project)
            .join(fbuild_paths::BUILD_DIR_NAME)
            .join("uno");
        std::fs::create_dir_all(&build_dir).unwrap();
        let elf = build_dir.join("firmware.elf");
        std::fs::write(&elf, b"\x7fELF").unwrap();

        // We point nm_path at a file that actually exists on disk so the
        // resolver doesn't later trip the existence check.
        let nm_file = project.join("fake-nm");
        std::fs::write(&nm_file, b"#!/bin/false\n").unwrap();
        let info = dummy_build_info(&nm_file.to_string_lossy(), "");
        emit_build_info(project, "uno", &info).unwrap();

        let tools = ToolPaths::resolve(&elf, None, None, None, None)
            .await
            .unwrap();
        assert_eq!(tools.nm, nm_file);
    }

    /// Explicit `--nm` overrides whatever build_info.json says.
    #[tokio::test(flavor = "multi_thread")]
    async fn resolve_explicit_nm_wins_over_build_info() {
        let tmp = tempfile::TempDir::new().unwrap();
        let project = tmp.path();
        let elf = project.join("firmware.elf");
        std::fs::write(&elf, b"\x7fELF").unwrap();

        // build_info points at one nm…
        let bi_nm = project.join("from-buildinfo");
        std::fs::write(&bi_nm, b"x").unwrap();
        let info = dummy_build_info(&bi_nm.to_string_lossy(), "");
        emit_build_info(project, "uno", &info).unwrap();

        // …user overrides with --nm pointing at a different one.
        let cli_nm = project.join("from-cli");
        std::fs::write(&cli_nm, b"x").unwrap();

        let tools = ToolPaths::resolve(&elf, Some(cli_nm.to_str().unwrap()), None, None, None)
            .await
            .unwrap();
        assert_eq!(tools.nm, cli_nm);
    }

    /// `--build-info <path>` is honoured even when the ELF isn't under
    /// the project containing build_info.json.
    #[tokio::test(flavor = "multi_thread")]
    async fn resolve_explicit_build_info_path_is_honoured() {
        let tmp = tempfile::TempDir::new().unwrap();
        let elf = tmp.path().join("firmware.elf");
        std::fs::write(&elf, b"\x7fELF").unwrap();

        let bi_dir = tmp.path().join("elsewhere");
        std::fs::create_dir_all(&bi_dir).unwrap();
        let nm_file = bi_dir.join("nm-from-explicit");
        std::fs::write(&nm_file, b"x").unwrap();
        let info = dummy_build_info(&nm_file.to_string_lossy(), "");
        emit_build_info(&bi_dir, "uno", &info).unwrap();

        let bi_path = bi_dir.join("build_info.json");
        let tools = ToolPaths::resolve(&elf, None, None, Some(bi_path.to_str().unwrap()), None)
            .await
            .unwrap();
        assert_eq!(tools.nm, nm_file);
    }
    /// #2686: an explicit `--nm` has to exist, but the default route never
    /// needs one, and PATH is a hint that may find nothing.
    #[test]
    fn a_missing_explicit_nm_is_an_error_and_no_nm_is_not() {
        assert!(external_nm(Some("/nonexistent/toolchain/nm")).is_err());
        assert!(external_nm(None).unwrap().is_none());
        assert_eq!(find_nm_in(std::iter::empty()), PathBuf::from("nm"));
    }

    /// #2686: metadata that names no `nm` is not an error -- the ELF is read.
    #[tokio::test(flavor = "multi_thread")]
    async fn resolve_tolerates_metadata_without_nm() {
        let tmp = tempfile::TempDir::new().unwrap();
        let elf = tmp.path().join("firmware.elf");
        std::fs::write(&elf, b"elf").unwrap();
        let metadata = tmp.path().join("build_info.json");
        std::fs::write(
            &metadata,
            br#"{"uno":{"aliases":{"objdump":"/target/avr-objdump"}}}"#,
        )
        .unwrap();
        let tools = ToolPaths::resolve(&elf, None, None, Some(metadata.to_str().unwrap()), None)
            .await
            .unwrap();
        assert!(tools.stale_nm.is_none());
        assert_eq!(tools.objdump, Some(PathBuf::from("/target/avr-objdump")));
    }

    /// #2686: a `nm_path` the toolchain cache no longer holds is reported, not
    /// fatal -- it is a hint, and nothing runs it.
    #[tokio::test(flavor = "multi_thread")]
    async fn resolve_reports_a_stale_metadata_nm_without_aborting() {
        let tmp = tempfile::TempDir::new().unwrap();
        let elf = tmp.path().join("firmware.elf");
        std::fs::write(&elf, b"elf").unwrap();
        let stale = tmp.path().join("gone/toolchain/nm");
        let info = dummy_build_info(&stale.to_string_lossy(), "");
        emit_build_info(tmp.path(), "uno", &info).unwrap();

        let tools = ToolPaths::resolve(&elf, None, None, None, None)
            .await
            .unwrap();
        assert_eq!(tools.nm, stale);
        assert_eq!(tools.stale_nm, Some(stale));
    }

    #[tokio::test]
    async fn resolve_partial_aliases_and_matching_environment() {
        let tmp = tempfile::TempDir::new().unwrap();
        let elf = tmp.path().join(".pio/build/uno/firmware.elf");
        let metadata = tmp.path().join("build_info.json");
        std::fs::write(&metadata, serde_json::to_vec(&serde_json::json!({
            "uno": {"aliases": {"nm": "/target/avr-nm", "c++filt": "/target/avr-c++filt", "objdump": "/target/avr-objdump"}},
            "esp": {"aliases": {"nm": "/target/xtensa-nm"}}
        })).unwrap()).unwrap();
        let tools = ToolPaths::resolve(&elf, None, None, Some(metadata.to_str().unwrap()), None)
            .await
            .unwrap();
        assert_eq!(tools.nm, PathBuf::from("/target/avr-nm"));
        assert_eq!(tools.objdump, Some(PathBuf::from("/target/avr-objdump")));
        // A `c++filt` that is gone is a stale hint, never the demangler (#2660 item 4).
        assert_eq!(
            tools.stale_cppfilt,
            Some(PathBuf::from("/target/avr-c++filt"))
        );
        // A sole environment is unambiguous even when the ELF carries no
        // matching `<env>` segment (FastLED/fbuild#2660 item 1): use it and
        // say so, rather than rejecting the only answer the file offers.
        std::fs::write(&metadata, br#"{"esp":{"aliases":{"nm":"xtensa-nm"}}}"#).unwrap();
        let tools = ToolPaths::resolve(&elf, None, None, Some(metadata.to_str().unwrap()), None)
            .await
            .unwrap();
        assert_eq!(tools.nm, PathBuf::from("xtensa-nm"));
    }

    #[tokio::test]
    async fn resolve_nested_release_metadata_environment() {
        let tmp = tempfile::TempDir::new().unwrap();
        let elf = tmp
            .path()
            .join(fbuild_paths::FBUILD_DIR_NAME)
            .join(fbuild_paths::BUILD_DIR_NAME)
            .join("uno/release/firmware.elf");
        let metadata = tmp.path().join("build_info.json");
        std::fs::write(
            &metadata,
            br#"{"esp":{"aliases":{"nm":"xtensa-nm"}},"uno":{"aliases":{"nm":"avr-nm"}}}"#,
        )
        .unwrap();
        let tools = ToolPaths::resolve(&elf, None, None, Some(metadata.to_str().unwrap()), None)
            .await
            .unwrap();
        assert_eq!(tools.nm, PathBuf::from("avr-nm"));
    }

    #[tokio::test]
    async fn resolve_metadata_matches_image_linked_beside_the_elf() {
        // FastLED/fbuild#2614: `prog_path` names the flashable image and the
        // ELF sits in `build/release/`, so `release` is not an environment.
        let tmp = tempfile::TempDir::new().unwrap();
        let dir = tmp
            .path()
            .join(fbuild_paths::FBUILD_DIR_NAME)
            .join(fbuild_paths::BUILD_DIR_NAME)
            .join("release");
        std::fs::create_dir_all(&dir).unwrap();
        let elf = dir.join("firmware.elf");
        std::fs::write(&elf, b"elf").unwrap();
        let metadata = tmp.path().join("build_info.json");
        let uno = serde_json::json!({
            "prog_path": dir.join("firmware.hex"),
            "aliases": {"nm": "avr-nm"}
        });
        let write = |envs: serde_json::Value| {
            std::fs::write(&metadata, serde_json::to_vec(&envs).unwrap()).unwrap();
        };

        write(serde_json::json!({"uno": uno}));
        let tools = ToolPaths::resolve(&elf, None, None, Some(metadata.to_str().unwrap()), None)
            .await
            .unwrap();
        assert_eq!(tools.nm, PathBuf::from("avr-nm"));

        write(serde_json::json!({
            "uno": uno,
            "esp": {
                "prog_path": tmp.path().join("other/firmware.bin"),
                "aliases": {"nm": "xtensa-nm"}
            }
        }));
        let tools = ToolPaths::resolve(&elf, None, None, Some(metadata.to_str().unwrap()), None)
            .await
            .unwrap();
        assert_eq!(tools.nm, PathBuf::from("avr-nm"));
    }

    #[tokio::test]
    async fn resolve_metadata_selects_matching_program_path() {
        let tmp = tempfile::TempDir::new().unwrap();
        let elf = tmp.path().join("firmware.elf");
        let metadata = tmp.path().join("build_info.json");
        std::fs::write(
            &metadata,
            serde_json::to_vec(&serde_json::json!({
                "uno": {"prog_path": elf, "aliases": {"nm": "avr-nm"}},
                "esp": {"prog_path": "other.elf", "aliases": {"nm": "xtensa-nm"}}
            }))
            .unwrap(),
        )
        .unwrap();
        let tools = ToolPaths::resolve(&elf, None, None, Some(metadata.to_str().unwrap()), None)
            .await
            .unwrap();
        assert_eq!(tools.nm, PathBuf::from("avr-nm"));
        std::fs::write(
            &metadata,
            serde_json::to_vec(&serde_json::json!({
                "uno": {"prog_path": elf, "aliases": {"nm": "avr-nm"}},
                "esp": {"prog_path": elf, "aliases": {"nm": "xtensa-nm"}}
            }))
            .unwrap(),
        )
        .unwrap();
        assert!(
            ToolPaths::resolve(&elf, None, None, Some(metadata.to_str().unwrap()), None)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn resolve_metadata_matches_symlink_program_path() {
        let tmp = tempfile::TempDir::new().unwrap();
        let elf = tmp.path().join("firmware.elf");
        std::fs::write(&elf, b"fixture").unwrap();
        let alias = tmp.path().join("firmware-alias.elf");
        if let Err(error) = fbuild_core::platform::fs::symlink_file(&elf, &alias) {
            if fbuild_core::platform::host::is_windows()
                && error.kind() == std::io::ErrorKind::PermissionDenied
            {
                // Hosts without symlink privileges cannot construct this fixture.
                return;
            }
            panic!("create file symlink: {error}");
        }
        let metadata = tmp.path().join("build_info.json");
        std::fs::write(
            &metadata,
            serde_json::to_vec(&serde_json::json!({
                "uno": {"prog_path": alias, "aliases": {"nm": "avr-nm"}},
                "esp": {"prog_path": "other.elf", "aliases": {"nm": "xtensa-nm"}}
            }))
            .unwrap(),
        )
        .unwrap();
        let tools = ToolPaths::resolve(&elf, None, None, Some(metadata.to_str().unwrap()), None)
            .await
            .unwrap();
        assert_eq!(tools.nm, PathBuf::from("avr-nm"));
    }

    #[tokio::test]
    async fn resolve_rejects_ambiguous_or_malformed_metadata() {
        let tmp = tempfile::TempDir::new().unwrap();
        let elf = tmp.path().join("firmware.elf");
        let metadata = tmp.path().join("build_info.json");
        std::fs::write(
            &metadata,
            br#"{"uno":{"aliases":{"nm":"avr-nm"}},"esp":{"aliases":{"nm":"xtensa-nm"}}}"#,
        )
        .unwrap();
        assert!(
            ToolPaths::resolve(&elf, None, None, Some(metadata.to_str().unwrap()), None)
                .await
                .is_err()
        );
        std::fs::write(&metadata, b"invalid json").unwrap();
        assert!(
            ToolPaths::resolve(&elf, None, None, Some(metadata.to_str().unwrap()), None)
                .await
                .is_err()
        );
        // Metadata that names no tool is not invalid: the ELF is read in
        // process, so the resolution succeeds with no toolchain at all
        // (FastLED/fbuild#2686).
        std::fs::write(&metadata, br#"{"uno":{"aliases":{}}}"#).unwrap();
        let tools = ToolPaths::resolve(&elf, None, None, Some(metadata.to_str().unwrap()), None)
            .await
            .expect("metadata without tools still resolves");
        assert!(tools.stale_nm.is_none());
    }

    #[tokio::test]
    async fn resolve_explicit_nm_selects_its_sibling_tools() {
        let tmp = tempfile::TempDir::new().unwrap();
        let elf = tmp.path().join("firmware.elf");
        let metadata = tmp.path().join("build_info.json");
        std::fs::write(&metadata, br#"{"uno":{"aliases":{"nm":"wrong-nm","objdump":"wrong-objdump","c++filt":"wrong-c++filt"}}}"#).unwrap();
        let nm = tmp.path().join("avr-nm");
        let objdump = tmp.path().join("avr-objdump");
        let cppfilt = tmp.path().join("avr-c++filt");
        for path in [&nm, &objdump, &cppfilt] {
            std::fs::write(path, b"x").unwrap();
        }
        let tools = ToolPaths::resolve(
            &elf,
            Some(nm.to_str().unwrap()),
            None,
            Some(metadata.to_str().unwrap()),
            None,
        )
        .await
        .unwrap();
        assert_eq!(tools.objdump, Some(objdump));
        assert_eq!(tools.cppfilt, Some(cppfilt));
    }
    #[tokio::test]
    async fn resolve_auto_discovery_selects_matching_env_file() {
        let tmp = tempfile::TempDir::new().unwrap();
        let elf = tmp.path().join(".pio/build/uno/firmware.elf");
        std::fs::create_dir_all(elf.parent().unwrap()).unwrap();
        std::fs::write(
            tmp.path().join("build_info_esp.json"),
            br#"{"esp":{"aliases":{"nm":"wrong-nm"}}}"#,
        )
        .unwrap();
        std::fs::write(
            tmp.path().join("build_info.json"),
            br#"{"esp":{"aliases":{"nm":"wrong-generic-nm"}}}"#,
        )
        .unwrap();
        std::fs::write(
            tmp.path().join("build_info_uno.json"),
            br#"{"uno":{"aliases":{"nm":"avr-nm"}}}"#,
        )
        .unwrap();
        let tools = ToolPaths::resolve(&elf, None, None, None, None)
            .await
            .unwrap();
        assert_eq!(tools.nm, PathBuf::from("avr-nm"));
    }

    /// FastLED/fbuild#2660 item 1: a profile directory directly under
    /// `build/` is not an environment, so a single-environment metadata file
    /// must resolve instead of rejecting the sole (or inventing `release`).
    #[tokio::test]
    async fn resolve_profile_directory_is_not_an_environment() {
        let tmp = tempfile::TempDir::new().unwrap();
        let dir = tmp
            .path()
            .join(fbuild_paths::FBUILD_DIR_NAME)
            .join(fbuild_paths::BUILD_DIR_NAME)
            .join("release");
        std::fs::create_dir_all(&dir).unwrap();
        let elf = dir.join("firmware.elf");
        std::fs::write(&elf, b"elf").unwrap();
        let metadata = tmp.path().join("build_info.json");
        std::fs::write(
            &metadata,
            br#"{"uno":{"prog_path":"elsewhere/firmware.bin","aliases":{"nm":"avr-nm"}}}"#,
        )
        .unwrap();

        assert_eq!(elf_environment(&elf), None, "`release` is a profile");
        let tools = ToolPaths::resolve(&elf, None, None, Some(metadata.to_str().unwrap()), None)
            .await
            .unwrap();
        assert_eq!(tools.nm, PathBuf::from("avr-nm"));
    }

    /// #2660 item 3: `--environment` picks one of several environments
    /// instead of letting file order decide.
    #[tokio::test]
    async fn resolve_environment_flag_selects_from_several() {
        let tmp = tempfile::TempDir::new().unwrap();
        let elf = tmp.path().join("firmware.elf");
        std::fs::write(&elf, b"elf").unwrap();
        let metadata = tmp.path().join("build_info.json");
        std::fs::write(
            &metadata,
            serde_json::to_vec(&serde_json::json!({
                "uno": {"aliases": {"nm": "avr-nm"}},
                "esp": {"aliases": {"nm": "xtensa-nm"}}
            }))
            .unwrap(),
        )
        .unwrap();
        let tools = ToolPaths::resolve(
            &elf,
            None,
            None,
            Some(metadata.to_str().unwrap()),
            Some("esp"),
        )
        .await
        .unwrap();
        assert_eq!(tools.nm, PathBuf::from("xtensa-nm"));

        // An environment the metadata does not carry is refused by name.
        let error = match ToolPaths::resolve(
            &elf,
            None,
            None,
            Some(metadata.to_str().unwrap()),
            Some("ch32v"),
        )
        .await
        {
            Ok(_) => panic!("an absent environment must not resolve"),
            Err(error) => error,
        };
        let message = error.to_string();
        assert!(message.contains("ch32v"), "{message}");
        assert!(
            message.contains("uno") && message.contains("esp"),
            "{message}"
        );
    }

    /// #2660 item 1: a resolution failure names the environments, their
    /// `prog_path`s, and the flags that override the guess.
    #[tokio::test]
    async fn resolution_failure_names_the_environments_and_the_flag() {
        let tmp = tempfile::TempDir::new().unwrap();
        let elf = tmp.path().join("firmware.elf");
        std::fs::write(&elf, b"elf").unwrap();
        let metadata = tmp.path().join("build_info.json");
        std::fs::write(
            &metadata,
            serde_json::to_vec(&serde_json::json!({
                "uno": {"prog_path": tmp.path().join("a/firmware.elf")},
                "esp": {"prog_path": tmp.path().join("b/firmware.elf")}
            }))
            .unwrap(),
        )
        .unwrap();
        let error = match ToolPaths::resolve(
            &elf,
            None,
            None,
            Some(metadata.to_str().unwrap()),
            None,
        )
        .await
        {
            Ok(_) => panic!("an unmatched ELF must not resolve"),
            Err(error) => error,
        };
        let message = error.to_string();
        for expected in ["uno ->", "esp ->", "--environment", "--build-info"] {
            assert!(message.contains(expected), "missing {expected}: {message}");
        }
    }
}
