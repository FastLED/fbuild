//! Espressif QEMU (`qemu-system-xtensa` / `qemu-system-riscv32`) used for
//! ESP32-family emulation.
//!
//! Two binaries are supported:
//! - **Xtensa**: `qemu-system-xtensa` for ESP32 and ESP32-S3
//! - **RISC-V**: `qemu-system-riscv32` for ESP32-C3, ESP32-C6, ESP32-H2
//!
//! Resolution order (per architecture):
//! 1. `FBUILD_QEMU_XTENSA_PATH` / `FBUILD_QEMU_RISCV32_PATH`
//! 2. Binary already on `PATH`
//! 3. Managed `fbuild` cache install
//! 4. Existing ESP-IDF tools install under `IDF_TOOLS_PATH` / default `.espressif`
//! 5. Managed download into the `fbuild` cache

use std::path::{Path, PathBuf};

use fbuild_core::path::NormalizedPath;
use fbuild_core::platform::host::{self, HostArch, HostPlatform};
use fbuild_core::{FbuildError, Result};

use crate::{CacheSubdir, Package, PackageBase, PackageInfo};

// Older builds than 20260417 mis-emulate the ESP32-S3 PIE instructions
// (FastLED/fbuild#2627). Before moving this pin, check that the published Linux
// runtime bundle still satisfies the new binaries; see `RUNTIME_VERSION` in
// `esp_qemu_runtime.rs`.
const QEMU_RELEASE_TAG: &str = "esp-develop-9.2.2-20261109";
const QEMU_XTENSA_ARCHIVE_STEM: &str = "qemu-xtensa-softmmu-esp_develop_9.2.2_20261109";
const QEMU_RISCV32_ARCHIVE_STEM: &str = "qemu-riscv32-softmmu-esp_develop_9.2.2_20261109";

/// Which Espressif QEMU binary this package represents.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EspQemuArch {
    Xtensa,
    Riscv32,
}

impl EspQemuArch {
    /// Pick the QEMU architecture for a given ESP32-family MCU string.
    ///
    /// Returns `None` for MCUs that do not have a supported Espressif QEMU
    /// build (for example, `esp32s2` is not emulated by upstream QEMU).
    pub fn for_mcu(mcu: &str) -> Option<Self> {
        match mcu.to_ascii_lowercase().as_str() {
            "esp32" | "esp32s3" => Some(Self::Xtensa),
            "esp32c3" | "esp32c6" | "esp32h2" => Some(Self::Riscv32),
            _ => None,
        }
    }

    fn package_name(self) -> &'static str {
        match self {
            Self::Xtensa => "esp-qemu-xtensa",
            Self::Riscv32 => "esp-qemu-riscv32",
        }
    }

    fn subdir_name(self) -> &'static str {
        match self {
            Self::Xtensa => "qemu-xtensa",
            Self::Riscv32 => "qemu-riscv32",
        }
    }

    fn archive_stem(self) -> &'static str {
        match self {
            Self::Xtensa => QEMU_XTENSA_ARCHIVE_STEM,
            Self::Riscv32 => QEMU_RISCV32_ARCHIVE_STEM,
        }
    }

    fn env_var(self) -> &'static str {
        match self {
            Self::Xtensa => "FBUILD_QEMU_XTENSA_PATH",
            Self::Riscv32 => "FBUILD_QEMU_RISCV32_PATH",
        }
    }

    /// Executable stem, resolved via `find_tool_in` (native or APE spelling).
    fn stem(self) -> &'static str {
        match self {
            Self::Xtensa => "qemu-system-xtensa",
            Self::Riscv32 => "qemu-system-riscv32",
        }
    }

    fn binary_name(self) -> &'static str {
        match self {
            Self::Xtensa => fbuild_core::platform::executable::name(
                "qemu-system-xtensa",
                "qemu-system-xtensa.exe",
            ),
            Self::Riscv32 => fbuild_core::platform::executable::name(
                "qemu-system-riscv32",
                "qemu-system-riscv32.exe",
            ),
        }
    }
}

