//! Degradations a symbol report has to name (FastLED/fbuild#2680): a silent
//! fallback makes the numbers quietly wrong, which is worse than a failure.
use fbuild_core::path::NormalizedPath;
use fbuild_core::symbol_analysis::FineGrainedSymbolMap;

use super::{
    AnalyzeConfig, analyze_elf, coverage_warning, format_markdown_report, format_text_report,
};

fn unpack(dir: &tempfile::TempDir, name: &str) -> NormalizedPath {
    let packed = NormalizedPath::new(env!("CARGO_MANIFEST_DIR"))
        .join("testdata/symbols")
        .join(format!("{name}.zst"));
    let data = zstd::decode_all(std::fs::File::open(packed).unwrap()).unwrap();
    let path = NormalizedPath::new(dir.path().join(name));
    std::fs::write(&path, data).unwrap();
    path
}

async fn report(cppfilt: Option<NormalizedPath>) -> FineGrainedSymbolMap {
    let dir = tempfile::tempdir().unwrap();
    let elf = unpack(&dir, "uno.elf");
    let map = unpack(&dir, "uno.map");
    analyze_elf(AnalyzeConfig {
        elf_path: &elf,
        map_path: Some(map.as_path()),
        nm_path: None,
        cppfilt_path: cppfilt.as_ref().map(NormalizedPath::as_path),
        objdump_path: None,
    })
    .await
    .unwrap()
}

/// Without `objdump` the call graph is empty. A reader who is not told that
/// reads an empty `called_by` as "nothing calls this".
#[tokio::test]
async fn a_missing_objdump_is_named_in_the_report_headers() {
    let report = report(None).await;
    assert!(
        report
            .warnings
            .iter()
            .any(|w| w.contains("no objdump available")),
        "{:?}",
        report.warnings
    );
    let missing = "no objdump available: references_to and called_by are empty";
    assert!(format_text_report(&report, 5).contains(missing));
    assert!(format_markdown_report(&report, 5).contains(missing));
}

/// A `c++filt` that cannot be run used to leave every name mangled with only
/// an invisible `tracing::warn`.
#[tokio::test]
async fn a_cppfilt_that_cannot_be_run_is_a_warning() {
    let report = report(Some(NormalizedPath::new("/nonexistent/c++filt"))).await;
    assert_eq!(report.demangler.as_deref(), Some("built-in"));
    assert!(
        report
            .warnings
            .iter()
            .any(|w| w.contains("built-in demangler")),
        "{:?}",
        report.warnings
    );
}

/// A report that explains half the image or less is silently wrong rather
/// than obviously broken.
#[test]
fn a_barely_explained_image_is_a_warning() {
    let mut report = fbuild_core::symbol_analysis::build_fine_grained_map(
        "fw".into(),
        None,
        vec![(16, 64, 'T', "entry".into())],
        vec!["entry".into()],
        Vec::new(),
    );
    report.image_flash = Some(1_024);
    report.total_flash = 64;
    let warning = coverage_warning(&report).unwrap_or_default();
    assert!(warning.contains("only 6%"), "{warning}");
    report.image_flash = Some(64);
    assert_eq!(coverage_warning(&report), None);
    let mut unknown = report.clone();
    unknown.image_flash = None;
    assert!(
        coverage_warning(&unknown).is_some_and(|w| w.contains("could not be read")),
        "the image size is what the percentage is of"
    );
}
