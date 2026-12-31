//! Node labels cut long names on a character boundary (FastLED/fbuild#2687).
//!
//! The label column is 64 characters wide. Cutting at a BYTE index panicked
//! on a name holding non-ASCII characters, and 1,646 demangled names on an
//! esp32c6 image exceed 100 characters, so the cut has to land between
//! characters. These drive the real graph build, not `shorten` alone.

use super::tests::{map, sym};
use super::*;

#[test]
fn a_long_non_ascii_root_name_is_cut_between_characters() {
    let name = "\u{00e9}".repeat(120);
    let report = map(vec![sym(
        name.as_str(),
        name.as_str(),
        12,
        None,
        "unicode.o",
        Vec::new(),
    )]);
    let graph = BackrefGraph::build(&report, name.as_str(), &GraphConfig::default());
    assert_eq!(graph.nodes.len(), 1, "one root node");
    assert_eq!(
        graph.nodes[0].label,
        format!("{}\u{2026}\n12 B", "\u{00e9}".repeat(63)),
        "63 whole characters, an ellipsis, then the size"
    );
    // The rendered graph carries the same cut label.
    assert!(graph.to_dot().contains(&"\u{00e9}".repeat(63)));
}

#[test]
fn a_name_at_the_column_width_is_not_cut() {
    let name = "\u{00e9}".repeat(64);
    let report = map(vec![sym(
        name.as_str(),
        name.as_str(),
        12,
        None,
        "unicode.o",
        Vec::new(),
    )]);
    let graph = BackrefGraph::build(&report, name.as_str(), &GraphConfig::default());
    assert_eq!(graph.nodes[0].label, format!("{name}\n12 B"));
}