/// Package handle for an Espressif QEMU build (Xtensa or RISC-V).
pub struct EspQemu {
    base: PackageBase,
    arch: EspQemuArch,
    project_dir: PathBuf,
}

impl EspQemu {
    pub fn new(project_dir: &Path, arch: EspQemuArch) -> Result<Self> {
        let pkg = platform_package(arch)?;
        let url = format!(
            "https://github.com/espressif/qemu/releases/download/{}/{}-{}.tar.xz",
            QEMU_RELEASE_TAG,
            arch.archive_stem(),
            pkg.archive_suffix
        );
        Ok(Self {
            base: PackageBase::new(
                arch.package_name(),
                QEMU_RELEASE_TAG,
                &url,
                arch.subdir_name(),
                Some(pkg.sha256),
                CacheSubdir::Toolchains,
                project_dir,
            ),
            arch,
            project_dir: project_dir.to_path_buf(),
        })
    }

    pub fn arch(&self) -> EspQemuArch {
        self.arch
    }

    pub async fn resolve_executable(&self) -> Result<PathBuf> {
        let resolved = if let Ok(raw) = std::env::var(self.arch.env_var()) {
            let path = PathBuf::from(raw);
            let path = validate_qemu_path(path, self.arch.env_var())?;
            stage_runtime_libraries(&path)?;
            path
        } else if let Some(path) = find_tool_on_path(self.arch.stem()) {
            stage_runtime_libraries(&path)?;
            path
        } else if self.is_installed() {
            let path = find_qemu_binary(&self.base.install_path(), self.arch)?;
            stage_runtime_libraries(&path)?;
            path
        } else if let Some(path) = find_existing_idf_qemu(self.arch) {
            stage_runtime_libraries(&path)?;
            path
        } else {
            let _ = self.ensure_installed().await?;
            let path = find_qemu_binary(&self.base.install_path(), self.arch)?;
            stage_runtime_libraries(&path)?;
            path
        };

        // Preflight: verify the binary can actually start (shared library
        // deps resolve) before handing it to the caller. On Linux, a
        // missing .so exits with code 127 — much clearer to report here
        // with the toolchain path than as a bare "exited with code 127"
        // from the emulator runner. When the host is missing libraries,
        // fbuild provisions them itself rather than asking the caller to
        // apt-get anything.
        crate::toolchain::esp_qemu_runtime::ensure_qemu_can_start(&resolved, &self.project_dir)
            .await?;
        Ok(resolved)
    }

    fn validate_install_xtensa(install_dir: &Path) -> Result<()> {
        let exe = find_qemu_binary(install_dir, EspQemuArch::Xtensa)?;
        qemu_validate_bundled_libs(&exe)?;
        Ok(())
    }

    fn validate_install_riscv32(install_dir: &Path) -> Result<()> {
        let exe = find_qemu_binary(install_dir, EspQemuArch::Riscv32)?;
        qemu_validate_bundled_libs(&exe)?;
        Ok(())
    }
}

