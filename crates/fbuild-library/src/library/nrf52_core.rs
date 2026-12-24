//! Adafruit-family nRF52 Arduino core framework packages.
//!
//! Downloads and manages one of two nRF52 Arduino cores, selected per board
//! by [`Nrf52Framework`]:
//! - Adafruit's core from PlatformIO's registry (which includes submodules
//!   like TinyUSB pre-bundled), the default for every nRF52 board;
//! - Seeed's fork of it, the only core that ships the Seeed XIAO nRF52840
//!   variants (FastLED/fbuild#2017).
//!
//! Provides paths to: cores/nRF5, variants/, libraries/.

use std::path::{Path, PathBuf};

use crate::{CacheSubdir, Framework, PackageBase, PackageInfo};

const NRF52_CORE_VERSION: &str = "1.10601.0";
const NRF52_CORE_URL: &str = "https://dl.registry.platformio.org/download/platformio/tool/framework-arduinoadafruitnrf52/1.10601.0/framework-arduinoadafruitnrf52-1.10601.0.tar.gz";
const NRF52_CORE_SHA256: &str = "97b1d49248182ef48450833dc843eeb82c71222c813a47231ca9bfe1d30ecb37";

// Seeed's "Seeed nRF52 Boards" core (`Seeeduino:nrf52`), a fork of the
// Adafruit core that adds `variants/Seeed_XIAO_nRF52840{,_Sense}` and the
// S140 7.3.0 SoftDevice API they link against. PlatformIO's
// maxgerhardt/platform-nordicnrf52 builds the XIAO boards with an unpinned
// git mirror of it (`framework-arduinoadafruitnrf52-seeed`); fbuild pins the
// release archive instead. URL and SHA-256 are taken verbatim from Seeed's
// board-manager index, https://files.seeedstudio.com/arduino/package_seeeduino_boards_index.json.
const SEEED_NRF52_CORE_VERSION: &str = "1.1.13";
const SEEED_NRF52_CORE_URL: &str =
    "https://files.seeedstudio.com/arduino/core/nRF52/Seeed_nRF52_Boards-1.1.13.tar.bz2";
const SEEED_NRF52_CORE_SHA256: &str =
    "5243bd456e8b7a3328725e17e6c6efc9712662f5aa27b7dc807911aeb0e93071";

/// Which nRF52 Arduino core a board builds against.
///
/// Named by the PlatformIO package each one stands in for, so the board JSON
/// field `build.framework_package` and `platform_packages` overrides use the
/// same names PlatformIO does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Nrf52Framework {
    /// Adafruit's nRF52 core (`framework-arduinoadafruitnrf52`).
    Adafruit,
    /// Seeed's fork of it (`framework-arduinoadafruitnrf52-seeed`).
    Seeed,
}

impl Nrf52Framework {
    /// Every supported core, default first.
    pub const ALL: [Self; 2] = [Self::Adafruit, Self::Seeed];

    /// The PlatformIO package name this core stands in for.
    pub fn package_name(self) -> &'static str {
        match self {
            Self::Adafruit => "framework-arduinoadafruitnrf52",
            Self::Seeed => "framework-arduinoadafruitnrf52-seeed",
        }
    }

    /// Heap allocator symbols whose `--wrap` wrappers this core defines.
    ///
    /// Each core's `platform.txt` wraps exactly what its FreeRTOS `heap_3.c`
    /// implements: Adafruit's core defines `__wrap_malloc`, `__wrap_free`,
    /// `__wrap_realloc` and `__wrap_calloc`, Seeed's fork only the first two.
    /// Wrapping a symbol nothing defines turns every call to it into an
    /// undefined `__wrap_<symbol>` at link time (FastLED/fbuild#2425).
    pub fn heap_wraps(self) -> &'static [&'static str] {
        match self {
            Self::Adafruit => &["malloc", "free", "realloc", "calloc"],
            Self::Seeed => &["malloc", "free"],
        }
    }

    /// Look a core up by its PlatformIO package name.
    pub fn from_package_name(name: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|framework| framework.package_name() == name)
    }

    fn package_base(self, project_dir: &Path) -> PackageBase {
        let (name, version, url, sha256) = self.pin();
        PackageBase::new(
            name,
            version,
            url,
            url,
            Some(sha256),
            CacheSubdir::Platforms,
            project_dir,
        )
    }

    /// `(name, version, url, sha256)`; every core is checksum-pinned.
    fn pin(self) -> (&'static str, &'static str, &'static str, &'static str) {
        match self {
            Self::Adafruit => (
                "nrf52-core",
                NRF52_CORE_VERSION,
                NRF52_CORE_URL,
                NRF52_CORE_SHA256,
            ),
            Self::Seeed => (
                "nrf52-core-seeed",
                SEEED_NRF52_CORE_VERSION,
                SEEED_NRF52_CORE_URL,
                SEEED_NRF52_CORE_SHA256,
            ),
        }
    }
}

