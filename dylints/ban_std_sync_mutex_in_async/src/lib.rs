#![feature(rustc_private)]

extern crate rustc_errors;
extern crate rustc_hir;
extern crate rustc_lint;
extern crate rustc_middle;
extern crate rustc_session;
extern crate rustc_span;

dylint_linting::dylint_library!();

use rustc_errors::DiagDecorator;
use rustc_hir::{AmbigArg, Expr, ExprKind, HirId, Ty, TyKind, def::Res};
use rustc_lint::{LateContext, LateLintPass, LintContext};
use rustc_span::{
    FileName, RemapPathScopeComponents,
    symbol::{Symbol, sym},
};

rustc_session::declare_lint! {
    /// Bans `std::sync::Mutex<T>` and `std::sync::RwLock<T>` type uses inside
    /// `crates/fbuild-daemon/src/**` and `crates/fbuild-serial/src/**`.
    pub BAN_STD_SYNC_MUTEX_IN_ASYNC,
    Deny,
    "ban std::sync::Mutex / std::sync::RwLock in daemon / serial code"
}

rustc_session::declare_lint! {
    /// Bans production rendezvous `Barrier` (`std::sync::Barrier`, `tokio::sync::Barrier`).
    /// Prefer monotonic join/latch completion primitives (FastLED/fbuild#2422, RUST-037).
    pub BAN_PRODUCTION_BARRIER,
    Deny,
    "ban production rendezvous Barrier; use monotonic join/channel completion"
}

rustc_session::declare_lint! {
    /// Bans unbounded `std::sync::Condvar::{wait, wait_while}` in production code.
    /// Use `Condvar::wait_timeout` with an explicit deadline (FastLED/fbuild#2422).
    pub BAN_UNBOUNDED_CONDVAR_WAIT,
    Deny,
    "ban unbounded Condvar::wait/wait_while in production code; use wait_timeout with an explicit budget"
}

rustc_session::declare_lint! {
    /// Bans unstructured `rayon::ThreadPool::spawn` / `rayon::spawn` in production code.
    /// Use dedicated OS threads or pure `pool.install(|| par_iter())` (FastLED/fbuild#2422, RUST-037).
    pub BAN_BLOCKING_IN_RAYON,
    Deny,
    "ban rayon::ThreadPool::spawn and rayon::spawn in production code"
}

rustc_session::declare_lint! {
    /// Bans blocking exclusive file locks (`fs2::FileExt::lock_exclusive`, `std::fs::File::lock`)
    /// in production code (forge-ci/ci.yml#563, RUST-038).
    pub BAN_BLOCKING_EXCLUSIVE_FILE_LOCK,
    Deny,
    "ban blocking exclusive file locks in production code; use try_lock_exclusive or bounded retry"
}

struct BanStdSyncMutexInAsync;

rustc_session::impl_lint_pass!(BanStdSyncMutexInAsync => [
    BAN_STD_SYNC_MUTEX_IN_ASYNC,
    BAN_PRODUCTION_BARRIER,
    BAN_UNBOUNDED_CONDVAR_WAIT,
    BAN_BLOCKING_IN_RAYON,
    BAN_BLOCKING_EXCLUSIVE_FILE_LOCK,
]);

#[unsafe(no_mangle)]
pub fn register_lints(_: &rustc_session::Session, store: &mut rustc_lint::LintStore) {
    store.register_lints(&[
        BAN_STD_SYNC_MUTEX_IN_ASYNC,
        BAN_PRODUCTION_BARRIER,
        BAN_UNBOUNDED_CONDVAR_WAIT,
        BAN_BLOCKING_IN_RAYON,
        BAN_BLOCKING_EXCLUSIVE_FILE_LOCK,
    ]);
    store.register_late_lint_pass(Box::new(|_| Box::new(BanStdSyncMutexInAsync)));
}

/// Banned canonical def-paths for async-reachable crates (daemon / serial).
const BANNED_PATHS: &[&[&str]] = &[
    &["std", "sync", "Mutex"],
    &["std", "sync", "RwLock"],
    &["std", "sync", "poison", "Mutex"],
    &["std", "sync", "poison", "RwLock"],
];

const ALLOWLIST: &str = include_str!("allowlist.txt");

/// Scope for `BAN_STD_SYNC_MUTEX_IN_ASYNC`: daemon and serial production sources.
const SCOPES: &[&str] = &["crates/fbuild-daemon/src/", "crates/fbuild-serial/src/"];