/// Validate that the `lib/` directory shipped by the Espressif QEMU tarball is
/// present alongside the binary — an extraction-completeness check, nothing
/// more.
///
/// The tarball layout is:
/// ```text
/// qemu/
/// ├── bin/qemu-system-xtensa
/// ├── share/qemu/*.bin        (ROM blobs)
/// └── lib/<triple>/libfdt.a   (static; no shared libraries, no rpath)
/// ```
///
/// **The tarball ships no runtime shared libraries and the binaries carry no
/// `RPATH`/`RUNPATH`.** libslirp/libSDL2/libpixman/libgcrypt/libz come from the
/// host, or — when the host does not have them — from the bundle
/// `esp_qemu_runtime` downloads. An earlier version of this comment claimed
/// `lib/libslirp.so.0` was bundled with an `$ORIGIN/../lib` rpath; it is not,
/// which is why this check passed on hosts where QEMU could not start.
///
/// `staged_install` already extracts-to-staging-then-atomic-rename and writes
/// a `.install_complete` sentinel, so a complete tree carries both. This
/// check defends against cache restoration from an older fbuild version that
/// predates those guards, or a CI cache that restored a partial tree.
fn qemu_validate_bundled_libs(qemu_binary: &Path) -> Result<()> {
    let exe_dir = qemu_binary.parent();
    // Standard layout: binary is under `bin/`, lib is sibling to `bin/`.
    if let Some(root) = exe_dir.and_then(|p| p.parent()) {
        if root.join("lib").is_dir() {
            return Ok(());
        }
    }
    // Alternative layout: binary is at the top level with a sibling `lib/`.
    if let Some(dir) = exe_dir {
        if dir.join("lib").is_dir() {
            return Ok(());
        }
    }
    Err(FbuildError::PackageError(format!(
        "Espressif QEMU extraction at {} is incomplete: the tarball's lib/ \
         directory is missing, so the archive was only partially unpacked. \
         (This is about extraction, not about host shared libraries — those \
         are handled separately.) Delete the cache entry and retry:\n  rm -rf {}",
        qemu_binary.display(),
        qemu_binary
            .parent()
            .and_then(|p| p.parent())
            .unwrap_or(qemu_binary.parent().unwrap_or(qemu_binary))
            .display(),
    )))
}

#[async_trait::async_trait]
impl Package for EspQemu {
    async fn ensure_installed(&self) -> Result<PathBuf> {
        if self.is_installed() {
            return qemu_root(&self.base.install_path(), self.arch);
        }

        let validate = match self.arch {
            EspQemuArch::Xtensa => Self::validate_install_xtensa,
            EspQemuArch::Riscv32 => Self::validate_install_riscv32,
        };
        let install_path = self.base.staged_install(validate).await?;

        qemu_root(&install_path, self.arch)
    }

    fn is_installed(&self) -> bool {
        if !self.base.is_cached() {
            return false;
        }
        find_qemu_binary(&self.base.install_path(), self.arch).is_ok()
    }

    fn get_info(&self) -> PackageInfo {
        self.base.get_info()
    }
}

/// Backwards-compatible wrapper: Espressif QEMU for Xtensa.
pub struct EspQemuXtensa(EspQemu);

impl EspQemuXtensa {
    pub fn new(project_dir: &Path) -> Result<Self> {
        Ok(Self(EspQemu::new(project_dir, EspQemuArch::Xtensa)?))
    }

    pub async fn resolve_executable(&self) -> Result<PathBuf> {
        self.0.resolve_executable().await
    }
}

#[async_trait::async_trait]
impl Package for EspQemuXtensa {
    async fn ensure_installed(&self) -> Result<PathBuf> {
        self.0.ensure_installed().await
    }

    fn is_installed(&self) -> bool {
        self.0.is_installed()
    }

    fn get_info(&self) -> PackageInfo {
        self.0.get_info()
    }
}

/// Convenience wrapper: Espressif QEMU for RISC-V (ESP32-C3/C6/H2).
pub struct EspQemuRiscv32(EspQemu);

impl EspQemuRiscv32 {
    pub fn new(project_dir: &Path) -> Result<Self> {
        Ok(Self(EspQemu::new(project_dir, EspQemuArch::Riscv32)?))
    }

    pub async fn resolve_executable(&self) -> Result<PathBuf> {
        self.0.resolve_executable().await
    }
}

#[async_trait::async_trait]
impl Package for EspQemuRiscv32 {
    async fn ensure_installed(&self) -> Result<PathBuf> {
        self.0.ensure_installed().await
    }

    fn is_installed(&self) -> bool {
        self.0.is_installed()
    }

    fn get_info(&self) -> PackageInfo {
        self.0.get_info()
    }
}

struct PlatformPackage {
    archive_suffix: &'static str,
    sha256: &'static str,
}

fn platform_package(arch: EspQemuArch) -> Result<PlatformPackage> {
    platform_package_for(host::current(), arch)
}