/// Adafruit-family nRF52 Arduino core framework manager.
pub struct Nrf52Cores {
    base: PackageBase,
    install_dir: Option<PathBuf>,
}

impl Nrf52Cores {
    /// Adafruit's core, the default for nRF52 boards.
    pub fn new(project_dir: &Path) -> Self {
        Self::for_framework(project_dir, Nrf52Framework::Adafruit)
    }

    /// The pinned release of the given core.
    pub fn for_framework(project_dir: &Path, framework: Nrf52Framework) -> Self {
        Self {
            base: framework.package_base(project_dir),
            install_dir: None,
        }
    }

    /// Construct with a consumer-supplied override (parsed from the env's
    /// `platform_packages` line in `platformio.ini`). The default const-pinned
    /// URL / version / checksum are replaced; `cache_subdir` and `name` are
    /// preserved. See `PackageBase::with_override` and FastLED/fbuild#681.
    pub fn with_override(project_dir: &Path, ovr: fbuild_config::PackageOverride) -> Self {
        Self::with_framework_override(project_dir, Nrf52Framework::Adafruit, ovr)
    }

    /// [`Self::with_override`] for the given core.
    pub fn with_framework_override(
        project_dir: &Path,
        framework: Nrf52Framework,
        ovr: fbuild_config::PackageOverride,
    ) -> Self {
        Self {
            base: framework.package_base(project_dir).with_override(ovr),
            install_dir: None,
        }
    }

    #[cfg(test)]
    fn with_cache_root(project_dir: &Path, cache_root: &Path) -> Self {
        Self {
            base: PackageBase::with_cache_root(
                "nrf52-core",
                NRF52_CORE_VERSION,
                NRF52_CORE_URL,
                NRF52_CORE_URL,
                Some(NRF52_CORE_SHA256),
                CacheSubdir::Platforms,
                project_dir,
                cache_root,
            ),
            install_dir: None,
        }
    }

    /// Get the resolved root directory of the core.
    fn resolved_dir(&self) -> PathBuf {
        self.install_dir
            .clone()
            .unwrap_or_else(|| find_core_root(&self.base.install_path()))
    }

    /// Validate the extracted core has required structure.
    fn validate(install_dir: &Path) -> fbuild_core::Result<()> {
        let root = find_core_root(install_dir);

        let arduino_h = root.join("cores/nRF5/Arduino.h");
        if !arduino_h.exists() {
            return Err(fbuild_core::FbuildError::PackageError(format!(
                "nRF52 core missing cores/nRF5/Arduino.h (in {})",
                root.display()
            )));
        }

        Ok(())
    }

    /// Get the core source directory for a specific core name.
    pub fn get_core_dir(&self, core_name: &str) -> PathBuf {
        self.get_cores_dir().join(core_name)
    }

    /// Get the variant directory for a specific variant name.
    ///
    /// fbuild ships Adafruit's `framework-arduinoadafruitnrf52`. PIO's board
    /// JSON for some Nordic dev kits names the variant the way *another*
    /// nRF52 Arduino framework (sandeepmistry's `arduino-nRF5`) names its
    /// variant directory — but the Adafruit framework uses different names
    /// for the same hardware. Apply a small alias map before falling back to
    /// the literal name, so PIO-matching board JSONs still resolve.
    /// See FastLED/fbuild#321.
    pub fn get_variant_dir(&self, variant_name: &str) -> PathBuf {
        resolve_nrf52_variant_dir(&self.get_variants_dir(), variant_name)
    }

