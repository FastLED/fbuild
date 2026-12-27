//! Sub-phase attribution for `Linker::link_all` (FastLED/fbuild#1894).
//!
//! A fresh-project ESP32 build spends ~80% of its wall time in one opaque
//! `link-convert-size` phase. These tests pin the split the engine records
//! inside it — `link-elf`, `link-convert`, `link-size`, `link-symbols` — so a
//! later refactor cannot silently collapse the attribution back to one number.
//!
//! The fixture implements `Linker`, whose methods are typed `&[PathBuf]`, so
//! this file needs `std::path::PathBuf` (see the `ban_std_pathbuf` allowlist
//! entry that names it).

use std::path::{Path, PathBuf};

use fbuild_core::{Result, SizeInfo};

use crate::linker::{LinkExtraArgs, Linker};
use crate::perf_log::PerfTimer;

/// The argv a GNU-style driver would run: what a real `link_command` returns.
fn fake_command(
    builtin: &[String],
    objects: &[PathBuf],
    archives: &[PathBuf],
    output_dir: &Path,
    extra: &LinkExtraArgs,
) -> Vec<String> {
    let mut args = vec!["fake-gcc".to_string()];
    args.extend(builtin.iter().cloned());
    args.extend(extra.flags.iter().cloned());
    args.push(format!("-o{}", output_dir.join("firmware.elf").display()));
    args.extend(
        objects
            .iter()
            .chain(archives)
            .map(|p| p.display().to_string()),
    );
    args.extend(extra.libs.iter().cloned());
    args
}

/// A linker that fabricates artifacts instead of running a toolchain, so the
/// tests measure the accounting and nothing else.
struct FakeLinker {
    size_tool: PathBuf,
    /// Flags the platform adds itself, as an MCU config JSON would.
    builtin: Vec<String>,
}

#[async_trait::async_trait]
impl Linker for FakeLinker {
    async fn archive(&self, _objects: &[PathBuf], _output: &Path) -> Result<()> {
        Ok(())
    }

    async fn link(
        &self,
        _objects: &[PathBuf],
        _archives: &[PathBuf],
        output: &Path,
        _extra: &LinkExtraArgs,
    ) -> Result<PathBuf> {
        let elf = output.join("firmware.elf");
        std::fs::write(&elf, b"\x7fELF fake")?;
        Ok(elf)
    }

    fn link_command(
        &self,
        objects: &[PathBuf],
        archives: &[PathBuf],
        output_dir: &Path,
        extra: &LinkExtraArgs,
    ) -> Vec<String> {
        fake_command(&self.builtin, objects, archives, output_dir, extra)
    }

    async fn convert_firmware(&self, _elf: &Path, output_dir: &Path) -> Result<PathBuf> {
        let bin = output_dir.join("firmware.bin");
        std::fs::write(&bin, b"fake image")?;
        Ok(bin)
    }

    async fn report_size(&self, _elf: &Path) -> Result<SizeInfo> {
        Ok(SizeInfo {
            text: 1024,
            data: 0,
            bss: 0,
            total_flash: 1024,
            total_ram: 0,
            max_flash: None,
            max_ram: None,
            ram_warning: None,
        })
    }

    fn size_tool_path(&self) -> &Path {
        self.size_tool.as_path()
    }
}

/// A directory holding one sketch object older than the link that consumes it.
fn project() -> (tempfile::TempDir, FakeLinker, Vec<PathBuf>) {
    let tmp = tempfile::TempDir::new().unwrap();
    let object = tmp.path().join("sketch.o");
    std::fs::write(&object, b"obj").unwrap();
    let past = std::time::SystemTime::now() - std::time::Duration::from_secs(60);
    std::fs::File::options()
        .write(true)
        .open(&object)
        .unwrap()
        .set_modified(past)
        .unwrap();
    let linker = FakeLinker {
        size_tool: tmp.path().join("size"),
        builtin: Vec::new(),
    };
    (tmp, linker, vec![object])
}

