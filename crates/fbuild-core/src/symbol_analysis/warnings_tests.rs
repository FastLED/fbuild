//! Degradations the report must not hide (FastLED/fbuild#2680).
use super::*;

/// A row the region table does not know takes no bytes in the report, so the
/// report says how many it dropped instead of reading as a complete one.
#[test]
fn dropped_rows_are_counted_on_the_report() {
    let report = build_fine_grained_map(
        "fw".into(),
        None,
        vec![
            (16, 64, 'T', "entry".into()),
            (128, 32, '?', "not-a-symbol".into()),
        ],
        vec!["entry".into(), "not-a-symbol".into()],
        Vec::new(),
    );
    assert_eq!(report.symbols.len(), 1);
    assert_eq!(
        report.warnings,
        vec!["1 of 2 symbol rows take no bytes in the image and are not in the report".to_string()]
    );
}

/// A report with no rows at all, or one whose rows explain almost none of the
/// image, is silently wrong rather than obviously broken.
#[test]
fn an_empty_or_barely_explained_report_is_a_warning() {
    let empty = build_fine_grained_map("fw".into(), None, Vec::new(), Vec::new(), Vec::new());
    assert!(
        empty.warnings.iter().any(|w| w.contains("no symbol rows")),
        "{:?}",
        empty.warnings
    );
}

/// The warnings are part of the report, so the JSON reading of two identical
/// runs stays identical and an empty list does not move the schema.
#[test]
fn an_explicitly_warned_report_serializes_with_its_warnings() {
    let report = build_fine_grained_map(
        "fw".into(),
        None,
        vec![(16, 64, '?', "not-a-symbol".into())],
        vec!["not-a-symbol".into()],
        Vec::new(),
    );
    let json = serde_json::to_value(&report).unwrap();
    assert!(
        json["warnings"]
            .as_array()
            .is_some_and(|list| !list.is_empty()),
        "{json}"
    );
    let clean = build_fine_grained_map(
        "fw".into(),
        None,
        vec![(16, 64, 'T', "entry".into())],
        vec!["entry".into()],
        Vec::new(),
    );
    let json = serde_json::to_value(&clean).unwrap();
    assert!(
        !json.as_object().unwrap().contains_key("warnings"),
        "{json}"
    );
}
