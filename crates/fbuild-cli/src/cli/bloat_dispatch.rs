//! Dispatch for `fbuild bloat`'s nested actions.
//!
//! Split out of `dispatch.rs` to keep that file under the LOC gate: the
//! `Bloat` match is one action per `BloatCmd` variant and grows with every
//! phase of #434 (FastLED/fbuild#2654). Behavior is unchanged — the caller
//! passes the parent's `input` / `environment` positionals through so the
//! no-subcommand shorthand still runs the report.

use fbuild_core::Result;

use super::args::BloatCmd;
use super::bloat_diff::run_bloat_diff;
use super::bloat_lookup::run_bloat_lookup;
use super::bloat_retained::run_bloat_retained;
use super::graph_cmd::run_bloat_graph;
use super::symbols_cmd::run_bloat_report;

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
