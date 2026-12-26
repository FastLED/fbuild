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
use crate::symbol_analyzer::{AnalyzeConfig, analyze_elf, fixture_tests};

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
    /// Firmware (ELF and map) that `link` copies to its output directory;
    /// without it the ELF is a few meaningless bytes.
    firmware: Option<&'static str>,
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
        match self.firmware {
            Some(board) => link_firmware(board, output),
            None => std::fs::write(&elf, b"\x7fELF fake")?,
        }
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

/// Leave the ELF and map of real firmware in `output`, as a link would.
fn link_firmware(board: &str, output: &Path) {
    for kind in ["elf", "map"] {
        let unpacked = fixture_tests::unpack(output, &format!("{board}.{kind}"));
        std::fs::rename(unpacked, output.join(format!("firmware.{kind}"))).unwrap();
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
        firmware: None,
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

async fn link_with_symbols(
    linker: &impl Linker,
    objects: &[PathBuf],
    output: &Path,
    perf: &mut PerfTimer,
) -> Result<crate::linker::LinkResult> {
    linker
        .link_all(objects, &[], output, &LinkExtraArgs::default(), true, perf)
        .await
}

/// `fbuild build --symbol-analysis` and `fbuild symbols` are one analysis
/// (FastLED/fbuild#2671).
#[tokio::test]
async fn requested_symbol_analysis_gives_the_report_of_the_symbols_command() {
    for board in ["uno", "teensy41", "ch32v003"] {
        let (tmp, mut linker, objects) = project();
        linker.firmware = Some(board);
        let mut perf = PerfTimer::new("link-symbols");
        perf.activate();

        let result = link_with_symbols(&linker, &objects, tmp.path(), &mut perf)
            .await
            .unwrap();

        assert!(perf.recorded("link-symbols").is_some());
        let elf = result.elf_path.unwrap();
        let direct = analyze_elf(AnalyzeConfig {
            elf_path: &elf,
            map_path: Some(&tmp.path().join("firmware.map")),
            nm_path: None,
            cppfilt_path: None,
            objdump_path: None,
        })
        .await
        .unwrap();
        let built = result.symbol_map.unwrap();
        assert!(built.total_flash > 0);
        assert_eq!(
            serde_json::to_value(&built).unwrap(),
            serde_json::to_value(&direct).unwrap(),
            "{board}"
        );
    }
}

#[tokio::test]
async fn a_failed_symbol_analysis_is_reported() {
    let (tmp, linker, objects) = project();
    let mut perf = PerfTimer::new("link-symbols");
    perf.activate();

    let error = link_with_symbols(&linker, &objects, tmp.path(), &mut perf)
        .await
        .err()
        .unwrap()
        .to_string();

    assert!(error.contains("symbol analysis failed"), "{error}");
    assert!(
        perf.recorded("link-symbols").is_some(),
        "a requested symbol pass must be timed even when it fails"
    );
}

/// A linker with a cross-project cache whose link calls are counted, so a
/// cache hit is proven by the absence of a second link rather than by timing.
struct CachedLinker {
    size_tool: PathBuf,
    cache: PathBuf,
    links: std::sync::atomic::AtomicUsize,
    builtin: Vec<String>,
    firmware: Option<&'static str>,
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
        match self.firmware {
            Some(board) => link_firmware(board, output),
            None => std::fs::write(&elf, b"\x7fELF cached")?,
        }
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
        firmware: None,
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
        firmware: None,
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

/// The cache holds only the ELF. The symbol report also needs the map, so it
/// takes a real link, in a fresh directory as well as in one whose ELF came
/// from the cache (FastLED/fbuild#2671).
#[tokio::test]
async fn symbol_analysis_links_again_when_a_restored_elf_has_no_map() {
    let cache = tempfile::TempDir::new().unwrap();
    let first = tempfile::TempDir::new().unwrap();
    let linker = CachedLinker {
        size_tool: first.path().join("size"),
        cache: cache.path().to_path_buf(),
        links: std::sync::atomic::AtomicUsize::new(0),
        builtin: Vec::new(),
        firmware: Some("uno"),
    };
    let links = || linker.links.load(std::sync::atomic::Ordering::SeqCst);
    let mut perf = PerfTimer::new("symbols");
    let plain = async |dir: &Path| {
        let objects = [object_in(dir, b"same object")];
        let mut perf = PerfTimer::new("plain");
        let extra = LinkExtraArgs::default();
        linker
            .link_all(&objects, &[], dir, &extra, false, &mut perf)
            .await
            .unwrap();
    };
    plain(first.path()).await;
    assert_eq!(links(), 1);

    let restored = tempfile::TempDir::new().unwrap();
    std::fs::write(restored.path().join("firmware.map"), "of another ELF").unwrap();
    plain(restored.path()).await;
    assert_eq!(links(), 1, "restored from the cache");
    assert!(
        !restored.path().join("firmware.map").exists(),
        "a map that does not belong to the restored ELF must not stay beside it"
    );

    let fresh = tempfile::TempDir::new().unwrap();
    for (dir, expected) in [(&restored, 2), (&fresh, 3)] {
        let object = dir.path().join("sketch.o");
        if !object.exists() {
            object_in(dir.path(), b"same object");
        }
        let result = link_with_symbols(&linker, &[object], dir.path(), &mut perf)
            .await
            .unwrap();
        assert_eq!(links(), expected);
        assert!(result.symbol_map.unwrap().map_path.is_some());
    }
}
