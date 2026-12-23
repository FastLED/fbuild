//! ESP32 toolchain package — RISC-V or Xtensa GCC from Espressif.
//!
//! Two toolchain families based on MCU architecture:
//! - **RISC-V** (`riscv32-esp-elf`): ESP32-C2/C3/C5/C6/H2/P4
//! - **Xtensa** (`xtensa-esp-elf`): ESP32/S2/S3
//!
//! Toolchain binaries are downloaded from Espressif's GitHub releases.

use std::path::{Path, PathBuf};

use fbuild_core::path::NormalizedPath;

use crate::{CacheSubdir, PackageBase, PackageInfo, Toolchain};

/// ESP32 toolchain version (matches pioarduino).
const ESP32_TOOLCHAIN_VERSION: &str = "14.2.0_20241119";

/// Tools the compiler driver needs beside it.
///
/// `as` is load-bearing, not book-keeping: the nested Xtensa/RISC-V driver
/// resolves `as` from its own install tree, and when that copy is missing it
/// silently falls back to whatever `as` sits on `PATH` — the HOST assembler,
/// which rejects the target flag set part-way into a build
/// (`as: unrecognized option '--longcalls'`, FastLED/fbuild#2556).
const REQUIRED_TOOLS: [&str; 6] = ["gcc", "g++", "as", "ar", "objcopy", "size"];

/// Ask `<prefix>gcc` which assembler it will actually run, and refuse an answer
/// that leaves the toolchain tree.
///
/// A chip-slice install that shipped without its own `as` used to pass the
/// file-only check and then fail mid-build on the host assembler, so install
/// acceptance (and every cache hit) now proves the resolution instead of
/// assuming it (FastLED/fbuild#2556).
fn probe_assembler(root: &Path, prefix: &str) -> fbuild_core::Result<NormalizedPath> {
    let gcc = tool_binary(&root.join("bin"), &format!("{}gcc", prefix));
    let gcc_arg = gcc.display().to_string();
    let args: [&str; 2] = [&gcc_arg, "-print-prog-name=as"];
    // A spawn failure is the same verdict as a non-zero exit: the install
    // cannot name its assembler, so report it in those terms (a truncated or
    // non-executable gcc is exactly what a partial extract looks like).
    let output = fbuild_core::subprocess::run_command_blocking(
        &args,
        None,
        None,
        Some(std::time::Duration::from_secs(30)),
    )
    .map_err(|error| {
        fbuild_core::FbuildError::PackageError(format!(
            "ESP32 toolchain compiler {} could not report its assembler (-print-prog-name=as): {}",
            gcc.display(),
            error
        ))
    })?;
    if !output.success() {
        return Err(fbuild_core::FbuildError::PackageError(format!(
            "ESP32 toolchain compiler {} could not report its assembler (-print-prog-name=as): {}",
            gcc.display(),
            output.stderr.trim()
        )));
    }
    classify_assembler(&output.stdout, root)
}

/// Classify a compiler's `-print-prog-name=as` answer against `root`.
///
/// Only an absolute path that resolves inside the toolchain tree is accepted.
/// A bare `as` is a `PATH` lookup — the host assembler — and an absolute path
/// outside the tree is the same failure with a longer spelling. The failure
/// message carries the resolution and the root so a broken cache can be
/// identified from the build log alone.
fn classify_assembler(reported: &str, root: &Path) -> fbuild_core::Result<NormalizedPath> {
    let reported = reported.lines().next().unwrap_or("").trim();
    if reported.is_empty() {
        return Err(fbuild_core::FbuildError::PackageError(format!(
            "ESP32 toolchain at {} reported no assembler (-print-prog-name=as was empty)",
            root.display()
        )));
    }

    // Compare on the platform comparison key: it folds case on Windows and
    // macOS and normalizes separators, so the driver's own spelling of its
    // install path matches the caller's.
    // `normalize_for_key` renders separators as `/` on every platform, so the
    // component boundary is a literal `/` here (never `MAIN_SEPARATOR`).
    let root_key = fbuild_core::path::normalize_for_key(root);
    let reported_path = Path::new(reported);
    let reported_key = fbuild_core::path::normalize_for_key(reported_path);
    let inside = reported_path.is_absolute()
        && (reported_key == root_key || reported_key.starts_with(&format!("{}/", root_key)));
    if !inside {
        return Err(fbuild_core::FbuildError::PackageError(format!(
            "ESP32 toolchain at {} resolves its assembler to `{}`, which is outside the toolchain: that is the host assembler, and it rejects the target flag set (`as: unrecognized option '--longcalls'`). Remove {} to reinstall (FastLED/fbuild#2556).",
            root.display(),
            reported,
            root.display()
        )));
    }

    let assembler = NormalizedPath::new(fbuild_core::path::normalize(reported_path));
    if !assembler.as_path().is_file() {
        return Err(fbuild_core::FbuildError::PackageError(format!(
            "ESP32 toolchain assembler reported by {} does not exist: {}",
            root.join("bin").display(),
            assembler.as_path().display()
        )));
    }
    Ok(assembler)
}