    /// Get the linker script for a given script name, with MCU-aware alias
    /// resolution between PIO/sandeepmistry naming (`nrf52_xxaa.ld`) and the
    /// SoftDevice-flavored Adafruit naming (`nrf52840_s140_v{N}.ld`,
    /// `nrf52832_s132_v{N}.ld`, or `nrf52833_s140_v{N}.ld`).
    ///
    /// Adafruit nRF52 linker scripts live in `cores/nRF5/linker/`. The script
    /// name comes from the board JSON `build.arduino.ldscript` field. Boards
    /// whose JSON tracks PIO/sandeepmistry upstream declare the no-SoftDevice
    /// name `nrf52_xxaa.ld`; this resolver maps that to whichever
    /// SoftDevice-flavored script Adafruit's BSP actually ships, picking the
    /// highest available `_v{N}` version so the alias survives BSP bumps.
    /// Mirrors the variant alias approach added in #322 — same root cause:
    /// board JSONs that track PIO upstream don't match the names actually
    /// shipped by Adafruit's BSP.
    pub fn get_linker_script(&self, ldscript_name: &str, mcu: &str) -> PathBuf {
        resolve_nrf52_ldscript(&self.get_linker_dir(), ldscript_name, mcu)
    }

    /// Get the linker scripts directory (`cores/nRF5/linker/`).
    ///
    /// This must be added to the linker's library search path (`-L`) so that
    /// `INCLUDE "nrf52_common.ld"` directives in the linker scripts resolve.
    pub fn get_linker_dir(&self) -> PathBuf {
        self.resolved_dir()
            .join("cores")
            .join("nRF5")
            .join("linker")
    }

    /// List all .c, .cpp, .cc, and .s source files in the core.
    pub fn get_core_sources(&self, core_name: &str) -> Vec<PathBuf> {
        let core_dir = self.get_core_dir(core_name);
        collect_sources(&core_dir)
    }
}

#[async_trait::async_trait]
impl crate::Package for Nrf52Cores {
    async fn ensure_installed(&self) -> fbuild_core::Result<PathBuf> {
        if self.is_installed() {
            return Ok(self.resolved_dir());
        }

        let install_path = self.base.staged_install(Self::validate).await?;
        Ok(find_core_root(&install_path))
    }

    fn is_installed(&self) -> bool {
        if !self.base.is_cached() {
            return false;
        }
        let root = find_core_root(&self.base.install_path());
        root.join("cores").join("nRF5").join("Arduino.h").exists()
    }

    fn get_info(&self) -> PackageInfo {
        self.base.get_info()
    }
}

impl Framework for Nrf52Cores {
    fn get_cores_dir(&self) -> PathBuf {
        self.resolved_dir().join("cores")
    }

    fn get_variants_dir(&self) -> PathBuf {
        self.resolved_dir().join("variants")
    }

    fn get_libraries_dir(&self) -> PathBuf {
        self.resolved_dir().join("libraries")
    }
}

/// Map a PIO board-JSON variant name to the equivalent Adafruit variant
/// directory name when they differ. Returns the literal input when no alias
/// applies.
///
/// PCA10056 is Nordic's product code for the nRF52840-DK; Adafruit's
/// framework ships `variants/pca10056/` for that board. PIO's nordicnrf52
/// platform follows sandeepmistry's `arduino-nRF5` naming (`nRF52DK`) — when
/// the board JSON tracks PIO upstream, we need this alias to find the
/// matching directory in Adafruit's tree.
///
/// Keep this map small and only add entries for board JSONs that we ship.
fn nrf52_variant_alias(variant_name: &str) -> Option<&'static str> {
    match variant_name {
        // nRF52840-DK: PIO/sandeepmistry name -> Adafruit/PCA product-code name.
        "nRF52DK" => Some("pca10056"),
        _ => None,
    }
}

