//! Matching a resolved `DefId` against the public path a lint names.
//!
//! A `DefId` path is not the path an author writes: it names the module an item
//! is defined in, so `std::sync::OnceLock::set` reports
//! `std::sync::once_lock::OnceLock::set` and `reqwest::Client::new` reports
//! `reqwest::async_impl::client::Client::new`. Comparing segment for segment
//! disarms a lint without failing anything (FastLED/fbuild#2539), so every lint
//! that names an API by path should match it through here.

use rustc_hir::{UseKind, UseTree, def_id::DefId};
use rustc_lint::LateContext;
use rustc_span::{Span, symbol::Symbol};

/// Does `def_id` resolve to the public API `expected` names?
pub fn def_path_names(cx: &LateContext<'_>, def_id: DefId, expected: &[&str]) -> bool {
    let path = cx.get_def_path(def_id);
    let path: Vec<&str> = path.iter().map(Symbol::as_str).collect();
    path_names(&path, expected)
}

/// Spans of every import in `tree` that names `module` or something inside it.
/// A grouped import keeps its braces in HIR (`use tokio::{fs::File, time}` is
/// one item whose nested trees hold relative prefixes), so the prefixes have to
/// be joined on the way down.
pub fn imports_of(tree: &UseTree<'_>, module: &[&str]) -> Vec<Span> {
    let mut found = Vec::new();
    collect_imports(tree, &mut Vec::new(), module, &mut found);
    found
}

fn collect_imports(
    tree: &UseTree<'_>,
    parent: &mut Vec<Symbol>,
    module: &[&str],
    found: &mut Vec<Span>,
) {
    let depth = parent.len();
    parent.extend(
        tree.prefix
            .segments
            .iter()
            .map(|segment| segment.ident.name),
    );
    if parent.len() >= module.len() && parent.iter().zip(module).all(|(a, b)| a.as_str() == *b) {
        found.push(tree.prefix.span);
    } else if let UseKind::Nested { items } = tree.kind {
        for (item, ..) in items {
            collect_imports(item, parent, module, found);
        }
    }
    parent.truncate(depth);
}

/// The crate and the item must agree, and the segments in between must appear
/// in order; only *modules* may be skipped. Skipping a type would conflate
/// `reqwest::get` with the `Client::get` method.
fn path_names(actual: &[&str], expected: &[&str]) -> bool {
    let (Some((krate, actual)), Some((expected_krate, expected))) =
        (actual.split_first(), expected.split_first())
    else {
        return false;
    };
    if krate != expected_krate || actual.last() != expected.last() {
        return false;
    }
    let mut wanted = expected.iter().peekable();
    for segment in actual {
        if wanted.peek() == Some(&segment) {
            wanted.next();
        } else if !is_module(segment) {
            return false;
        }
    }
    wanted.next().is_none()
}

/// Modules are snake_case; types are CamelCase and an impl block renders as
/// `<impl ..>`.
fn is_module(segment: &str) -> bool {
    segment.starts_with(|c: char| c.is_ascii_lowercase() || c == '_')
}

#[cfg(test)]
mod tests {
    use super::path_names;

    #[test]
    fn defining_modules_are_skipped() {
        for (actual, expected) in [
            (
                &["std", "sync", "OnceLock", "set"][..],
                &["std", "sync", "OnceLock", "set"][..],
            ),
            (
                &["std", "sync", "once_lock", "OnceLock", "set"],
                &["std", "sync", "OnceLock", "set"],
            ),
            (
                &["reqwest", "async_impl", "client", "Client", "new"],
                &["reqwest", "Client", "new"],
            ),
            // The defining module can share the item's name.
            (&["tokio", "task", "spawn", "spawn"], &["tokio", "spawn"]),
        ] {
            assert!(path_names(actual, expected), "{actual:?} vs {expected:?}");
        }
    }

    #[test]
    fn other_apis_are_rejected() {
        let set = &["std", "sync", "OnceLock", "set"][..];
        for (actual, expected) in [
            (&["std", "sync", "OnceLock", "new"][..], set),
            (&["core", "sync", "OnceLock", "set"], set),
            (&["std", "sync", "OnceLock"], set),
            (&["std", "cell", "once", "OnceCell", "set"], set),
            // A method on a type is not the free function of the same name.
            (
                &["reqwest", "async_impl", "client", "Client", "get"],
                &["reqwest", "get"],
            ),
            (
                &["tokio", "task", "join_set", "JoinSet", "spawn"],
                &["tokio", "spawn"],
            ),
            (&[], set),
            (set, &[]),
        ] {
            assert!(!path_names(actual, expected), "{actual:?} vs {expected:?}");
        }
    }
}