/// ESP32 toolchain manager.
///
/// Handles both RISC-V and Xtensa toolchains based on MCU architecture.
pub struct Esp32Toolchain {
    base: PackageBase,
    install_dir: Option<PathBuf>,
    /// Binary prefix: "riscv32-esp-elf-" or "xtensa-esp-elf-"
    prefix: String,
}

impl Esp32Toolchain {
    /// Create a new ESP32 toolchain (legacy, hardcoded URLs — used by tests).
    ///
    /// - `is_riscv`: true for C2/C3/C5/C6/P4, false for ESP32/S3
    /// - `prefix`: "riscv32-esp-elf-" or "xtensa-esp-elf-"
    pub fn new(project_dir: &Path, is_riscv: bool, prefix: &str) -> Self {
        let (url, checksum) = platform_package(is_riscv);
        let name = if is_riscv {
            "esp32-riscv-gcc"
        } else {
            "esp32-xtensa-gcc"
        };

        Self {
            base: PackageBase::new(
                name,
                ESP32_TOOLCHAIN_VERSION,
                &url,
                &url,
                checksum.as_deref(),
                CacheSubdir::Toolchains,
                project_dir,
            )
            .with_compact_windows_install(),
            install_dir: None,
            prefix: prefix.to_string(),
        }
    }

    #[cfg(test)]
    fn with_cache_root(
        project_dir: &Path,
        cache_root: &Path,
        is_riscv: bool,
        prefix: &str,
    ) -> Self {
        let (url, checksum) = platform_package(is_riscv);
        let name = if is_riscv {
            "esp32-riscv-gcc"
        } else {
            "esp32-xtensa-gcc"
        };
        Self {
            base: PackageBase::with_cache_root(
                name,
                ESP32_TOOLCHAIN_VERSION,
                &url,
                &url,
                checksum.as_deref(),
                CacheSubdir::Toolchains,
                project_dir,
                cache_root,
            )
            .with_compact_windows_install(),
            install_dir: None,
            prefix: prefix.to_string(),
        }
    }

    /// Create an ESP32 toolchain from a metadata-resolved URL.
    ///
    /// This is the preferred constructor — the orchestrator resolves the
    /// actual download URL from platform.json → tools.json, then passes
    /// the resolved URL and SHA256 here.
    pub fn from_resolved(
        project_dir: &Path,
        url: &str,
        checksum: Option<&str>,
        is_riscv: bool,
        prefix: &str,
    ) -> Self {
        let name = if is_riscv {
            "esp32-riscv-gcc"
        } else {
            "esp32-xtensa-gcc"
        };

        // Use the toolchain name as cache key for stability across URL changes
        let cache_key = if is_riscv {
            "toolchain-riscv32-esp"
        } else {
            "toolchain-xtensa-esp-elf"
        };

        // Extract a version string from the URL (e.g., "14.2.0_20241119")
        let version = extract_version_from_url(url);

        Self {
            base: PackageBase::new(
                name,
                &version,
                url,
                cache_key,
                checksum,
                CacheSubdir::Toolchains,
                project_dir,
            )
            .with_compact_windows_install(),
            install_dir: None,
            prefix: prefix.to_string(),
        }
    }

    /// Construct from the exact host payload published by the PlatformIO
    /// registry. Its identity includes the package, version, host and digest
    /// so per-MCU releases never collide with the unified toolchain cache.
    ///
    /// Pass `<name>#<identity>` as `cache_key` so `url_stem` uses the short
    /// package name (e.g. `toolchain-xtensa-esp32`) instead of a 64-char
    /// SHA-256 directory component, while `hash_url` still hashes the full
    /// identity. Keeping the stem short avoids pushing legacy MinGW GCC's
    /// unnormalized `bin/../lib/gcc/.../as.exe` lookup past Windows
    /// `MAX_PATH` (260 chars, FastLED/fbuild#2563).
    pub fn from_registry_payload(
        project_dir: &Path,
        payload: &fbuild_core::platformio_package::ResolvedPayload,
        prefix: &str,
    ) -> Self {
        let cache_key = format!("{}#{}", payload.name, payload.cache_identity());
        Self {
            base: PackageBase::new(
                &payload.name,
                &payload.version,
                &payload.url,
                &cache_key,
                Some(&payload.sha256),
                CacheSubdir::Toolchains,
                project_dir,
            )
            .with_compact_windows_install(),
            install_dir: None,
            prefix: prefix.to_string(),
        }
    }

