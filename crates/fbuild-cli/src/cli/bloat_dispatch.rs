//! Dispatch for `fbuild bloat`'s nested actions.
//!
//! Split out of `dispatch.rs` to keep that file under the LOC gate: the
//! `Bloat` match is one action per `BloatCmd` variant and grows with every
//! phase of #434 (FastLED/fbuild#2654). Behavior is unchanged — the caller
//! passes the parent's `input` / `environment` positionals through so the
//! no-subcommand shorthand still runs the report — and that shorthand lives
//! beside its dispatch (it moved here out of `symbols_cmd.rs`, which sits at
//! the 1000-LOC gate).

use fbuild_core::{FbuildError, Result};

use super::args::{
    BLOAT_SUBCOMMANDS, BloatCmd, SYMBOLS_GRAPH_COLLAPSE_DEFAULT, SYMBOLS_GRAPH_DEPTH_DEFAULT,
    SYMBOLS_GRAPH_EXCLUDE_DEFAULT, SYMBOLS_GRAPH_FAN_OUT_DEFAULT, SYMBOLS_GRAPH_MIN_BYTES_DEFAULT,
    SYMBOLS_GRAPH_TOP_DEFAULT, SYMBOLS_TOP_DEFAULT,
};
use super::bloat_diff::run_bloat_diff;
use super::bloat_lookup::run_bloat_lookup;
use super::bloat_retained::run_bloat_retained;
use super::graph_cmd::run_bloat_graph;
use super::map_source::MapSource;
use super::symbols_cmd::run_symbols;
use super::symbols_verbosity::Verbosity;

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
        Verbosity::Normal,
    )
    .await
}

/// Run the nested action, or the report shorthand when there is none.
pub async fn run_bloat_action(
    cmd: Option<BloatCmd>,
    input: Option<String>,
    environment: Option<String>,
) -> Result<()> {
    match cmd {
        Some(BloatCmd::Graph {
            input,
            symbol,
            map,
            nm,
            cppfilt,
            build_info,
            output,
            depth,
            fan_out,
            max_depth,
            collapse_archive,
            exclude_archive,
        }) => {
            run_bloat_graph(
                input,
                symbol,
                map,
                nm,
                cppfilt,
                build_info,
                output,
                depth,
                fan_out,
                max_depth,
                collapse_archive,
                exclude_archive,
            )
            .await
        }
        Some(BloatCmd::Retained {
            input,
            top,
            json,
            map,
            nm,
            cppfilt,
            build_info,
        }) => run_bloat_retained(input, top, json, map, nm, cppfilt, build_info).await,
        Some(BloatCmd::Diff {
            a,
            b,
            environment,
            top,
            json,
            nm,
            cppfilt,
            build_info,
        }) => run_bloat_diff(a, b, environment, nm, cppfilt, build_info, top, json).await,
        Some(BloatCmd::Lookup {
            input,
            symbol,
            symbol_mangled,
            json,
            map,
            nm,
            cppfilt,
            build_info,
        }) => {
            run_bloat_lookup(
                input,
                symbol,
                symbol_mangled,
                json,
                map,
                nm,
                cppfilt,
                build_info,
            )
            .await
        }
        None => run_bloat_report(input, environment).await,
    }
}