impl<'tcx> LateLintPass<'tcx> for BanStdSyncMutexInAsync {
    fn check_ty(&mut self, cx: &LateContext<'tcx>, ty: &'tcx Ty<'tcx, AmbigArg>) {
        if cx.sess().is_test_crate() {
            return;
        }
        let filename = source_filename(cx, ty.span);
        let normalized = normalize_slashes(&filename);
        if is_test_file(&normalized) || owned_by_cfg_test_module(cx, ty.hir_id) {
            return;
        }
        let TyKind::Path(qpath) = ty.kind else {
            return;
        };
        let res = cx.qpath_res(&qpath, ty.hir_id);
        if in_production_crate(&normalized) && is_barrier_type(cx, res) {
            emit_simple(
                cx,
                ty.span,
                BAN_PRODUCTION_BARRIER,
                "production rendezvous `Barrier` is forbidden; use monotonic join or channel completion (FastLED/fbuild#2422, RUST-037)",
            );
        }
        if !in_scope(&normalized) || is_allowlisted(&normalized) {
            return;
        }
        if let Some(banned) = res_banned(cx, res) {
            emit_lint(cx, ty.span, banned);
        }
    }

    fn check_expr(&mut self, cx: &LateContext<'tcx>, expr: &'tcx Expr<'tcx>) {
        if cx.sess().is_test_crate() {
            return;
        }
        let filename = source_filename(cx, expr.span);
        let normalized = normalize_slashes(&filename);
        if is_test_file(&normalized) || owned_by_cfg_test_module(cx, expr.hir_id) {
            return;
        }

        if in_production_crate(&normalized) {
            check_workspace_concurrency_expr(cx, expr);
        }

        if !in_scope(&normalized) || is_allowlisted(&normalized) {
            return;
        }
        if let ExprKind::Path(ref qpath) = expr.kind {
            let res = cx.qpath_res(qpath, expr.hir_id);
            if let Some(banned) = res_banned(cx, res) {
                emit_lint(cx, expr.span, banned);
            }
        }
    }
}

fn check_workspace_concurrency_expr<'tcx>(cx: &LateContext<'tcx>, expr: &'tcx Expr<'tcx>) {
    let def_id = match expr.kind {
        ExprKind::MethodCall(..) => cx.typeck_results().type_dependent_def_id(expr.hir_id),
        ExprKind::Path(ref qpath) => match cx.qpath_res(qpath, expr.hir_id) {
            Res::Def(_, def_id) => Some(def_id),
            _ => None,
        },
        _ => None,
    };
    let Some(def_id) = def_id else {
        return;
    };
    let path = cx.get_def_path(def_id);
    let first = path.first().map(Symbol::as_str);
    let last = path.last().map(Symbol::as_str);

    if matches!(first, Some("std" | "tokio"))
        && (path_ends_with(&path, &["Barrier", "new"])
            || path_ends_with(&path, &["Barrier", "wait"]))
    {
        emit_simple(
            cx,
            expr.span,
            BAN_PRODUCTION_BARRIER,
            "production rendezvous `Barrier` is forbidden; use monotonic join or channel completion (FastLED/fbuild#2422, RUST-037)",
        );
        return;
    }

    if first == Some("std")
        && (path_ends_with(&path, &["Condvar", "wait"])
            || path_ends_with(&path, &["Condvar", "wait_while"]))
    {
        emit_simple(
            cx,
            expr.span,
            BAN_UNBOUNDED_CONDVAR_WAIT,
            "unbounded `Condvar::wait`/`wait_while` is forbidden in production code; use `Condvar::wait_timeout` with an explicit deadline (FastLED/fbuild#2422)",
        );
        return;
    }

    if first == Some("rayon")
        && (path_ends_with(&path, &["ThreadPool", "spawn"])
            || path_ends_with(&path, &["ThreadPool", "spawn_fifo"])
            || matches!(last, Some("spawn" | "spawn_fifo")))
    {
        emit_simple(
            cx,
            expr.span,
            BAN_BLOCKING_IN_RAYON,
            "`rayon::ThreadPool::spawn` / `rayon::spawn` is forbidden in production code; use dedicated OS threads or pure `pool.install(|| par_iter())` (FastLED/fbuild#2422, RUST-037)",
        );
        return;
    }

    if (first == Some("fs2") && path_ends_with(&path, &["FileExt", "lock_exclusive"]))
        || (first == Some("std") && path_ends_with(&path, &["File", "lock"]))
    {
        emit_simple(
            cx,
            expr.span,
            BAN_BLOCKING_EXCLUSIVE_FILE_LOCK,
            "blocking exclusive file lock is forbidden in production code; use non-blocking `try_lock_exclusive` or bounded retry (RUST-038, forge-ci/ci.yml#563)",
        );
    }
}

fn is_barrier_type(cx: &LateContext<'_>, res: Res) -> bool {
    let Res::Def(_, def_id) = res else {
        return false;
    };
    let path = cx.get_def_path(def_id);
    matches!(path.first().map(Symbol::as_str), Some("std" | "tokio"))
        && path.last().map(Symbol::as_str) == Some("Barrier")
}

fn path_ends_with(path: &[Symbol], expected: &[&str]) -> bool {
    path.len() >= expected.len()
        && path[path.len() - expected.len()..]
            .iter()
            .zip(expected)
            .all(|(actual, seg)| *actual == Symbol::intern(seg))
}