    /// Prefer a published per-chip slice of the unified toolchain for `chip`
    /// (FastLED/fbuild#1944). The install lands in a chip-scoped cache
    /// directory, because a slice holds ONE chip's SDK libs; a whole archive
    /// keeps the shared directory that serves every chip.
    pub fn with_slice_variant(mut self, chip: &str) -> Self {
        self.base = self.base.with_slice_variant(chip);
        self
    }

    /// The chip-scoped install directory this toolchain will use, or `None`
    /// when it installs the whole archive into the shared directory.
    ///
    /// `None` on the Xtensa path means the caller never said which chip it
    /// builds for, so no published slice can be selected and every build
    /// downloads the whole archive (FastLED/fbuild#1944, #1961).
    pub fn chip_install_path(&self) -> Option<NormalizedPath> {
        self.base.chip_install_path()
    }

    /// The assembler the installed driver will actually run.
    ///
    /// Acceptance refuses an install whose driver answers outside the tree,
    /// and every cache hit is probed again; this exposes the same answer to
    /// the build log. Without it the resolution only reached the operator
    /// through `as: unrecognized option '--longcalls'`, which names no path
    /// at all, so a failed CI log needed a second investigation
    /// (FastLED/fbuild#2556).
    pub fn assembler_resolution(&self) -> fbuild_core::Result<NormalizedPath> {
        probe_assembler(&self.resolved_dir(), &self.prefix)
    }

    /// Get the resolved install directory, or compute it.
    fn resolved_dir(&self) -> PathBuf {
        self.install_dir
            .clone()
            .unwrap_or_else(|| find_bin_root(&self.base.installed_path()))
    }

    /// Validate the toolchain installation.
    fn validate_install(install_dir: &Path, prefix: &str) -> fbuild_core::Result<()> {
        let root = find_bin_root(install_dir);
        let bin_dir = root.join("bin");

        if !bin_dir.exists() {
            return Err(fbuild_core::FbuildError::PackageError(format!(
                "ESP32 toolchain bin directory not found at {}",
                bin_dir.display()
            )));
        }

        for tool in REQUIRED_TOOLS {
            let tool_path = tool_binary(&bin_dir, &format!("{}{}", prefix, tool));
            if !tool_path.exists() {
                return Err(fbuild_core::FbuildError::PackageError(format!(
                    "required tool {}{} not found at {}",
                    prefix,
                    tool,
                    tool_path.display()
                )));
            }
        }

        // `as` being present is not enough: the compiler driver decides which
        // assembler it runs, and a driver that answers outside the tree is
        // running the host assembler (FastLED/fbuild#2556).
        probe_assembler(&root, prefix)?;

        Ok(())
    }
}

#[async_trait::async_trait]
impl crate::Package for Esp32Toolchain {
    async fn ensure_installed(&self) -> fbuild_core::Result<PathBuf> {
        if self.is_installed() {
            let root = self.resolved_dir();
            // `staged_install` hands back a complete cache hit without ever
            // re-running `validate_install`, so the assembler probe has to run
            // on this path too — otherwise a toolchain whose `as` disappeared
            // (or a slice that shipped without one) keeps building until the
            // host assembler rejects a target flag mid-build (FastLED/fbuild#2556).
            probe_assembler(&root, &self.prefix)?;
            return Ok(root);
        }

        let prefix = self.prefix.clone();
        let install_path = self
            .base
            .staged_install(|dir| Self::validate_install(dir, &prefix))
            .await?;

        Ok(find_bin_root(&install_path))
    }

    fn is_installed(&self) -> bool {
        if !self.base.is_cached() {
            return false;
        }
        let root = find_bin_root(&self.base.installed_path());
        tool_binary(&root.join("bin"), &format!("{}gcc", self.prefix)).exists()
    }

    fn get_info(&self) -> PackageInfo {
        self.base.get_info()
    }
}

impl Toolchain for Esp32Toolchain {
    fn get_gcc_path(&self) -> PathBuf {
        tool_binary(
            &self.resolved_dir().join("bin"),
            &format!("{}gcc", self.prefix),
        )
    }

    fn get_gxx_path(&self) -> PathBuf {
        tool_binary(
            &self.resolved_dir().join("bin"),
            &format!("{}g++", self.prefix),
        )
    }

    fn get_ar_path(&self) -> PathBuf {
        tool_binary(
            &self.resolved_dir().join("bin"),
            &format!("{}ar", self.prefix),
        )
    }

    fn get_objcopy_path(&self) -> PathBuf {
        tool_binary(
            &self.resolved_dir().join("bin"),
            &format!("{}objcopy", self.prefix),
        )
    }