#[tokio::test]
async fn a_relink_records_the_link_convert_and_size_split() {
    let (tmp, linker, objects) = project();
    let mut perf = PerfTimer::new("link-subphases");
    perf.activate();

    linker
        .link_all(
            &objects,
            &[],
            tmp.path(),
            &LinkExtraArgs::default(),
            false,
            &mut perf,
        )
        .await
        .unwrap();

    for phase in ["link-elf", "link-convert", "link-size"] {
        assert!(
            perf.recorded(phase).is_some(),
            "`{phase}` must be attributed inside link_all, got nothing"
        );
    }
    assert!(
        perf.recorded("link-symbols").is_none(),
        "symbol analysis was not requested, so it must not be reported"
    );
    assert!(
        tmp.path().join("firmware.bin").exists(),
        "the conversion still has to run"
    );
}

#[tokio::test]
async fn a_reused_elf_records_the_conversion_but_not_a_link() {
    let (tmp, linker, objects) = project();
    let mut first = PerfTimer::new("link-first");
    first.activate();
    linker
        .link_all(
            &objects,
            &[],
            tmp.path(),
            &LinkExtraArgs::default(),
            false,
            &mut first,
        )
        .await
        .unwrap();

    // The ELF and its digest sidecar are current, so the second call is the
    // no-op path: it must not claim a link it never ran.
    let mut second = PerfTimer::new("link-second");
    second.activate();
    linker
        .link_all(
            &objects,
            &[],
            tmp.path(),
            &LinkExtraArgs::default(),
            false,
            &mut second,
        )
        .await
        .unwrap();

    assert!(
        second.recorded("link-elf").is_none(),
        "the ELF was reused; reporting `link-elf` would invent a relink"
    );
    assert!(second.recorded("link-convert").is_some());
    assert!(second.recorded("link-size").is_some());
}

/// A built-in link flag (MCU config JSON, board file, orchestrator code) is
/// not in `LinkExtraArgs`, yet changing it must relink (FastLED/fbuild#2042).
#[tokio::test]
async fn a_changed_builtin_link_flag_relinks() {
    let (tmp, mut linker, objects) = project();
    let extra = LinkExtraArgs::default();
    let mut first = PerfTimer::new("link-first");
    first.activate();
    linker
        .link_all(&objects, &[], tmp.path(), &extra, false, &mut first)
        .await
        .unwrap();

    linker.builtin = vec!["-Wl,--defsym=__builtin=1".to_string()];
    let mut second = PerfTimer::new("link-second");
    second.activate();
    linker
        .link_all(&objects, &[], tmp.path(), &extra, false, &mut second)
        .await
        .unwrap();

    assert!(
        second.recorded("link-elf").is_some(),
        "a changed built-in link flag must relink, not reuse the old ELF"
    );
}

/// `--symbol-analysis` used to end in `.ok()`: an analysis that could not run
/// printed nothing and the build still claimed it had (FastLED/fbuild#2671).
#[tokio::test]
async fn requested_symbol_analysis_is_attributed_and_reports_failure() {
    let (tmp, linker, objects) = project();
    let mut perf = PerfTimer::new("link-symbols");
    perf.activate();

    // `FakeLinker` writes `\x7fELF fake`, which no ELF reader can parse.
    let error = linker
        .link_all(
            &objects,
            &[],
            tmp.path(),
            &LinkExtraArgs::default(),
            true,
            &mut perf,
        )
        .await
        .unwrap_err();

    assert!(
        perf.recorded("link-symbols").is_some(),
        "a requested symbol pass must be timed even when it fails"
    );
    assert!(
        error.to_string().contains("cannot analyze"),
        "the failure must name the analysis: {error}"
    );
}

/// A linker with a cross-project cache whose link calls are counted, so a
/// cache hit is proven by the absence of a second link rather than by timing.
struct CachedLinker {
    size_tool: PathBuf,
    cache: PathBuf,
    links: std::sync::atomic::AtomicUsize,
    builtin: Vec<String>,
}

#[async_trait::async_trait]
impl Linker for CachedLinker {
    async fn archive(&self, _objects: &[PathBuf], _output: &Path) -> Result<()> {
        Ok(())
    }

