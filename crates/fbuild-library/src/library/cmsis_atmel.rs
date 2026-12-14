//! CMSIS-Atmel device header package.
//!
//! Downloads and manages CMSIS-Atmel from PlatformIO's registry.
//! Provides CMSIS/Device/ATMEL/ headers (sam.h, samd21.h, samd51.h, etc.)

use std::path::{Path, PathBuf};

use crate::{CacheSubdir, PackageBase, PackageInfo};

const CMSIS_ATMEL_VERSION: &str = "1.2.2";
const CMSIS_ATMEL_URL: &str = "https://dl.registry.platformio.org/download/platformio/tool/framework-cmsis-atmel/1.2.2/framework-cmsis-atmel-1.2.2.tar.gz";
// SHA-256 of the archive above (4,146,988 bytes), computed
// 2026-11-22 from the exact registry URL this module builds. The registry
// artifact is immutable per version, so the pin cannot go stale without a
// version bump; that bump must recompute it (FastLED/fbuild#2128).
const CMSIS_ATMEL_SHA256: &str = "de7778f049e2558e1c8dbb50478f47c5680d4b393bc49e702203ffdd7a6ca60c";

/// CMSIS-Atmel device header package manager.
pub struct CmsisAtmel {
    base: PackageBase,
}

impl CmsisAtmel {
    pub fn new(project_dir: &Path) -> Self {
        Self {
            base: PackageBase::new(
                "cmsis-atmel",
                CMSIS_ATMEL_VERSION,
                CMSIS_ATMEL_URL,
                CMSIS_ATMEL_URL,
                Some(CMSIS_ATMEL_SHA256),
                CacheSubdir::Platforms,
                project_dir,
            )
            .with_shared_seed(Self::validate),
        }
    }

    /// Use the selected PlatformIO registry package instead of the default.
    pub fn with_override(project_dir: &Path, ovr: fbuild_config::PackageOverride) -> Self {
        Self {
            base: Self::new(project_dir).base.with_override(ovr),
        }
    }

    #[cfg(test)]
    fn with_cache_root(project_dir: &Path, cache_root: &Path) -> Self {
        Self {
            base: PackageBase::with_cache_root(
                "cmsis-atmel",
                CMSIS_ATMEL_VERSION,
                CMSIS_ATMEL_URL,
                CMSIS_ATMEL_URL,
                Some(CMSIS_ATMEL_SHA256),
                CacheSubdir::Platforms,
                project_dir,
                cache_root,
            ),
        }
    }

    /// Validate the extracted package has required structure.
    fn validate(install_dir: &Path) -> fbuild_core::Result<()> {
        let sam_h = install_dir
            .join("CMSIS")
            .join("Device")
            .join("ATMEL")
            .join("sam.h");
        if !sam_h.exists() {
            // Also check nested directory (archive may extract with prefix)
            let found = find_device_root(install_dir)
                .join("CMSIS")
                .join("Device")
                .join("ATMEL")
                .join("sam.h")
                .exists();
            if !found {
                return Err(fbuild_core::FbuildError::PackageError(format!(
                    "CMSIS-Atmel missing CMSIS/Device/ATMEL/sam.h (in {})",
                    install_dir.display()
                )));
            }
        }
        Ok(())
    }

    /// Get the CMSIS/Device/ATMEL include directory (contains sam.h, samd21.h, etc.).
    pub fn get_device_include_dir(&self) -> PathBuf {
        let root = find_device_root(self.base.installed_path().as_path());
        root.join("CMSIS").join("Device").join("ATMEL")
    }
}

/// Find the package root, handling nested archive extraction.
fn find_device_root(install_dir: &Path) -> PathBuf {
    if install_dir.join("CMSIS").exists() {
        return install_dir.to_path_buf();
    }

    if let Ok(entries) = std::fs::read_dir(install_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() && path.join("CMSIS").exists() {
                return path;
            }
        }
    }

    install_dir.to_path_buf()
}

#[async_trait::async_trait]
impl crate::Package for CmsisAtmel {
    async fn ensure_installed(&self) -> fbuild_core::Result<PathBuf> {
        if self.is_installed() {
            return Ok(find_device_root(self.base.installed_path().as_path()));
        }

        let install_path = self.base.staged_install(Self::validate).await?;
        Ok(find_device_root(&install_path))
    }

    fn is_installed(&self) -> bool {
        if !self.base.is_cached() {
            return false;
        }
        let root = find_device_root(self.base.installed_path().as_path());
        root.join("CMSIS")
            .join("Device")
            .join("ATMEL")
            .join("sam.h")
            .exists()
    }

    fn get_info(&self) -> PackageInfo {
        self.base.get_info()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Package;

    #[test]
    fn test_cmsis_atmel_not_installed() {
        let tmp = tempfile::TempDir::new().unwrap();
        let pkg = CmsisAtmel::with_cache_root(tmp.path(), &tmp.path().join("cache"));
        assert!(!pkg.is_installed());
    }

    #[test]
    fn test_validate_missing_sam_h() {
        let tmp = tempfile::TempDir::new().unwrap();
        let result = CmsisAtmel::validate(tmp.path());
        assert!(result.is_err());
    }

    /// The archive is pinned, so a changed or truncated download is rejected
    /// instead of unpacked (FastLED/fbuild#2128).
    #[test]
    fn the_cmsis_atmel_archive_is_checksum_pinned() {
        let tmp = tempfile::TempDir::new().unwrap();
        assert!(
            CMSIS_ATMEL_SHA256.len() == 64
                && CMSIS_ATMEL_SHA256
                    .chars()
                    .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()),
            "checksum must be 64 lowercase hex digits: {}",
            CMSIS_ATMEL_SHA256
        );
        assert_eq!(
            CmsisAtmel::new(tmp.path()).base.checksum.as_deref(),
            Some(CMSIS_ATMEL_SHA256)
        );
        assert_eq!(
            CmsisAtmel::with_cache_root(tmp.path(), &tmp.path().join("cache"))
                .base
                .checksum
                .as_deref(),
            Some(CMSIS_ATMEL_SHA256)
        );
    }
}