/// Resolve a variant directory under `variants_dir`, honoring the literal
/// name first, then any PIO->Adafruit alias. Returns the literal path when
/// neither exists so the eventual file-open error surfaces with a meaningful
/// directory name.
fn resolve_nrf52_variant_dir(variants_dir: &Path, variant_name: &str) -> PathBuf {
    let primary = variants_dir.join(variant_name);
    if primary.is_dir() {
        return primary;
    }
    if let Some(aliased) = nrf52_variant_alias(variant_name) {
        let candidate = variants_dir.join(aliased);
        if candidate.is_dir() {
            return candidate;
        }
    }
    primary
}

/// Pick the highest-version `<prefix>v{N}[...].ld` file in `linker_dir`,
/// or `None` if no candidates exist. Used by the PIO->Adafruit ldscript
/// alias to survive BSP version bumps (e.g. v6 today, v7 tomorrow)
/// without re-editing this file.
fn pick_highest_version_ldscript(linker_dir: &Path, prefix: &str) -> Option<PathBuf> {
    let entries = std::fs::read_dir(linker_dir).ok()?;
    let mut best: Option<(u32, PathBuf)> = None;
    for entry in entries.flatten() {
        let raw = entry.file_name();
        let name = raw.to_string_lossy();
        if !name.ends_with(".ld") {
            continue;
        }
        let Some(rest) = name.strip_prefix(prefix) else {
            continue;
        };
        let Some(after_v) = rest.strip_prefix('v') else {
            continue;
        };
        let digit_end = after_v
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(after_v.len());
        if let Ok(version) = after_v[..digit_end].parse::<u32>() {
            if best.as_ref().is_none_or(|(b, _)| version > *b) {
                best = Some((version, entry.path()));
            }
        }
    }
    best.map(|(_, p)| p)
}

/// Resolve a linker script path under `linker_dir`, honoring the literal
/// name first, then any PIO->Adafruit alias keyed by MCU. Returns the
/// literal path when neither exists so the eventual file-open error has a
/// meaningful name.
///
/// PlatformIO's `nrf52_xxaa.ld` and `nrf52833_xxaa.ld` aliases select
/// Adafruit's SoftDevice script for the corresponding MCU. Choose the
/// highest available version so the alias survives BSP updates.
fn resolve_nrf52_ldscript(linker_dir: &Path, ldscript_name: &str, mcu: &str) -> PathBuf {
    let primary = linker_dir.join(ldscript_name);
    if primary.is_file() {
        return primary;
    }
    let mcu_lower = mcu.to_ascii_lowercase();
    let prefix = match ldscript_name {
        "nrf52_xxaa.ld" if mcu_lower.starts_with("nrf52840") => "nrf52840_s140_",
        "nrf52_xxaa.ld" if mcu_lower.starts_with("nrf52832") => "nrf52832_s132_",
        "nrf52_xxaa.ld" | "nrf52833_xxaa.ld" if mcu_lower.starts_with("nrf52833") => {
            "nrf52833_s140_"
        }
        _ => return primary,
    };
    if let Some(path) = pick_highest_version_ldscript(linker_dir, prefix) {
        tracing::info!(
            "nrf52: aliasing PIO ldscript `{}` -> `{}` for mcu `{}`",
            ldscript_name,
            path.file_name().unwrap_or_default().to_string_lossy(),
            mcu,
        );
        return path;
    }
    primary
}

/// Find the actual core root inside an extracted archive.
///
/// GitHub archives extract as `Adafruit_nRF52_Arduino-1.6.1/` with the core inside.
fn find_core_root(install_dir: &Path) -> PathBuf {
    if install_dir.join("cores").exists() {
        return install_dir.to_path_buf();
    }

    if let Ok(entries) = std::fs::read_dir(install_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() && path.join("cores").exists() {
                return path;
            }
        }
    }

    install_dir.to_path_buf()
}