    async fn link(
        &self,
        _objects: &[PathBuf],
        _archives: &[PathBuf],
        output: &Path,
        _extra: &LinkExtraArgs,
    ) -> Result<PathBuf> {
        self.links.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let elf = output.join("firmware.elf");
        std::fs::write(&elf, b"\x7fELF cached")?;
        Ok(elf)
    }

    fn link_command(
        &self,
        objects: &[PathBuf],
        archives: &[PathBuf],
        output_dir: &Path,
        extra: &LinkExtraArgs,
    ) -> Vec<String> {
        fake_command(&self.builtin, objects, archives, output_dir, extra)
    }

    async fn convert_firmware(&self, _elf: &Path, output_dir: &Path) -> Result<PathBuf> {
        let bin = output_dir.join("firmware.bin");
        std::fs::write(&bin, b"cached image")?;
        Ok(bin)
    }

    async fn report_size(&self, _elf: &Path) -> Result<SizeInfo> {
        Ok(SizeInfo {
            text: 1024,
            data: 0,
            bss: 0,
            total_flash: 1024,
            total_ram: 0,
            max_flash: None,
            max_ram: None,
            ram_warning: None,
        })
    }

    fn size_tool_path(&self) -> &Path {
        self.size_tool.as_path()
    }

    fn link_output_cache_dir(&self) -> Option<&Path> {
        Some(self.cache.as_path())
    }
}

fn object_in(dir: &Path, bytes: &[u8]) -> PathBuf {
    let object = dir.join("sketch.o");
    std::fs::write(&object, bytes).unwrap();
    object
}

#[tokio::test]
async fn an_identical_link_in_a_fresh_directory_reuses_the_cached_elf() {
    let cache = tempfile::TempDir::new().unwrap();
    let first = tempfile::TempDir::new().unwrap();
    let linker = CachedLinker {
        size_tool: first.path().join("size"),
        cache: cache.path().to_path_buf(),
        links: std::sync::atomic::AtomicUsize::new(0),
        builtin: Vec::new(),
    };
    let extra = LinkExtraArgs::default();
    let mut perf = PerfTimer::new("cache-first");
    perf.activate();
    linker
        .link_all(
            &[object_in(first.path(), b"same object")],
            &[],
            first.path(),
            &extra,
            false,
            &mut perf,
        )
        .await
        .unwrap();

    let second = tempfile::TempDir::new().unwrap();
    let mut perf2 = PerfTimer::new("cache-second");
    perf2.activate();
    let result = linker
        .link_all(
            &[object_in(second.path(), b"same object")],
            &[],
            second.path(),
            &extra,
            false,
            &mut perf2,
        )
        .await
        .unwrap();

    assert_eq!(
        linker.links.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "identical inputs in a fresh directory must not relink"
    );
    assert!(
        perf2.recorded("link-restore").is_some(),
        "the restore must be attributed"
    );
    assert_eq!(
        std::fs::read(second.path().join("firmware.elf")).unwrap(),
        b"\x7fELF cached"
    );
    assert!(
        result.bin_path.is_some(),
        "the convert leg still has to run"
    );

    // Different object bytes are a different link and must not hit.
    let third = tempfile::TempDir::new().unwrap();
    let mut perf3 = PerfTimer::new("cache-third");
    perf3.activate();
    linker
        .link_all(
            &[object_in(third.path(), b"different object")],
            &[],
            third.path(),
            &extra,
            false,
            &mut perf3,
        )
        .await
        .unwrap();
    assert_eq!(
        linker.links.load(std::sync::atomic::Ordering::SeqCst),
        2,
        "changed inputs must relink"
    );
}

