use rustc_errors::DiagDecorator;
use rustc_hir::{Expr, ExprKind, def::Res};
use rustc_lint::{LateContext, LateLintPass, LintContext};
use rustc_span::{ExpnKind, FileName, MacroKind, RemapPathScopeComponents};

use crate::attrs::owned_by_cfg_test_module;
use crate::paths::def_path_names;

dylint_linting::declare_late_lint! {
    /// ### What it does
    ///
    /// Bans `println!`, `eprintln!`, `print!`, `eprint!` invocations
    /// inside `crates/fbuild-cli/src/**` and `crates/fbuild-build/src/**`,
    /// EXCEPT in `crates/fbuild-cli/src/output.rs` (which IS the bridge).
    ///
    /// ### Why is this bad?
    ///
    /// `println!`/`eprintln!` bypass the workspace's verbosity and
    /// color discipline. The bridge `fbuild_cli::output::*` is
    /// `tracing`-backed so `--quiet`, `--verbose`, and
    /// `--color={auto,always,never}` all flow through one level
    /// filter.
    ///
    /// `result()` (the one exception) keeps the final-answer line on
    /// `println!` so pipe redirection still works — but it's gated
    /// behind the bridge.
    ///
    /// FastLED/fbuild#844 (bridge sweep, lint 12). Per user directive
    /// the allowlist is empty except for the bridge module itself.
    ///
    /// ### Example
    ///
    /// ```rust,ignore
    /// // crates/fbuild-cli/src/cli/build.rs
    /// println!("Building env {env}"); // banned
    /// ```
    ///
    /// Use instead:
    ///
    /// ```rust,ignore
    /// use crate::output;
    /// output::progress(format!("Building env {env}"));
    /// // for the final answer:
    /// output::result(format!("OK"));
    /// ```
    pub BAN_PRINT_IN_PRODUCTION,
    Deny,
    "ban println!/eprintln!/print!/eprint! in CLI + build production code"
}

/// Underlying `_print` / `_eprint` calls (the macros expand to these).
const PRINT_DEF_PATHS: &[&[&str]] = &[
    &["std", "io", "stdio", "_print"],
    &["std", "io", "stdio", "_eprint"],
];

const ALLOWLIST: &str = include_str!("allowlist.txt");

/// File-path scope. ONLY these two prefixes are linted.
const SCOPES: &[&str] = &["crates/fbuild-cli/src/", "crates/fbuild-build/src/"];

/// The bridge IS exempt — it's the module everything else is migrating to.
const BRIDGE_MODULES: &[&str] = &["crates/fbuild-cli/src/output.rs"];

impl<'tcx> LateLintPass<'tcx> for BanPrintInProduction {
    fn check_expr(&mut self, cx: &LateContext<'tcx>, expr: &'tcx Expr<'tcx>) {
        let ExprKind::Call(func, _) = expr.kind else {
            return;
        };
        let ExprKind::Path(ref qpath) = func.kind else {
            return;
        };
        let Res::Def(_, def_id) = cx.qpath_res(qpath, func.hir_id) else {
            return;
        };
        if !PRINT_DEF_PATHS
            .iter()
            .any(|banned| def_path_names(cx, def_id, banned))
        {
            return;
        }

        // The expanded call's own span points into std's `macros.rs`. The path
        // scope is about the file that wrote the macro.
        let call_site = expr.span.source_callsite();
        let normalized = normalize_slashes(&source_filename(cx, call_site));
        if !in_scope(&normalized)
            || is_bridge_module(&normalized)
            || is_allowlisted(&normalized)
            || is_test_file(&normalized)
            || owned_by_cfg_test_module(cx, expr.hir_id)
        {
            return;
        }
        let name = macro_name(expr.span).unwrap_or_else(|| "print".to_owned());
        emit_lint(cx, call_site, &name);
    }
}

fn macro_name(span: rustc_span::Span) -> Option<String> {
    let expn = span.ctxt().outer_expn_data();
    match expn.kind {
        ExpnKind::Macro(MacroKind::Bang, name) => Some(name.to_string()),
        _ => None,
    }
}

fn emit_lint(cx: &LateContext<'_>, span: rustc_span::Span, what: &str) {
    let what = what.to_string();
    cx.opt_span_lint(
        BAN_PRINT_IN_PRODUCTION,
        Some(span),
        DiagDecorator(move |diag| {
            diag.primary_message(format!(
                "`{what}!` bypasses fbuild's verbosity + color discipline. \
                 Use `crate::output::{{progress, result, warn, error, debug}}` \
                 (in fbuild-cli) or `tracing::{{info, debug, warn, error}}` \
                 (in fbuild-build) instead. See FastLED/fbuild#844."
            ));
        }),
    );
}

fn source_filename(cx: &LateContext<'_>, span: rustc_span::Span) -> String {
    match cx.sess().source_map().span_to_filename(span) {
        FileName::Real(real_filename) => real_filename
            .local_path()
            .map(|path| path.to_string_lossy().into_owned())
            .unwrap_or_else(|| {
                real_filename
                    .path(RemapPathScopeComponents::DIAGNOSTICS)
                    .to_string_lossy()
                    .into_owned()
            }),
        filename => filename
            .display(RemapPathScopeComponents::DIAGNOSTICS)
            .to_string(),
    }
}

fn in_scope(normalized: &str) -> bool {
    SCOPES.iter().any(|s| normalized.contains(s))
}

fn is_bridge_module(normalized: &str) -> bool {
    BRIDGE_MODULES
        .iter()
        .any(|bridge| normalized.ends_with(bridge))
}

fn is_test_file(normalized: &str) -> bool {
    if normalized.contains("/tests/") {
        return true;
    }
    let Some(name) = normalized.rsplit('/').next() else {
        return false;
    };
    name.contains("tests") && name.ends_with(".rs")
}

fn is_allowlisted(normalized: &str) -> bool {
    ALLOWLIST
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .any(|allowed| normalized.ends_with(allowed))
}

fn normalize_slashes(path: &str) -> String {
    path.replace('\\', "/")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scope_matches_cli_and_build() {
        assert!(in_scope("crates/fbuild-cli/src/cli/build.rs"));
        assert!(in_scope("crates/fbuild-build/src/orchestrator.rs"));
        assert!(!in_scope("crates/fbuild-daemon/src/context.rs"));
    }

    #[test]
    fn bridge_module_is_exempt() {
        assert!(is_bridge_module("crates/fbuild-cli/src/output.rs"));
        assert!(!is_bridge_module("crates/fbuild-cli/src/cli/build.rs"));
    }
}
