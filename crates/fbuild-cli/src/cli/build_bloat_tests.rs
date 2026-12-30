//! Unit tests for `fbuild build --bloat` (FastLED/fbuild#2654, re-landing
//! phase 5 of #434 / #441).
//!
//! Two layers: the clap surface (`--bloat` is opt-in and distinct from the
//! linker flag `--bloat-analysis`), and the post-link hook itself driven
//! through the real `fbuild bloat <input>` entry point over a packaged ELF,
//! so the wiring is proven and not just the flag.

use clap::Parser;
use fbuild_core::path::NormalizedPath;
use fbuild_core::symbol_analysis::FineGrainedSymbolMap;
use fbuild_paths::{BUILD_DIR_NAME, FBUILD_DIR_NAME};

use super::run_post_build_bloat;
use crate::cli::args::{Cli, Commands};

fn parse(argv: &[&str]) -> Cli {
    Cli::try_parse_from(argv).expect("argv parses")
}

fn build_bloat(argv: &[&str]) -> (bool, bool) {
    match parse(argv).command {
        Some(Commands::Build {
            bloat,
            bloat_analysis,
            ..
        }) => (bloat, bloat_analysis),
        _ => panic!("expected Build subcommand: {argv:?}"),
    }
}

/// `--bloat` is opt-in: a plain `fbuild build` must not run the analyzer.
#[test]
fn build_bloat_flag_defaults_to_off() {
    assert_eq!(build_bloat(&["fbuild", "build", "."]), (false, false));
    // `--bloat-analysis` is the LINKER flag (#594) and must not be mistaken
    // for the report request.
    assert_eq!(
        build_bloat(&["fbuild", "build", "--bloat-analysis", "."]),
        (false, true)
    );
}

/// `fbuild build --bloat` parses and requests the post-link report.
#[test]
fn build_bloat_flag_is_accepted() {
    assert_eq!(
        build_bloat(&["fbuild", "build", "--bloat", "."]),
        (true, false)
    );
    // Both spellings coexist without clap prefix ambiguity.
    assert_eq!(
        build_bloat(&["fbuild", "build", "--bloat", "--bloat-analysis", "."]),
        (true, true)
    );
}

/// The packaged UNO firmware the analyzer's own fixture tests read
/// (`crates/fbuild-build-engine/testdata/symbols`), unpacked so the CLI can
/// analyze a real ELF without a toolchain.
fn unpack_uno(dir: &std::path::Path) -> NormalizedPath {
    let packed = NormalizedPath::new(env!("CARGO_MANIFEST_DIR"))
        .join("../fbuild-build-engine/testdata/symbols/uno.elf.zst");
    let data = zstd::decode_all(std::fs::File::open(packed.as_path()).expect("fixture opens"))
        .expect("fixture decodes");
    let elf = NormalizedPath::new(dir).join("uno.elf");
    std::fs::write(elf.as_path(), data).expect("fixture writes");
    elf
}

/// The hook writes the default destination for the project it just built:
/// `<project>/.fbuild/build/<env>/bloat-report/` (#2751).
#[tokio::test(flavor = "multi_thread")]
async fn the_post_build_hook_writes_the_default_report_directory() {
    let root = tempfile::tempdir().expect("tempdir");
    let project = NormalizedPath::new(root.path()).join("sketch");
    let build_tree = project
        .join(FBUILD_DIR_NAME)
        .join(BUILD_DIR_NAME)
        .join("uno");
    std::fs::create_dir_all(build_tree.as_path()).expect("project tree");
    let elf = unpack_uno(build_tree.as_path());
    std::fs::rename(elf.as_path(), build_tree.join("firmware.elf").as_path())
        .expect("elf lands in the build tree");

    run_post_build_bloat(&project.to_string(), None)
        .await
        .expect("the hook is non-fatal");

    let out = build_tree.join("bloat-report");
    let json = out.join("report.json");
    let markdown = out.join("report.md");
    assert!(json.as_path().is_file(), "no report.json at {json}");
    assert!(markdown.as_path().is_file(), "no report.md at {markdown}");

    let raw = std::fs::read_to_string(json.as_path()).expect("read report.json");
    let written: FineGrainedSymbolMap = serde_json::from_str(&raw).expect("report.json parses");
    assert!(
        !written.symbols.is_empty(),
        "the default report carries no symbols"
    );
}

/// A report that cannot be produced (unresolvable input) is a warning, not a
/// build failure.
#[tokio::test(flavor = "multi_thread")]
async fn an_unanalyzable_project_does_not_fail_the_build() {
    let root = tempfile::tempdir().expect("tempdir");
    run_post_build_bloat(&root.path().to_string_lossy(), None)
        .await
        .expect("an analyzer failure must not surface as an error");
}