/// A fresh directory must not restore an ELF linked with different built-in
/// flags, even though its objects and `LinkExtraArgs` match (FastLED/fbuild#2042).
#[tokio::test]
async fn a_changed_builtin_link_flag_misses_the_cross_project_cache() {
    let cache = tempfile::TempDir::new().unwrap();
    let first = tempfile::TempDir::new().unwrap();
    let mut linker = CachedLinker {
        size_tool: first.path().join("size"),
        cache: cache.path().to_path_buf(),
        links: std::sync::atomic::AtomicUsize::new(0),
        builtin: Vec::new(),
    };
    let extra = LinkExtraArgs::default();
    let mut perf = PerfTimer::new("cache-first");
    linker
        .link_all(
            &[object_in(first.path(), b"same object")],
            &[],
            first.path(),
            &extra,
            false,
            &mut perf,
        )
        .await
        .unwrap();

    linker.builtin = vec!["-Wl,--defsym=__builtin=1".to_string()];
    let second = tempfile::TempDir::new().unwrap();
    let mut perf2 = PerfTimer::new("cache-second");
    linker
        .link_all(
            &[object_in(second.path(), b"same object")],
            &[],
            second.path(),
            &extra,
            false,
            &mut perf2,
        )
        .await
        .unwrap();

    assert_eq!(
        linker.links.load(std::sync::atomic::Ordering::SeqCst),
        2,
        "a changed built-in link flag must relink instead of restoring"
    );
}

/// FastLED/fbuild#2656: every platform linker appends these, so `--bloat-analysis`
/// reaches GNU ld on AVR/ESP32/ESP8266/Teensy/SAMD/nRF52/Silabs/Renesas/CH32V,
/// not only on generic ARM.
#[test]
fn resolved_flags_add_noinhibit_exec_once_for_bloat_analysis() {
    use crate::linker::NOINHIBIT_EXEC;
    let on = LinkExtraArgs {
        flags: vec!["-O2".to_string()],
        bloat_analysis: true,
        ..Default::default()
    };
    assert_eq!(
        on.resolved_flags(),
        vec!["-O2".to_string(), NOINHIBIT_EXEC.to_string()]
    );
    let already = LinkExtraArgs {
        flags: vec![NOINHIBIT_EXEC.to_string()],
        bloat_analysis: true,
        ..Default::default()
    };
    assert_eq!(already.resolved_flags(), vec![NOINHIBIT_EXEC.to_string()]);
    let off = LinkExtraArgs {
        flags: vec!["-O2".to_string()],
        ..Default::default()
    };
    assert_eq!(off.resolved_flags(), vec!["-O2".to_string()]);
}

/// FastLED/fbuild#2656: a bloat-analysis link that exited non-zero still keeps
/// the ELF it wrote; without bloat mode (or without a surviving ELF) the
/// failure stays fatal.
#[test]
fn over_budget_elf_keeps_only_a_surviving_elf() {
    use crate::linker::LinkerBase;
    let work = tempfile::tempdir().unwrap();
    let elf = work.path().join("firmware.elf");
    std::fs::write(&elf, b"elf").unwrap();
    let bloat = LinkExtraArgs {
        bloat_analysis: true,
        ..Default::default()
    };
    assert_eq!(LinkerBase::over_budget_elf(&bloat, &elf), Some(elf.clone()));
    assert_eq!(
        LinkerBase::over_budget_elf(&LinkExtraArgs::default(), &elf),
        None
    );
    let missing = work.path().join("missing.elf");
    assert_eq!(LinkerBase::over_budget_elf(&bloat, &missing), None);
    let empty = work.path().join("empty.elf");
    std::fs::write(&empty, b"").unwrap();
    assert_eq!(LinkerBase::over_budget_elf(&bloat, &empty), None);
}

/// A linker that writes one real firmware image instead of a fake one, so the
/// post-link legs run against an image a board actually links.
struct FixtureLinker {
    elf_bytes: Vec<u8>,
    map_bytes: Vec<u8>,
    size_tool: PathBuf,
}

#[async_trait::async_trait]
impl Linker for FixtureLinker {
    async fn archive(&self, _objects: &[PathBuf], _output: &Path) -> Result<()> {
        Ok(())
    }

    async fn link(
        &self,
        _objects: &[PathBuf],
        _archives: &[PathBuf],
        output: &Path,
        _extra: &LinkExtraArgs,
    ) -> Result<PathBuf> {
        let elf = output.join("firmware.elf");
        std::fs::write(&elf, &self.elf_bytes)?;
        // A real link writes the map beside the ELF; the engine deletes the
        // previous one before every fresh link.
        std::fs::write(output.join("firmware.map"), &self.map_bytes)?;
        Ok(elf)
    }

