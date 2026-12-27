//! Shared single-symbol selection for `fbuild bloat graph` and
//! `fbuild bloat lookup` (FastLED/fbuild#2658).
//!
//! Both subcommands are meant for scripts and agents, so they must agree on
//! what "hit", "ambiguous" and "miss" mean — and on the exit code each one
//! produces. `graph` used to fall through to `BackrefGraph::build` and emit a
//! one-node `.dot` for a symbol that does not exist (exit 0); `lookup` grew its
//! own copy of the candidate formatting. One selector, one vocabulary.

use fbuild_core::FbuildError;
use fbuild_core::symbol_analysis::{
    FineGrainedSymbol, FineGrainedSymbolMap, SymbolLookup, SymbolQuery,
};

/// Exit code when the query matched nothing.
pub const EXIT_MISS: i32 = 1;
/// Exit code when the query matched more than one symbol and the caller has
/// to choose one with `name@0xADDRESS` (or `--symbol-mangled`).
pub const EXIT_AMBIGUOUS: i32 = 2;

/// The outcome of resolving one query against a symbol map.
#[derive(Debug)]
pub enum Selection<'a> {
    Hit(&'a FineGrainedSymbol),
    /// Several rows matched, in address order. A full name does not have to
    /// be unique: each object may have its own `static` of it.
    Ambiguous(Vec<&'a FineGrainedSymbol>),
    Miss,
}

/// Resolve `query` against `report`. The single place both bloat subcommands
/// ask "which symbol did the user mean?".
#[must_use]
pub fn select_symbol<'a>(
    report: &'a FineGrainedSymbolMap,
    query: &SymbolQuery<'_>,
) -> Selection<'a> {
    match report.find_symbol(query) {
        SymbolLookup::Hit(hit) => Selection::Hit(hit),
        SymbolLookup::Ambiguous(candidates) => Selection::Ambiguous(candidates),
        SymbolLookup::Miss => Selection::Miss,
    }
}

/// One candidate row for an ambiguous query, naming the selector that picks
/// exactly this row (`name@0xADDRESS@SECTION`) plus the mangled alternative
/// when one exists. Unresolved rows keep size 0 rather than inventing a size.
#[must_use]
pub fn candidate_line(symbol: &FineGrainedSymbol, mangled: bool) -> String {
    let object = symbol.object.as_deref().unwrap_or("unknown object");
    let place = symbol.lookup_selector(mangled);
    let alternative = if !mangled && symbol.mangled != symbol.demangled {
        format!("  (--symbol-mangled {})", symbol.lookup_selector(true))
    } else {
        String::new()
    };
    format!("  {} B  {place}  {object}{alternative}", symbol.size)
}

/// The body an ambiguous query reports on stderr: the candidates, then how to
/// pick one.
#[must_use]
pub fn ambiguous_report(query: &SymbolQuery<'_>, candidates: &[&FineGrainedSymbol]) -> String {
    let mangled = matches!(query, SymbolQuery::ExactMangled(_));
    let mut text = format!("ambiguous: {} symbols match the query:\n", candidates.len());
    for candidate in candidates {
        text.push_str(&candidate_line(candidate, mangled));
        text.push('\n');
    }
    text.push_str("re-run with a qualified name above, including its address and section.");
    text
}

/// A miss is a real non-zero verdict: exit code [`EXIT_MISS`], and no stdout
/// payload beyond the caller's own envelope.
#[must_use]
pub fn miss_error(message: String) -> FbuildError {
    FbuildError::CommandFailed {
        message,
        exit_code: EXIT_MISS,
    }
}

/// An ambiguous query is distinguishable from a miss by its exit code
/// ([`EXIT_AMBIGUOUS`]), so a script can list candidates and retry only when
/// the choice is actually ambiguous.
#[must_use]
pub fn ambiguous_error(message: String) -> FbuildError {
    FbuildError::CommandFailed {
        message,
        exit_code: EXIT_AMBIGUOUS,
    }
}

/// The nm type letters that describe executable code (`T t W w`). Everything
/// else (`R r D d B b V v`) is data: a symbol that refers to one borrows
/// bytes, it does not call it — so `lookup` must not label those "Callees".
#[must_use]
pub fn is_code_type(sym_type: char) -> bool {
    matches!(sym_type, 'T' | 't' | 'W' | 'w')
}