fn platform_package_for(host: HostPlatform, arch: EspQemuArch) -> Result<PlatformPackage> {
    match arch {
        EspQemuArch::Xtensa => xtensa_platform_package(host),
        EspQemuArch::Riscv32 => riscv32_platform_package(host),
    }
}

fn xtensa_platform_package(host: HostPlatform) -> Result<PlatformPackage> {
    if host.is_windows() && host.arch() == HostArch::X86_64 {
        Ok(PlatformPackage {
            archive_suffix: "x86_64-w64-mingw32",
            sha256: "1ffa852b5f80ac6d51cdfac463658323c27a22b94c0d7e74b58065b00b2bf25f",
        })
    } else if host.is_linux() && host.arch() == HostArch::X86_64 {
        Ok(PlatformPackage {
            archive_suffix: "x86_64-linux-gnu",
            sha256: "fbc3bffa9fa71192847969a627a584aabe2e86d85bed4902a096ff06c2b8a815",
        })
    } else if host.is_linux() && host.arch() == HostArch::Aarch64 {
        Ok(PlatformPackage {
            archive_suffix: "aarch64-linux-gnu",
            sha256: "dad4a8f44b5649b1f110963d479a77edb0ad2484cde79403e3a19c50efdd5281",
        })
    } else if host.is_macos() && host.arch() == HostArch::X86_64 {
        Ok(PlatformPackage {
            archive_suffix: "x86_64-apple-darwin",
            sha256: "f0d0e055fb4e190cc2c652f0591f74ea00e543acd7b88cde7e34d24f51f87d11",
        })
    } else if host.is_macos() && host.arch() == HostArch::Aarch64 {
        Ok(PlatformPackage {
            archive_suffix: "aarch64-apple-darwin",
            sha256: "35d0b68908c90697f997543e0c604d4462b46abff7c4bcb07ba513dcc300c792",
        })
    } else {
        Err(FbuildError::PackageError(format!(
            "native QEMU (xtensa) is not supported on {}-{}",
            host.os_name(),
            host.arch_name()
        )))
    }
}

fn riscv32_platform_package(host: HostPlatform) -> Result<PlatformPackage> {
    if host.is_windows() && host.arch() == HostArch::X86_64 {
        Ok(PlatformPackage {
            archive_suffix: "x86_64-w64-mingw32",
            sha256: "2ad104a99f4db4ec16faf016910562738522b0b63d9ab485358e8f6f95604708",
        })
    } else if host.is_linux() && host.arch() == HostArch::X86_64 {
        Ok(PlatformPackage {
            archive_suffix: "x86_64-linux-gnu",
            sha256: "afa59465495295b8aa4f804768983fa30b0bbf33d0f68a047f9caa436b9164c0",
        })
    } else if host.is_linux() && host.arch() == HostArch::Aarch64 {
        Ok(PlatformPackage {
            archive_suffix: "aarch64-linux-gnu",
            sha256: "4038e03d6e312b2372106516855a2c72eda02b49f6480917c55e56e04d958781",
        })
    } else if host.is_macos() && host.arch() == HostArch::X86_64 {
        Ok(PlatformPackage {
            archive_suffix: "x86_64-apple-darwin",
            sha256: "9c5b23881f68b74138a40e687e3d1acb31f7907e5ff9b2f2ee28e5e3f963ef9e",
        })
    } else if host.is_macos() && host.arch() == HostArch::Aarch64 {
        Ok(PlatformPackage {
            archive_suffix: "aarch64-apple-darwin",
            sha256: "18b6b9dc75463abce3a2f4c41feb93cc3c400938ced7d60e2cd7634622e250d7",
        })
    } else {
        Err(FbuildError::PackageError(format!(
            "native QEMU (riscv32) is not supported on {}-{}",
            host.os_name(),
            host.arch_name()
        )))
    }
}

fn validate_qemu_path(path: PathBuf, source: &str) -> Result<PathBuf> {
    if path.is_file() {
        return Ok(path);
    }
    Err(FbuildError::PackageError(format!(
        "{} points to missing QEMU executable: {}",
        source,
        path.display()
    )))
}