/// Collect .c, .cpp, .cc, and .s source files from a directory (non-recursive).
fn collect_sources(dir: &Path) -> Vec<PathBuf> {
    let mut sources = Vec::new();
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_file() {
                let ext = path
                    .extension()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .to_lowercase();
                if matches!(ext.as_str(), "c" | "cpp" | "cc" | "s") {
                    sources.push(path);
                }
            }
        }
    }
    sources.sort();
    sources
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Package;

    #[test]
    fn every_core_archive_is_checksum_pinned() {
        let tmp = tempfile::TempDir::new().unwrap();
        for framework in Nrf52Framework::ALL {
            let cores = Nrf52Cores::for_framework(tmp.path(), framework);
            let checksum = cores.base.checksum.as_deref().unwrap_or_default();
            assert_eq!(checksum.len(), 64, "{framework:?} is not pinned");
        }
    }

    #[test]
    fn test_nrf52_cores_not_installed() {
        let tmp = tempfile::TempDir::new().unwrap();
        let core = Nrf52Cores::with_cache_root(tmp.path(), &tmp.path().join("cache"));
        assert!(!core.is_installed());
    }

    #[test]
    fn test_find_core_root_direct() {
        let tmp = tempfile::TempDir::new().unwrap();
        std::fs::create_dir_all(tmp.path().join("cores/nRF5")).unwrap();
        assert_eq!(find_core_root(tmp.path()), tmp.path().to_path_buf());
    }

    #[test]
    fn test_find_core_root_nested() {
        let tmp = tempfile::TempDir::new().unwrap();
        let nested = tmp.path().join("Adafruit_nRF52_Arduino-1.6.1");
        std::fs::create_dir_all(nested.join("cores/nRF5")).unwrap();
        assert_eq!(find_core_root(tmp.path()), nested);
    }

    #[test]
    fn test_get_linker_script() {
        let tmp = tempfile::TempDir::new().unwrap();
        std::fs::create_dir_all(tmp.path().join("cores/nRF5/linker")).unwrap();
        let core = Nrf52Cores::new(tmp.path());
        let ld = core.get_linker_script("nrf52840_s140_v6.ld", "nrf52840");
        assert!(ld.to_string_lossy().contains("nrf52840_s140_v6.ld"));
        assert!(ld.to_string_lossy().contains("linker"));
    }

    #[test]
    fn nrf52833_platformio_names_resolve_to_the_latest_matching_script() {
        let dir = tempfile::tempdir().unwrap();
        for script in [
            "nrf52832_s132_v6.ld",
            "nrf52833_s140_v6.ld",
            "nrf52833_s140_v7.ld",
            "nrf52840_s140_v6.ld",
        ] {
            std::fs::write(dir.path().join(script), "").unwrap();
        }
        for alias in ["nrf52833_xxaa.ld", "nrf52_xxaa.ld"] {
            assert_eq!(
                resolve_nrf52_ldscript(dir.path(), alias, "NRF52833"),
                dir.path().join("nrf52833_s140_v7.ld")
            );
        }
        assert_eq!(
            resolve_nrf52_ldscript(dir.path(), "nrf52_xxaa.ld", "nrf52832"),
            dir.path().join("nrf52832_s132_v6.ld")
        );
        assert_eq!(
            resolve_nrf52_ldscript(dir.path(), "nrf52_xxaa.ld", "nrf52840"),
            dir.path().join("nrf52840_s140_v6.ld")
        );
    }

    #[test]
    fn test_get_linker_dir() {
        let tmp = tempfile::TempDir::new().unwrap();
        std::fs::create_dir_all(tmp.path().join("cores/nRF5/linker")).unwrap();
        let core = Nrf52Cores::new(tmp.path());
        let dir = core.get_linker_dir();
        assert!(dir.ends_with("linker"));
    }

    #[test]
    fn test_collect_sources() {
        let tmp = tempfile::TempDir::new().unwrap();
        std::fs::write(tmp.path().join("main.cpp"), "").unwrap();
        std::fs::write(tmp.path().join("wiring.c"), "").unwrap();
        std::fs::write(tmp.path().join("startup.S"), "").unwrap();
        std::fs::write(tmp.path().join("header.h"), "").unwrap();
        let sources = collect_sources(tmp.path());
        assert_eq!(sources.len(), 3);
    }

    #[test]
    fn test_validate_missing_arduino_h() {
        let tmp = tempfile::TempDir::new().unwrap();
        let result = Nrf52Cores::validate(tmp.path());
        assert!(result.is_err());
    }

    /// FastLED/fbuild#321: nrf52840_dk board JSON says `variant = "nRF52DK"`
    /// (the sandeepmistry/PIO name), but fbuild installs Adafruit's framework
    /// which uses `variants/pca10056/` for the same hardware. The resolver
    /// must accept the PIO name and resolve it to the Adafruit-equivalent
    /// directory.
    #[test]
    fn nrf52dk_variant_resolves_to_pca10056_when_pio_name_missing() {
        let tmp = tempfile::TempDir::new().unwrap();
        let variants_dir = tmp.path().join("variants");
        std::fs::create_dir_all(variants_dir.join("pca10056")).unwrap();

        let resolved = resolve_nrf52_variant_dir(&variants_dir, "nRF52DK");
        assert_eq!(resolved, variants_dir.join("pca10056"));
    }

    /// Sanity: when the literal variant dir *does* exist (e.g. Adafruit's own
    /// `feather_nrf52840_sense`), honor it directly without alias lookup.
    #[test]
    fn variant_uses_literal_name_when_present() {
        let tmp = tempfile::TempDir::new().unwrap();
        let variants_dir = tmp.path().join("variants");
        std::fs::create_dir_all(variants_dir.join("feather_nrf52840_sense")).unwrap();

        let resolved = resolve_nrf52_variant_dir(&variants_dir, "feather_nrf52840_sense");
        assert_eq!(resolved, variants_dir.join("feather_nrf52840_sense"));
    }

    /// When neither the literal name nor any alias exists, return the literal
    /// so the eventual file-open error has a meaningful path.
    #[test]
    fn variant_returns_literal_when_no_match() {
        let tmp = tempfile::TempDir::new().unwrap();
        let variants_dir = tmp.path().join("variants");
        std::fs::create_dir_all(&variants_dir).unwrap();

        let resolved = resolve_nrf52_variant_dir(&variants_dir, "totally_unknown_board");
        assert_eq!(resolved, variants_dir.join("totally_unknown_board"));
    }

    /// An aliased name (nRF52DK) that exists literally on disk should still
    /// take the literal path — the alias is only a fallback.
    #[test]
    fn aliased_name_prefers_literal_when_present() {
        let tmp = tempfile::TempDir::new().unwrap();
        let variants_dir = tmp.path().join("variants");
        std::fs::create_dir_all(variants_dir.join("nRF52DK")).unwrap();
        std::fs::create_dir_all(variants_dir.join("pca10056")).unwrap();

        let resolved = resolve_nrf52_variant_dir(&variants_dir, "nRF52DK");
        assert_eq!(resolved, variants_dir.join("nRF52DK"));
    }

    /// nrf52840_dk board JSON says `ldscript = "nrf52_xxaa.ld"` but Adafruit's
    /// BSP ships `nrf52840_s140_v6.ld`. Resolver must accept the PIO name and
    /// fall back to the Adafruit script that matches the board's MCU.
    #[test]
    fn nrf52_xxaa_ld_resolves_to_s140_for_nrf52840() {
        let tmp = tempfile::TempDir::new().unwrap();
        let linker_dir = tmp.path().join("linker");
        std::fs::create_dir_all(&linker_dir).unwrap();
        std::fs::write(linker_dir.join("nrf52840_s140_v6.ld"), "").unwrap();

        let resolved = resolve_nrf52_ldscript(&linker_dir, "nrf52_xxaa.ld", "nrf52840");
        assert_eq!(resolved, linker_dir.join("nrf52840_s140_v6.ld"));
    }

    /// When the BSP ships multiple `_v{N}.ld` versions, prefer the newest.
    /// Protects against future BSP bumps from v6 -> v7 silently regressing
    /// to the no-alias failure path. Mirrors what Adafruit's xiaoble_adafruit
    /// JSON already needs today (it declares `_v7`).
    #[test]
    fn nrf52_xxaa_ld_picks_highest_s140_version() {
        let tmp = tempfile::TempDir::new().unwrap();
        let linker_dir = tmp.path().join("linker");
        std::fs::create_dir_all(&linker_dir).unwrap();
        std::fs::write(linker_dir.join("nrf52840_s140_v6.ld"), "").unwrap();
        std::fs::write(linker_dir.join("nrf52840_s140_v7.ld"), "").unwrap();

        let resolved = resolve_nrf52_ldscript(&linker_dir, "nrf52_xxaa.ld", "nrf52840");
        assert_eq!(resolved, linker_dir.join("nrf52840_s140_v7.ld"));
    }

    /// Same alias gate but for nrf52832 boards — fall back to the s132 script.
    #[test]
    fn nrf52_xxaa_ld_resolves_to_s132_for_nrf52832() {
        let tmp = tempfile::TempDir::new().unwrap();
        let linker_dir = tmp.path().join("linker");
        std::fs::create_dir_all(&linker_dir).unwrap();
        std::fs::write(linker_dir.join("nrf52832_s132_v6.ld"), "").unwrap();

        let resolved = resolve_nrf52_ldscript(&linker_dir, "nrf52_xxaa.ld", "nrf52832");
        assert_eq!(resolved, linker_dir.join("nrf52832_s132_v6.ld"));
    }

    /// When the literal ldscript exists, prefer it — alias is only a fallback.
    #[test]
    fn ldscript_uses_literal_name_when_present() {
        let tmp = tempfile::TempDir::new().unwrap();
        let linker_dir = tmp.path().join("linker");
        std::fs::create_dir_all(&linker_dir).unwrap();
        std::fs::write(linker_dir.join("nrf52840_s140_v6.ld"), "").unwrap();

        let resolved = resolve_nrf52_ldscript(&linker_dir, "nrf52840_s140_v6.ld", "nrf52840");
        assert_eq!(resolved, linker_dir.join("nrf52840_s140_v6.ld"));
    }

    /// When neither literal nor alias exists, return the literal so the
    /// eventual file-open error has a meaningful name.
    #[test]
    fn ldscript_returns_literal_when_no_match() {
        let tmp = tempfile::TempDir::new().unwrap();
        let linker_dir = tmp.path().join("linker");
        std::fs::create_dir_all(&linker_dir).unwrap();

        let resolved = resolve_nrf52_ldscript(&linker_dir, "unknown_board.ld", "nrf52840");
        assert_eq!(resolved, linker_dir.join("unknown_board.ld"));
    }

    /// When both the literal name AND the alias target exist, prefer the
    /// literal. Mirrors `aliased_name_prefers_literal_when_present` for
    /// variants — locks in the "literal-first" contract so a user who
    /// explicitly writes `nrf52_xxaa.ld` AND ships their own (no-SoftDevice)
    /// build of that script will get what they asked for.
    #[test]
    fn ldscript_prefers_literal_when_both_exist() {
        let tmp = tempfile::TempDir::new().unwrap();
        let linker_dir = tmp.path().join("linker");
        std::fs::create_dir_all(&linker_dir).unwrap();
        std::fs::write(linker_dir.join("nrf52_xxaa.ld"), "").unwrap();
        std::fs::write(linker_dir.join("nrf52840_s140_v6.ld"), "").unwrap();

        let resolved = resolve_nrf52_ldscript(&linker_dir, "nrf52_xxaa.ld", "nrf52840");
        assert_eq!(resolved, linker_dir.join("nrf52_xxaa.ld"));
    }

    /// MCU outside the {52832, 52840} aliases just returns the literal.
    #[test]
    fn ldscript_alias_only_applies_to_known_mcus() {
        let tmp = tempfile::TempDir::new().unwrap();
        let linker_dir = tmp.path().join("linker");
        std::fs::create_dir_all(&linker_dir).unwrap();
        std::fs::write(linker_dir.join("nrf52840_s140_v6.ld"), "").unwrap();

        // nrf52833 — not in the alias map — should NOT pick up the 840 script.
        let resolved = resolve_nrf52_ldscript(&linker_dir, "nrf52_xxaa.ld", "nrf52833");
        assert_eq!(resolved, linker_dir.join("nrf52_xxaa.ld"));
    }
}