    fn get_size_path(&self) -> PathBuf {
        tool_binary(
            &self.resolved_dir().join("bin"),
            &format!("{}size", self.prefix),
        )
    }

    fn get_bin_dir(&self) -> PathBuf {
        self.resolved_dir().join("bin")
    }
}

/// A platform-specific ESP32 toolchain package entry.
///
/// `filename_suffix` is the tail of the asset name Espressif actually
/// publishes on `github.com/espressif/crosstool-NG/releases` for this release
/// (`<arch>-<version>-<filename_suffix>`). It is NOT the PlatformIO host key
/// (`linux-amd64`, `macos-arm64`, ...): the two spellings diverge, and pairing
/// them produced 404s for every platform.
struct Esp32PlatformPackage {
    filename_suffix: &'static str,
    /// SHA-256 checksum. `None` = skip verification (not yet captured).
    checksum: Option<&'static str>,
}

/// All platform variants for the ESP32 toolchain — no `cfg!` so tests can
/// validate every entry regardless of which platform runs the test.
fn all_platform_packages() -> [(&'static str, Esp32PlatformPackage); 5] {
    [
        (
            "windows",
            Esp32PlatformPackage {
                filename_suffix: "x86_64-w64-mingw32.zip",
                // TODO: capture real checksum from Windows CI run
                checksum: None,
            },
        ),
        (
            "macos-arm64",
            Esp32PlatformPackage {
                filename_suffix: "aarch64-apple-darwin.tar.xz",
                // TODO: capture real checksum from macOS ARM CI run
                checksum: None,
            },
        ),
        (
            "macos-x86_64",
            Esp32PlatformPackage {
                filename_suffix: "x86_64-apple-darwin.tar.xz",
                // TODO: capture real checksum from macOS x86_64 CI run
                checksum: None,
            },
        ),
        (
            "linux-aarch64",
            Esp32PlatformPackage {
                filename_suffix: "aarch64-linux-gnu.tar.xz",
                // TODO: capture real checksum from aarch64 CI run
                checksum: None,
            },
        ),
        (
            "linux-x86_64",
            Esp32PlatformPackage {
                filename_suffix: "x86_64-linux-gnu.tar.xz",
                // TODO: capture real checksum from Linux x86_64 CI run
                checksum: None,
            },
        ),
    ]
}

/// Get the platform-specific download URL and optional checksum for RISC-V or Xtensa.
fn platform_package(is_riscv: bool) -> (String, Option<String>) {
    let arch_name = if is_riscv {
        "riscv32-esp-elf"
    } else {
        "xtensa-esp-elf"
    };

    let key = if fbuild_core::platform::host::is_windows() {
        "windows"
    } else if fbuild_core::platform::host::is_macos() {
        if fbuild_core::platform::host::current().arch()
            == fbuild_core::platform::host::HostArch::Aarch64
        {
            "macos-arm64"
        } else {
            "macos-x86_64"
        }
    } else if fbuild_core::platform::host::current().arch()
        == fbuild_core::platform::host::HostArch::Aarch64
    {
        "linux-aarch64"
    } else {
        "linux-x86_64"
    };

    let packages = all_platform_packages();
    let (_, pkg) = packages
        .iter()
        .find(|(k, _)| *k == key)
        .expect("no ESP32 package for current platform");

    let url = format!(
        "https://github.com/espressif/crosstool-NG/releases/download/esp-{version}/{arch}-{version}-{suffix}",
        version = ESP32_TOOLCHAIN_VERSION,
        arch = arch_name,
        suffix = pkg.filename_suffix,
    );

    (url, pkg.checksum.map(|s| s.to_string()))
}

/// Extract a version-like string from a toolchain URL.
///
/// Looks for patterns like `14.2.0_20241119` in the URL path segments.
/// Falls back to a URL hash if no version pattern is found.
fn extract_version_from_url(url: &str) -> String {
    // Try to find a segment that looks like a version (contains digits and dots/underscores)
    for segment in url.rsplit('/') {
        let segment = segment
            .trim_end_matches(".zip")
            .trim_end_matches(".tar.xz")
            .trim_end_matches(".tar.gz")
            .trim_end_matches(".tar.bz2");
        // Look for version-like patterns: digits with dots, dashes, or underscores
        if segment.contains('.')
            && segment.chars().any(|c| c.is_ascii_digit())
            && segment.len() < 80
        {
            return segment.to_string();
        }
    }
    // Fallback: hash the URL
    crate::cache::hash_url(url)
}

/// Find the actual root directory containing bin/ inside an extracted archive.
fn find_bin_root(install_dir: &Path) -> PathBuf {
    if install_dir.join("bin").exists() {
        return install_dir.to_path_buf();
    }

    // Check one level deep for a nested directory with bin/
    if let Ok(entries) = std::fs::read_dir(install_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() && path.join("bin").exists() {
                return path;
            }
        }
    }

    install_dir.to_path_buf()
}