fn in_production_crate(normalized: &str) -> bool {
    let Some(idx) = normalized.find("crates/") else {
        return false;
    };
    normalized[idx + "crates/".len()..].contains("/src/")
}

/// Walk up the HIR parent chain looking for `#[cfg(test)]`.
fn owned_by_cfg_test_module(cx: &LateContext<'_>, hir_id: HirId) -> bool {
    std::iter::once(hir_id)
        .chain(cx.tcx.hir_parent_id_iter(hir_id))
        .any(|id| cx.tcx.hir_attrs(id).iter().any(attr_is_cfg_test) || is_test_module_node(cx, id))
}

fn is_test_module_node(cx: &LateContext<'_>, hir_id: HirId) -> bool {
    let rustc_hir::Node::Item(item) = cx.tcx.hir_node(hir_id) else {
        return false;
    };
    let rustc_hir::ItemKind::Mod(ident, _) = item.kind else {
        return false;
    };
    let name = ident.name.as_str();
    name == "tests" || name.ends_with("_tests") || name.ends_with("_test")
}

fn attr_is_cfg_test(attr: &rustc_hir::Attribute) -> bool {
    if !attr.has_name(sym::cfg) {
        return false;
    }
    let Some(list) = attr.meta_item_list() else {
        return false;
    };
    list.iter().any(|nested| {
        nested
            .ident()
            .map(|id| id.as_str() == "test")
            .unwrap_or(false)
    })
}

fn emit_simple(
    cx: &LateContext<'_>,
    span: rustc_span::Span,
    lint: &'static rustc_lint::Lint,
    message: &'static str,
) {
    cx.opt_span_lint(
        lint,
        Some(span),
        DiagDecorator(move |diag| {
            diag.primary_message(message);
        }),
    );
}

fn emit_lint(cx: &LateContext<'_>, span: rustc_span::Span, banned: &[&str]) {
    let joined = banned.join("::");
    cx.opt_span_lint(
        BAN_STD_SYNC_MUTEX_IN_ASYNC,
        Some(span),
        DiagDecorator(move |diag| {
            diag.primary_message(format!(
                "`{joined}` in an async-reachable fbuild crate (daemon / serial) — \
                 holding a `std::sync::Mutex` / `RwLock` guard across `.await` starves \
                 the Tokio worker and a panic poisons the lock for every subsequent \
                 caller. Use `tokio::sync::Mutex` / `tokio::sync::RwLock` (or \
                 `parking_lot::Mutex` for hot non-async paths that never cross an await), \
                 or restructure so the lock is released before any `.await`. If this \
                 file is a genuinely-synchronous hot path that should keep using \
                 `std::sync`, allowlist it in \
                 `dylints/ban_std_sync_mutex_in_async/src/allowlist.txt` with a one-line \
                 reason."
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

fn is_test_file(normalized: &str) -> bool {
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

fn res_banned(cx: &LateContext<'_>, res: Res) -> Option<&'static [&'static str]> {
    let Res::Def(_, def_id) = res else {
        return None;
    };
    let def_path = cx.get_def_path(def_id);
    for banned in BANNED_PATHS {
        if def_path_equals_path(&def_path, banned) {
            return Some(banned);
        }
    }
    None
}

fn def_path_equals_path(def_path: &[Symbol], expected: &[&str]) -> bool {
    if def_path.len() != expected.len() {
        return false;
    }
    def_path
        .iter()
        .zip(expected.iter())
        .all(|(actual, expected_segment)| *actual == Symbol::intern(expected_segment))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn daemon_and_serial_src_are_in_scope() {
        assert!(in_scope("crates/fbuild-daemon/src/context.rs"));
        assert!(in_scope(
            "crates/fbuild-daemon/src/handlers/operations/build.rs"
        ));
        assert!(in_scope("crates/fbuild-serial/src/manager.rs"));
    }

    #[test]
    fn other_crates_are_out_of_scope() {
        assert!(!in_scope("crates/fbuild-cli/src/cli/build.rs"));
        assert!(!in_scope("crates/fbuild-core/src/lib.rs"));
        assert!(!in_scope("crates/fbuild-daemon/tests/foo.rs"));
    }

    #[test]
    fn production_crate_scope_matches_all_src_crates() {
        assert!(in_production_crate("crates/fbuild-core/src/lib.rs"));
        assert!(in_production_crate("crates/fbuild-daemon/src/context.rs"));
        assert!(!in_production_crate("crates/fbuild-daemon/tests/foo.rs"));
    }

    #[test]
    fn test_files_in_scope_are_exempt() {
        assert!(is_test_file(
            "crates/fbuild-daemon/src/handlers/websockets_tests.rs"
        ));
        assert!(is_test_file("crates/fbuild-serial/src/manager/tests.rs"));
        assert!(!is_test_file("crates/fbuild-serial/src/manager.rs"));
    }
}
