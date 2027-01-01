//! The symbol table is read from the ELF in process, so neither an `nm` that
//! is not on PATH nor a stale `nm_path` in build metadata changes or aborts the
//! report (FastLED/fbuild#2686).

use std::path::Path;

use fbuild_build::symbol_analyzer::{AnalyzeConfig, analyze_elf};
use fbuild_core::path::NormalizedPath;
use fbuild_core::symbol_analysis::FineGrainedSymbolMap;

use super::symbols_cmd::{find_nm_in, resolve_tool_paths_public};

/// The packaged UNO firmware the analyzer's own fixture tests read
/// (`crates/fbuild-build-engine/testdata/symbols`), unpacked so this test needs
/// no toolchain.
fn unpack_uno(root: &tempfile::TempDir) -> NormalizedPath {
    let packed = NormalizedPath::new(env!("CARGO_MANIFEST_DIR"))
        .join("../fbuild-build-engine/testdata/symbols/uno.elf.zst");
    let data = zstd::decode_all(std::fs::File::open(packed.as_path()).expect("fixture opens"))
        .expect("fixture decodes");
    let elf = NormalizedPath::new(root.path()).join("uno.elf");
    std::fs::write(elf.as_path(), data).expect("fixture writes");
    elf
}

/// Every row as `(address, size, mangled name)`, in report order.
fn rows(report: &FineGrainedSymbolMap) -> Vec<(u64, u64, String)> {
    report
        .symbols
        .iter()
        .map(|symbol| (symbol.address, symbol.size, symbol.mangled.clone()))
        .collect()
}

async fn report(elf: &Path) -> FineGrainedSymbolMap {
    analyze_elf(AnalyzeConfig {
        elf_path: elf,
        map_path: None,
        nm_path: None,
        cppfilt_path: None,
        objdump_path: None,
    })
    .await
    .expect("the ELF is read in process")
}

/// Both the stale `nm_path` route and the no-tools route must produce the same
/// rows: nothing here can run `nm`, so the numbers cannot depend on it.
#[tokio::test(flavor = "multi_thread")]
async fn a_stale_nm_path_and_no_nm_at_all_give_the_same_rows() {
    // A PATH that holds no `nm` collapses to the bare name, not an error.
    assert_eq!(find_nm_in(std::iter::empty()).to_string_lossy(), "nm");

    let root = tempfile::tempdir().expect("tempdir");
    let elf = unpack_uno(&root);

    // Build metadata naming an `nm_path` inside a toolchain cache that is gone.
    let metadata = NormalizedPath::new(root.path()).join("build_info.json");
    let stale_nm = NormalizedPath::new(root.path()).join("gone/toolchain/n.m");
    let stale = stale_nm.as_path().to_string_lossy().to_string();
    // A Windows path carries backslashes, which raw JSON cannot hold, so the
    // hint is serialized instead of pasted into a format string.
    let hint = serde_json::to_string(&stale).expect("the nm_path is JSON");
    std::fs::write(
        metadata.as_path(),
        format!(r#"{{"uno":{{"nm_path":{hint}}}}}"#),
    )
    .expect("metadata writes");
    let metadata_path = metadata.as_path().to_string_lossy().to_string();

    let (nm, _, _) = resolve_tool_paths_public(elf.as_path(), None, None, Some(&metadata_path))
        .await
        .expect("a stale nm_path is a hint, not an error");
    assert!(nm.is_none(), "no nm may be handed to the analyzer: {nm:?}");

    // The same ELF, resolved with no metadata at all.
    let (nm_without_metadata, _, _) = resolve_tool_paths_public(elf.as_path(), None, None, None)
        .await
        .expect("no metadata still resolves");
    assert!(nm_without_metadata.is_none());

    let with_stale = report(elf.as_path()).await;
    let without = report(elf.as_path()).await;
    assert!(!rows(&with_stale).is_empty(), "the fixture carries symbols");
    assert_eq!(rows(&with_stale), rows(&without));
}

/// A Windows-shaped hint (`C:\gone\toolchain\nm.exe`) is valid metadata once
/// it is serialized; the fixture that pasted a path into a format string made
/// this an invalid escape and aborted the report (FastLED/fbuild#2797).
#[tokio::test(flavor = "multi_thread")]
async fn a_backslash_hint_is_valid_metadata_and_still_only_a_hint() {
    let root = tempfile::tempdir().expect("tempdir");
    let elf = unpack_uno(&root);
    let metadata = NormalizedPath::new(root.path()).join("build_info.json");
    let hint = serde_json::to_string(r"C:\gone\toolchain\nm.exe").expect("hint is JSON");
    std::fs::write(
        metadata.as_path(),
        format!(r#"{{"uno":{{"nm_path":{hint}}}}}"#),
    )
    .expect("metadata writes");
    let metadata_path = metadata.as_path().to_string_lossy().to_string();

    let (nm, _, _) = resolve_tool_paths_public(elf.as_path(), None, None, Some(&metadata_path))
        .await
        .expect("a backslash hint is not a parse error");
    assert!(
        nm.is_none(),
        "a hint that does not exist is no tool: {nm:?}"
    );
}