fn find_qemu_binary(root: &Path, arch: EspQemuArch) -> Result<PathBuf> {
    use fbuild_core::platform::executable::find_tool_in;
    let file_name = arch.binary_name();
    let stem = arch.stem();
    if let Some(direct) = find_tool_in(root, stem) {
        return Ok(direct.into_path_buf());
    }

    if let Some(in_bin) = find_tool_in(&root.join("bin"), stem) {
        return Ok(in_bin.into_path_buf());
    }

    if let Ok(entries) = std::fs::read_dir(root) {
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }

            if let Some(nested_direct) = find_tool_in(&path, stem) {
                return Ok(nested_direct.into_path_buf());
            }

            if let Some(nested_bin) = find_tool_in(&path.join("bin"), stem) {
                return Ok(nested_bin.into_path_buf());
            }
        }
    }

    Err(FbuildError::PackageError(format!(
        "{} not found in {}",
        file_name,
        root.display()
    )))
}

fn qemu_root(install_dir: &Path, arch: EspQemuArch) -> Result<PathBuf> {
    let exe = find_qemu_binary(install_dir, arch)?;
    let in_bin_dir = exe
        .parent()
        .and_then(|p| p.file_name())
        .and_then(|name| name.to_str())
        == Some("bin");
    if in_bin_dir {
        Ok(exe
            .parent()
            .and_then(|p| p.parent())
            .unwrap_or(install_dir)
            .to_path_buf())
    } else {
        Ok(exe.parent().unwrap_or(install_dir).to_path_buf())
    }
}

/// A host tool on PATH by stem, in any spelling `find_tool_on_paths` accepts
/// (native, or `.exe`/`.com`/extensionless APE).
fn find_tool_on_path(stem: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    fbuild_core::platform::executable::find_tool_on_paths(std::env::split_paths(&path_var), stem)
        .map(fbuild_core::path::NormalizedPath::into_path_buf)
}

fn find_existing_idf_qemu(arch: EspQemuArch) -> Option<PathBuf> {
    let tools_subdir = arch.subdir_name();
    for root in candidate_idf_tools_roots() {
        let qemu_dir = root.join("tools").join(tools_subdir);
        if !qemu_dir.is_dir() {
            continue;
        }
        if let Ok(entries) = std::fs::read_dir(&qemu_dir) {
            let mut versions: Vec<PathBuf> = entries.flatten().map(|entry| entry.path()).collect();
            versions.sort();
            versions.reverse();
            for version_dir in versions {
                if let Ok(path) = find_qemu_binary(&version_dir, arch) {
                    return Some(path);
                }
            }
        }
    }
    None
}

fn candidate_idf_tools_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Some(path) = std::env::var_os("IDF_TOOLS_PATH") {
        roots.push(PathBuf::from(path));
    }
    if let Some(home) = user_home_dir() {
        roots.push(home.join(".espressif"));
    }
    roots.sort();
    roots.dedup();
    roots
}

fn user_home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
}

pub fn build_windows_qemu_path_env(qemu_path: &Path, current_path: &str) -> Result<String> {
    stage_runtime_libraries(qemu_path)?;
    let mut dirs: Vec<NormalizedPath> =
        fbuild_core::platform::runtime::runtime_library_dirs(qemu_path).map_err(|error| {
            FbuildError::PackageError(format!(
                "failed to resolve the runtime libraries QEMU at {} needs: {error}",
                qemu_path.display()
            ))
        })?;

    // The executable's own directory leads: the loader searches it before
    // `PATH`, and the staged DLL lives there.
    for dir in std::env::split_paths(std::ffi::OsStr::new(current_path)) {
        let dir = NormalizedPath::from(dir);
        if !dirs.contains(&dir) {
            dirs.push(dir);
        }
    }
    std::env::join_paths(dirs.iter().map(|dir| dir.as_path()))
        .map_err(|e| FbuildError::PackageError(format!("failed to build QEMU PATH: {}", e)))
        .map(|joined| joined.to_string_lossy().into_owned())
}