/// Get the full path to a tool binary (native spelling, or a `.com`/`.exe` APE).
fn tool_binary(bin_dir: &Path, name: &str) -> PathBuf {
    fbuild_core::platform::executable::resolve_tool_in(bin_dir, name).into_path_buf()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Package;

    #[test]
    fn test_platform_package_riscv() {
        let (url, _checksum) = platform_package(true);
        assert!(url.contains("riscv32-esp-elf"));
        assert!(url.contains("espressif"));
    }

    #[test]
    fn test_platform_package_xtensa() {
        let (url, _checksum) = platform_package(false);
        assert!(url.contains("xtensa-esp-elf"));
        assert!(url.contains("espressif"));
    }

    #[test]
    fn test_find_bin_root_direct() {
        let tmp = tempfile::TempDir::new().unwrap();
        std::fs::create_dir_all(tmp.path().join("bin")).unwrap();
        assert_eq!(find_bin_root(tmp.path()), tmp.path().to_path_buf());
    }

    #[test]
    fn test_find_bin_root_nested() {
        let tmp = tempfile::TempDir::new().unwrap();
        let nested = tmp.path().join("riscv32-esp-elf");
        std::fs::create_dir_all(nested.join("bin")).unwrap();
        assert_eq!(find_bin_root(tmp.path()), nested);
    }

    /// A chip-scoped slice install lives beside the shared directory, and
    /// `is_installed`/`get_gcc_path` must find it there (FastLED/fbuild#1944).
    #[test]
    fn test_slice_variant_installs_into_a_chip_scoped_directory() {
        let tmp = tempfile::TempDir::new().unwrap();
        let cache = tmp.path().join("cache");
        let shared = Esp32Toolchain::with_cache_root(tmp.path(), &cache, false, "xtensa-esp-elf-");
        let tc = Esp32Toolchain::with_cache_root(tmp.path(), &cache, false, "xtensa-esp-elf-")
            .with_slice_variant("ESP32-S3");
        let chip_dir = tc.base.chip_install_path().expect("chip install path");
        assert_ne!(chip_dir.as_path(), shared.base.install_path());
        assert!(!tc.is_installed());

        let bin = find_bin_root(&chip_dir).join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        // The native spelling is what a real install writes (.exe on Windows);
        // an extensionless file is only accepted there when it is an APE.
        let gcc = fbuild_core::platform::executable::native_name("xtensa-esp-elf-gcc");
        std::fs::write(bin.join(&gcc), b"").unwrap();
        std::fs::write(
            crate::disk_cache::paths::install_complete_sentinel(&chip_dir),
            b"",
        )
        .unwrap();

        assert!(tc.is_installed(), "a chip-scoped install must be found");
        assert_eq!(tc.get_gcc_path(), bin.join(&gcc));
        assert_eq!(tc.get_info().install_path, find_bin_root(&chip_dir));
    }

    #[test]
    fn test_esp32_toolchain_not_installed() {
        let tmp = tempfile::TempDir::new().unwrap();
        let tc = Esp32Toolchain::with_cache_root(
            tmp.path(),
            &tmp.path().join("cache"),
            true,
            "riscv32-esp-elf-",
        );
        assert!(!tc.is_installed());
    }

    #[test]
    fn test_esp32_toolchain_riscv_prefix() {
        let tmp = tempfile::TempDir::new().unwrap();
        let tc = Esp32Toolchain::new(tmp.path(), true, "riscv32-esp-elf-");
        assert_eq!(tc.prefix, "riscv32-esp-elf-");
    }

    #[test]
    fn test_esp32_toolchain_xtensa_prefix() {
        let tmp = tempfile::TempDir::new().unwrap();
        let tc = Esp32Toolchain::new(tmp.path(), false, "xtensa-esp-elf-");
        assert_eq!(tc.prefix, "xtensa-esp-elf-");
    }

    #[test]
    fn test_esp32_toolchain_tools() {
        let tmp = tempfile::TempDir::new().unwrap();
        let tc = Esp32Toolchain::new(tmp.path(), true, "riscv32-esp-elf-");
        let tools = tc.get_all_tools();
        assert!(tools.contains_key("gcc"));
        assert!(tools.contains_key("g++"));
        assert!(tools.contains_key("ar"));
        assert!(tools.contains_key("objcopy"));
        assert!(tools.contains_key("size"));
        // Verify RISC-V prefix in paths
        let gcc = tools.get("gcc").unwrap().to_string_lossy().to_string();
        assert!(gcc.contains("riscv32-esp-elf-gcc"));
    }

    /// Checksums that are present must be valid 64-char lowercase hex (SHA-256).
    /// Catches placeholder hashes like `a000...0010` on all platforms.
    #[test]
    fn test_all_checksums_are_valid_or_none() {
        for (platform, pkg) in &all_platform_packages() {
            if let Some(hash) = pkg.checksum {
                assert_eq!(
                    hash.len(),
                    64,
                    "checksum for {platform} has wrong length ({}): {hash}",
                    hash.len(),
                );
                assert!(
                    hash.chars().all(|c| c.is_ascii_hexdigit()),
                    "checksum for {platform} contains non-hex characters: {hash}",
                );
                assert!(
                    !hash.starts_with("a000000"),
                    "checksum for {platform} looks like a placeholder: {hash}",
                );
            }
        }
    }

    /// Every platform entry must name an asset that Espressif publishes.
    ///
    /// The suffix is the tail of `<arch>-<version>-<suffix>`; the previous
    /// table used the PlatformIO host keys (`linux-amd64.tar.xz`,
    /// `macos.tar.xz`, `win64.zip`), which no `crosstool-NG` release ever
    /// published, so every legacy download was a 404.
    #[test]
    fn test_all_platform_suffixes_are_valid() {
        let valid_suffixes = [
            "x86_64-w64-mingw32.zip",
            "aarch64-apple-darwin.tar.xz",
            "x86_64-apple-darwin.tar.xz",
            "aarch64-linux-gnu.tar.xz",
            "x86_64-linux-gnu.tar.xz",
        ];
        for (platform, pkg) in &all_platform_packages() {
            assert!(
                valid_suffixes.contains(&pkg.filename_suffix),
                "unexpected filename suffix for {platform}: {}",
                pkg.filename_suffix,
            );
        }
    }

    /// The legacy constructor's URL for every host must be the exact asset
    /// name Espressif publishes (all ten answered HTTP 200 on 2026-12-01).
    ///
    /// `platform_package` reads the *current* host, so the table is asserted
    /// directly here and the host-specific URL is asserted for this host.
    #[test]
    fn test_legacy_toolchain_urls_name_real_espressif_assets() {
        let version = "14.2.0_20241119";
        for (platform, suffix) in [
            ("windows", "x86_64-w64-mingw32.zip"),
            ("macos-arm64", "aarch64-apple-darwin.tar.xz"),
            ("macos-x86_64", "x86_64-apple-darwin.tar.xz"),
            ("linux-aarch64", "aarch64-linux-gnu.tar.xz"),
            ("linux-x86_64", "x86_64-linux-gnu.tar.xz"),
        ] {
            let declared = all_platform_packages()
                .iter()
                .find(|(key, _)| *key == platform)
                .unwrap_or_else(|| panic!("no package entry for {platform}"))
                .1
                .filename_suffix;
            assert_eq!(declared, suffix, "suffix drift for {platform}");
        }

        let host = fbuild_core::platform::host::current();
        let expected_key = if host.is_windows() {
            "windows"
        } else if host.is_macos() {
            if host.arch() == fbuild_core::platform::host::HostArch::Aarch64 {
                "macos-arm64"
            } else {
                "macos-x86_64"
            }
        } else if host.arch() == fbuild_core::platform::host::HostArch::Aarch64 {
            "linux-aarch64"
        } else {
            "linux-x86_64"
        };
        let suffix = all_platform_packages()
            .iter()
            .find(|(key, _)| *key == expected_key)
            .unwrap_or_else(|| panic!("no package entry for {expected_key}"))
            .1
            .filename_suffix;

        let (url, _) = platform_package(false);
        assert_eq!(
            url,
            format!(
                "https://github.com/espressif/crosstool-NG/releases/download/esp-{version}/xtensa-esp-elf-{version}-{suffix}"
            ),
            "legacy URL must be <arch>-<version>-<asset> with dashes, not <arch>-<version>.<pio-host-key>"
        );
    }
    /// The driver's `-print-prog-name=as` answer is the verdict: only a path
    /// inside the tree is usable. A bare `as` is a `PATH` lookup (the host
    /// assembler) and an outside path is the same failure spelled longer
    /// (FastLED/fbuild#2556).
    #[test]
    fn classify_assembler_accepts_only_a_path_inside_the_toolchain() {
        let tmp = tempfile::TempDir::new().unwrap();
        let root = tmp.path().join("xtensa-esp-elf");
        let bin = root.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let assembler = bin.join("as");
        std::fs::write(&assembler, b"").unwrap();

        // The real driver prints its exec prefix with `..` segments, not the
        // tidy path: acceptance must normalize before comparing.
        let nested = format!("{}/bin/../bin/as", root.display());
        let accepted = classify_assembler(&nested, &root).expect("nested in-tree spelling");
        assert_eq!(accepted.as_path(), assembler.as_path());

        let host_lookup = classify_assembler("as", &root).unwrap_err();
        assert!(
            host_lookup.to_string().contains("outside the toolchain"),
            "{host_lookup}"
        );

        let outside = tmp.path().join("as");
        std::fs::write(&outside, b"").unwrap();
        let outside_err = classify_assembler(&outside.display().to_string(), &root).unwrap_err();
        assert!(
            outside_err.to_string().contains("outside the toolchain"),
            "{outside_err}"
        );

        let empty = classify_assembler("\n", &root).unwrap_err();
        assert!(empty.to_string().contains("no assembler"), "{empty}");
    }

    /// `validate_install` must refuse an install that shipped without its own
    /// `<prefix>as`, the shape a chip slice takes when its assembler is
    /// missing — the file check alone used to pass and the build then ran the
    /// host assembler (FastLED/fbuild#2556).
    #[test]
    fn validate_install_requires_the_assembler() {
        let tmp = tempfile::TempDir::new().unwrap();
        let bin = tmp.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        for tool in ["gcc", "g++", "ar", "objcopy", "size"] {
            let name =
                fbuild_core::platform::executable::native_name(&format!("xtensa-esp-elf-{tool}"));
            std::fs::write(bin.join(&name), b"").unwrap();
        }

        let missing = Esp32Toolchain::validate_install(tmp.path(), "xtensa-esp-elf-").unwrap_err();
        assert!(
            missing.to_string().contains("xtensa-esp-elf-as"),
            "the assembler must be a required tool: {missing}"
        );

        // With the file in place the verdict moves to the resolution probe,
        // which is what proves the check is wired into install acceptance.
        let as_name = fbuild_core::platform::executable::native_name("xtensa-esp-elf-as");
        std::fs::write(bin.join(&as_name), b"").unwrap();
        let unresolved =
            Esp32Toolchain::validate_install(tmp.path(), "xtensa-esp-elf-").unwrap_err();
        assert!(
            unresolved
                .to_string()
                .contains("could not report its assembler"),
            "install acceptance must ask the compiler for its assembler: {unresolved}"
        );
    }

    /// A complete cache hit is never re-validated by `staged_install`, so
    /// `ensure_installed` must probe it — otherwise a cached toolchain keeps
    /// building until the host assembler rejects a target flag mid-build
    /// (FastLED/fbuild#2556).
    #[tokio::test]
    async fn cached_install_is_probed_for_its_assembler() {
        let tmp = tempfile::TempDir::new().unwrap();
        let cache = tmp.path().join("cache");
        let tc = Esp32Toolchain::with_cache_root(tmp.path(), &cache, false, "xtensa-esp-elf-");
        let install = tc.base.install_path();
        let bin = install.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let gcc = fbuild_core::platform::executable::native_name("xtensa-esp-elf-gcc");
        std::fs::write(bin.join(&gcc), b"").unwrap();
        std::fs::write(
            crate::disk_cache::paths::install_complete_sentinel(&install),
            b"",
        )
        .unwrap();
        assert!(tc.is_installed(), "a complete cache hit must be installed");

        let err = tc.ensure_installed().await.unwrap_err();
        assert!(
            err.to_string().contains("assembler"),
            "a cache hit must be probed for its assembler: {err}"
        );
    }

    /// The build log needs the driver's OWN answer: the resolution is what
    /// names the assembler a failing build ran, and a directory scan cannot
    /// prove which copy the driver would execute (FastLED/fbuild#2556).
    #[test]
    fn assembler_resolution_is_the_drivers_own_answer() {
        if fbuild_core::platform::host::is_windows() {
            return;
        }
        let tmp = tempfile::TempDir::new().unwrap();
        let cache = tmp.path().join("cache");
        let prefix = "xtensa-esp-elf-";
        let tc = Esp32Toolchain::with_cache_root(tmp.path(), &cache, false, prefix);
        let root = tc.base.install_path();
        std::fs::create_dir_all(&root).unwrap();
        // The assembler lives OUTSIDE `bin/`, so only the driver's answer can
        // name it: a scan for `bin/as`, or any guess about where the copy
        // sits, finds nothing and fails this assertion.
        let libexec = root.join("libexec");
        std::fs::create_dir_all(&libexec).unwrap();
        let assembler = libexec.join(fbuild_core::platform::executable::native_name("as"));
        std::fs::write(&assembler, b"").unwrap();

        let bin = root.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let gcc = bin.join(fbuild_core::platform::executable::native_name(
            "xtensa-esp-elf-gcc",
        ));
        let staging = bin.join("fake-gcc.staging");
        std::fs::write(
            &staging,
            format!("#!/bin/sh\nprintf '%s\\n' '{}'\n", assembler.display()),
        )
        .unwrap();
        fbuild_core::platform::fs::set_executable(&staging).unwrap();
        std::fs::rename(&staging, &gcc).unwrap();

        let resolved = tc.assembler_resolution().expect("in-tree assembler");
        assert_eq!(resolved.as_path(), assembler.as_path());
        // Compared through the platform key, never `Path::starts_with`: the
        // point is that the answer names `libexec/`, which no scan of `bin/`
        // could produce (FastLED/fbuild#952).
        let resolved_key = fbuild_core::path::normalize_for_key(resolved.as_path());
        let libexec_key = fbuild_core::path::normalize_for_key(&libexec);
        assert!(
            resolved_key.starts_with(&libexec_key),
            "the answer must come from the compiler, not from `bin/`: {resolved:?}"
        );
    }

    /// Run against a real install, e.g.
    /// `FBUILD_TEST_ESP32_TOOLCHAIN_ROOT=~/.fbuild/prod/cache/toolchains/.../xtensa-esp-elf`
    ///
    /// The acceptance criterion for FastLED/fbuild#2556 is that a genuine
    /// toolchain resolves an assembler INSIDE its tree and that this assembler
    /// is the crosstool-NG build (the host `as` is a plain GNU Binutils).
    #[test]
    #[ignore = "#2556: requires a real installed ESP32 toolchain (FBUILD_TEST_ESP32_TOOLCHAIN_ROOT)"]
    fn real_toolchain_resolves_its_own_assembler() {
        let root = std::env::var("FBUILD_TEST_ESP32_TOOLCHAIN_ROOT")
            .expect("set FBUILD_TEST_ESP32_TOOLCHAIN_ROOT to an installed toolchain root");
        let prefix = std::env::var("FBUILD_TEST_ESP32_TOOLCHAIN_PREFIX")
            .unwrap_or_else(|_| "xtensa-esp32s3-elf-".to_string());
        let resolved = probe_assembler(Path::new(&root), &prefix).expect("in-tree assembler");
        assert!(resolved.as_path().is_file(), "{resolved:?}");
        assert!(
            resolved.display_slash().contains("/bin/"),
            "the driver must name a file in the toolchain: {resolved:?}"
        );
        let version = fbuild_core::subprocess::run_command_blocking(
            &[
                resolved.as_path().display().to_string().as_str(),
                "--version",
            ],
            None,
            None,
            Some(std::time::Duration::from_secs(30)),
        )
        .expect("the resolved assembler must run");
        assert!(
            version.stdout.contains("crosstool-NG"),
            "resolved the host assembler instead of the target one: {}",
            version.stdout
        );
    }

    /// Registry toolchains must use the package name as the cache stem rather
    /// than a raw 64-char SHA-256, while still isolating distinct digests via
    /// the URL hash (FastLED/fbuild#2563).
    #[test]
    fn from_registry_payload_uses_short_name_stem_and_isolates_digests() {
        let tmp = tempfile::TempDir::new().unwrap();
        let make_payload = |sha256: &str| {
            fbuild_core::platformio_package::ResolvedPayload {
            owner: "espressif".into(),
            kind: fbuild_core::platformio_package::PackageKind::Tool,
            name: "toolchain-xtensa-esp32".into(),
            version: "8.4.0+2021r2-patch3".into(),
            system: "windows_amd64".into(),
            url: "https://dl.registry.platformio.org/download/espressif/tool/toolchain-xtensa-esp32/8.4.0%2B2021r2-patch3/toolchain-xtensa-esp32-windows_amd64-8.4.0%2B2021r2-patch3.tar.gz".into(),
            sha256: sha256.into(),
        }
        };

        let p1 = make_payload("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
        let p2 = make_payload("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb");
        let tc1 = Esp32Toolchain::from_registry_payload(tmp.path(), &p1, "xtensa-esp32-elf-")
            .with_slice_variant("esp32");
        let tc2 = Esp32Toolchain::from_registry_payload(tmp.path(), &p2, "xtensa-esp32-elf-")
            .with_slice_variant("esp32");

        let path1 = tc1.base.installed_path();
        let path2 = tc2.base.installed_path();
        assert_ne!(
            path1, path2,
            "distinct digests must map to distinct cache dirs"
        );

        let rendered = NormalizedPath::new(&path1).display_slash();
        assert!(
            rendered.contains("/toolchain-xtensa-esp32/"),
            "expected readable package-name stem, got {rendered}"
        );
        assert!(
            !rendered.contains(&p1.cache_identity()),
            "raw 64-char cache_identity must not appear as a path component: {rendered}"
        );
    }
}