    fn link_command(
        &self,
        objects: &[PathBuf],
        archives: &[PathBuf],
        output_dir: &Path,
        extra: &LinkExtraArgs,
    ) -> Vec<String> {
        fake_command(&[], objects, archives, output_dir, extra)
    }

    async fn convert_firmware(&self, _elf: &Path, output_dir: &Path) -> Result<PathBuf> {
        let bin = output_dir.join("firmware.bin");
        std::fs::write(&bin, b"fake image")?;
        Ok(bin)
    }

    async fn report_size(&self, _elf: &Path) -> Result<SizeInfo> {
        Ok(SizeInfo {
            text: 1024,
            data: 0,
            bss: 0,
            total_flash: 1024,
            total_ram: 0,
            max_flash: None,
            max_ram: None,
            ram_warning: None,
        })
    }

    fn size_tool_path(&self) -> &Path {
        self.size_tool.as_path()
    }
}

/// Unpack one `testdata/symbols` fixture into `dir` and return its bytes.
fn fixture(name: &str) -> Vec<u8> {
    let packed = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("testdata/symbols")
        .join(name);
    zstd::decode_all(std::fs::File::open(packed).unwrap()).unwrap()
}

/// `fbuild build --symbol-analysis` must emit the SAME numbers `fbuild symbols`
/// prints for the same ELF (FastLED/fbuild#2671).
///
/// The old second analyzer reported this image as 3_424 B of flash (the image
/// holds 3_582) and 126 B of RAM (110 real), because it summed `nm` sizes by
/// type letter: no `PT_LOAD` filter, no linker-marker stripping, no union
/// totals. The fixture is uno's real firmware, so both figures are known.
#[tokio::test]
async fn symbol_analysis_matches_the_standalone_report() {
    let work = tempfile::TempDir::new().unwrap();
    let linker = FixtureLinker {
        elf_bytes: fixture("uno.elf.zst"),
        map_bytes: fixture("uno.map.zst"),
        size_tool: work.path().join("avr-size"),
    };
    let object = work.path().join("sketch.o");
    std::fs::write(&object, b"obj").unwrap();

    let mut perf = PerfTimer::new("link-symbols-route");
    let linked = linker
        .link_all(
            &[object],
            &[],
            work.path(),
            &LinkExtraArgs::default(),
            true,
            &mut perf,
        )
        .await
        .unwrap();

    let map = linked
        .symbol_map
        .as_ref()
        .expect("--symbol-analysis must produce a map");
    // The invariants the old report broke.
    assert_eq!(map.image_flash, Some(3_582));
    assert_eq!(map.static_ram, Some(110));
    assert!(map.total_flash <= 3_582, "flash total {}", map.total_flash);
    assert!(map.total_ram <= 110, "ram total {}", map.total_ram);
    assert_eq!(
        fbuild_core::symbol_analysis::check_report(map),
        Vec::<String>::new()
    );

    // The standalone entry point on the same ELF must agree, exactly.
    let elf_file = work.path().join("firmware.elf");
    let map_file = work.path().join("firmware.map");
    let standalone = crate::symbol_analyzer::analyze_elf(crate::symbol_analyzer::AnalyzeConfig {
        elf_path: &elf_file,
        map_path: Some(map_file.as_path()),
        nm_path: None,
        cppfilt_path: None,
        objdump_path: None,
    })
    .await
    .unwrap();
    assert_eq!(standalone.total_flash, map.total_flash);
    assert_eq!(standalone.total_ram, map.total_ram);

    // And the report the build writes is that analysis's text, not a second
    // hand-rolled table.
    let mut log = fbuild_core::BuildLog::new();
    let report_path = work.path().join("symbol_analysis.txt");
    crate::pipeline::handle_link_result(&linked, &mut log, Some(&report_path), false);
    let report = std::fs::read_to_string(&report_path).unwrap();
    assert!(
        report.contains("Flash: 3582 B"),
        "report does not name the image: {report}"
    );
    assert!(
        report.contains(&format!("Static RAM: {} B", 110)),
        "report does not name the static RAM: {report}"
    );
    assert_eq!(
        report,
        crate::symbol_analyzer::format_text_report(&standalone, 20)
    );
}