/// Stage the runtime libraries a resolved QEMU binary needs on this host.
///
/// MinGW-built QEMU links `libiconv-2.dll`, which the Espressif archive does
/// not ship; the host platform stages a copy beside the executable. A host
/// whose binaries are self-contained reports success without doing anything.
fn stage_runtime_libraries(qemu_path: &Path) -> Result<()> {
    fbuild_core::platform::runtime::stage_runtime_libraries(qemu_path).map_err(|error| {
        FbuildError::PackageError(format!(
            "QEMU at {} needs a runtime library this host cannot provide: {error}\n\
             Install Git for Windows or add its bin directory to PATH, then retry.",
            qemu_path.display()
        ))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arch_for_mcu_maps_xtensa_and_riscv() {
        assert_eq!(EspQemuArch::for_mcu("esp32"), Some(EspQemuArch::Xtensa));
        assert_eq!(EspQemuArch::for_mcu("ESP32"), Some(EspQemuArch::Xtensa));
        assert_eq!(EspQemuArch::for_mcu("esp32s3"), Some(EspQemuArch::Xtensa));
        assert_eq!(EspQemuArch::for_mcu("esp32c3"), Some(EspQemuArch::Riscv32));
        assert_eq!(EspQemuArch::for_mcu("esp32c6"), Some(EspQemuArch::Riscv32));
        assert_eq!(EspQemuArch::for_mcu("esp32h2"), Some(EspQemuArch::Riscv32));
        assert_eq!(EspQemuArch::for_mcu("esp32s2"), None);
        assert_eq!(EspQemuArch::for_mcu("stm32"), None);
    }

    #[test]
    fn linux_host_selects_linux_artifacts_for_both_embedded_qemu_targets() {
        let linux = HostPlatform::new(host::HostOs::Linux, HostArch::X86_64);

        let xtensa = platform_package_for(linux, EspQemuArch::Xtensa).unwrap();
        let riscv = platform_package_for(linux, EspQemuArch::Riscv32).unwrap();

        assert_eq!(xtensa.archive_suffix, "x86_64-linux-gnu");
        assert_eq!(riscv.archive_suffix, "x86_64-linux-gnu");
    }

    #[test]
    fn find_qemu_binary_direct_bin_xtensa() {
        let tmp = tempfile::TempDir::new().unwrap();
        let bin = tmp.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let exe = bin.join(EspQemuArch::Xtensa.binary_name());
        std::fs::write(&exe, b"").unwrap();
        assert_eq!(
            find_qemu_binary(tmp.path(), EspQemuArch::Xtensa).unwrap(),
            exe
        );
    }

    #[test]
    fn find_qemu_binary_direct_bin_riscv() {
        let tmp = tempfile::TempDir::new().unwrap();
        let bin = tmp.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let exe = bin.join(EspQemuArch::Riscv32.binary_name());
        std::fs::write(&exe, b"").unwrap();
        assert_eq!(
            find_qemu_binary(tmp.path(), EspQemuArch::Riscv32).unwrap(),
            exe
        );
    }

    #[test]
    fn find_qemu_binary_nested_root() {
        let tmp = tempfile::TempDir::new().unwrap();
        let nested = tmp.path().join("qemu");
        let bin = nested.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let exe = bin.join(EspQemuArch::Xtensa.binary_name());
        std::fs::write(&exe, b"").unwrap();
        assert_eq!(
            find_qemu_binary(tmp.path(), EspQemuArch::Xtensa).unwrap(),
            exe
        );
        assert_eq!(qemu_root(tmp.path(), EspQemuArch::Xtensa).unwrap(), nested);
    }

    #[test]
    fn candidate_idf_tools_roots_has_default_home_shape() {
        let roots = candidate_idf_tools_roots();
        if let Some(home) = user_home_dir() {
            assert!(roots.contains(&home.join(".espressif")));
        }
    }

    #[test]
    fn build_windows_qemu_path_env_keeps_exe_dir_first() {
        if !host::is_windows() {
            // A host that stages nothing still preserves the PATH it was
            // given, rather than dropping it on the floor.
            let tmp = tempfile::TempDir::new().unwrap();
            let exe = tmp.path().join(EspQemuArch::Xtensa.binary_name());
            std::fs::write(&exe, b"").unwrap();
            assert_eq!(
                build_windows_qemu_path_env(&exe, "/usr/local/bin").unwrap(),
                "/usr/local/bin"
            );
            return;
        }

        let tmp = tempfile::TempDir::new().unwrap();
        let exe_dir = tmp.path().join("qemu").join("bin");
        let runtime_dir = tmp.path().join("runtime");
        std::fs::create_dir_all(&exe_dir).unwrap();
        std::fs::create_dir_all(&runtime_dir).unwrap();
        let exe = exe_dir.join(EspQemuArch::Xtensa.binary_name());
        std::fs::write(&exe, b"").unwrap();
        std::fs::write(runtime_dir.join("libiconv-2.dll"), b"").unwrap();
        let old_path = std::env::var_os("PATH");
        std::env::set_var("PATH", &runtime_dir);

        let combined = build_windows_qemu_path_env(&exe, r"C:\Windows\System32").unwrap();
        let parts: Vec<_> = std::env::split_paths(std::ffi::OsStr::new(&combined)).collect();
        assert_eq!(parts[0], exe_dir);
        assert!(exe_dir.join("libiconv-2.dll").is_file());
        assert!(!parts.contains(&runtime_dir));

        if let Some(path) = old_path {
            std::env::set_var("PATH", path);
        } else {
            std::env::remove_var("PATH");
        }
    }

    // ── qemu_validate_bundled_libs ──────────────────────────────────

    #[test]
    fn bundled_libs_ok_standard_layout_bin_and_lib() {
        let tmp = tempfile::TempDir::new().unwrap();
        let bin_dir = tmp.path().join("qemu").join("bin");
        let lib_dir = tmp.path().join("qemu").join("lib");
        std::fs::create_dir_all(&bin_dir).unwrap();
        std::fs::create_dir_all(&lib_dir).unwrap();
        let exe = bin_dir.join(EspQemuArch::Xtensa.binary_name());
        std::fs::write(&exe, b"").unwrap();
        qemu_validate_bundled_libs(&exe).expect("standard layout should pass");
    }

    #[test]
    fn bundled_libs_ok_alt_layout_top_level_with_lib() {
        let tmp = tempfile::TempDir::new().unwrap();
        let lib_dir = tmp.path().join("lib");
        std::fs::create_dir_all(&lib_dir).unwrap();
        let exe = tmp.path().join(EspQemuArch::Xtensa.binary_name());
        std::fs::write(&exe, b"").unwrap();
        qemu_validate_bundled_libs(&exe).expect("top-level layout should pass");
    }

    #[test]
    fn bundled_libs_missing_lib_dir_is_error() {
        let tmp = tempfile::TempDir::new().unwrap();
        let bin_dir = tmp.path().join("qemu").join("bin");
        std::fs::create_dir_all(&bin_dir).unwrap();
        let exe = bin_dir.join(EspQemuArch::Xtensa.binary_name());
        std::fs::write(&exe, b"").unwrap();
        let err = qemu_validate_bundled_libs(&exe).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("incomplete"),
            "expected 'incomplete' in error: {msg}"
        );
        assert!(
            msg.contains("lib/"),
            "expected 'lib/' mention in error: {msg}"
        );
    }

    #[test]
    fn bundled_libs_binary_at_root_no_lib_dir_is_error() {
        let tmp = tempfile::TempDir::new().unwrap();
        let exe = tmp.path().join(EspQemuArch::Xtensa.binary_name());
        std::fs::write(&exe, b"").unwrap();
        let err = qemu_validate_bundled_libs(&exe).unwrap_err();
        assert!(
            err.to_string().contains("incomplete"),
            "should reject root binary without lib/"
        );
    }
}
