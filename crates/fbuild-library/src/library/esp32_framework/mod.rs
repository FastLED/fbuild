//! ESP32 Arduino framework package.
//!
//! Downloads and manages the Arduino-ESP32 core + ESP-IDF precompiled libraries.
//! This combines what PlatformIO splits into two packages:
//! - `framework-arduinoespressif32`: Arduino core, variants, libraries
//! - `framework-arduinoespressif32-libs`: ESP-IDF SDK includes + precompiled `.a` libs
//!
//! Key methods provide paths to:
//! - Core sources: `cores/esp32/`
//! - Board variants: `variants/{mcu}/`
//! - SDK include dirs: `tools/sdk/{mcu}/include/` (305+ paths)
//! - SDK precompiled libs: `tools/sdk/{mcu}/lib/` (100+ .a files)
//! - Linker scripts: `tools/sdk/{mcu}/ld/`
//! - Bootloader/partitions: `tools/sdk/{mcu}/bin/`

use std::path::{Path, PathBuf};

use crate::{CacheSubdir, Framework, PackageBase, PackageInfo};

mod fs_utils;
mod identity;
mod libs;
mod parsing;
mod paths;
pub mod prebuilt_core;
mod sdk_merge;
mod sdk_paths;

#[cfg(test)]
mod identity_tests;
#[cfg(test)]
mod prebuilt_core_tests;
#[cfg(test)]
mod tests;

use fs_utils::find_framework_root;
use parsing::extract_framework_version;

const ESP32_FRAMEWORK_VERSION: &str = "3.1.1";
const ESP32_FRAMEWORK_URL: &str = "https://github.com/pioarduino/arduino-esp32/releases/download/3.1.1/framework-arduinoespressif32-3.1.1.tar.gz";

/// ESP32 Arduino framework manager.
pub struct Esp32Framework {
    pub(crate) base: PackageBase,
    pub(crate) install_dir: Option<PathBuf>,
}

impl Esp32Framework {
    /// Create with a hardcoded URL, for tests only: that asset answers HTTP 404,
    /// so this can never be installed (FastLED/fbuild#2128).
    pub fn new(project_dir: &Path, _mcu: &str) -> Self {
        Self {
            base: PackageBase::new(
                "esp32-arduino",
                ESP32_FRAMEWORK_VERSION,
                ESP32_FRAMEWORK_URL,
                ESP32_FRAMEWORK_URL,
                None,
                CacheSubdir::Platforms,
                project_dir,
            )
            .with_compact_windows_install(),
            install_dir: None,
        }
    }

    #[cfg(test)]
    fn with_cache_root(project_dir: &Path, cache_root: &Path, _mcu: &str) -> Self {
        Self {
            base: PackageBase::with_cache_root(
                "esp32-arduino",
                ESP32_FRAMEWORK_VERSION,
                ESP32_FRAMEWORK_URL,
                ESP32_FRAMEWORK_URL,
                None,
                CacheSubdir::Platforms,
                project_dir,
                cache_root,
            )
            .with_compact_windows_install(),
            install_dir: None,
        }
    }

    /// Create from a resolved URL (from platform.json).
    ///
    /// The orchestrator reads `platform.json` → `packages.framework-arduinoespressif32.version`
    /// to get the correct download URL (e.g. espressif/arduino-esp32 release).
    pub fn from_url(project_dir: &Path, url: &str) -> Self {
        // Extract version from URL (e.g., "3.3.7" from ".../3.3.7/esp32-core-3.3.7.tar.xz")
        let version = extract_framework_version(url);

        Self {
            base: PackageBase::new(
                "esp32-arduino",
                &version,
                url,
                "framework-arduinoespressif32",
                None,
                CacheSubdir::Platforms,
                project_dir,
            )
            .with_compact_windows_install(),
            install_dir: None,
        }
    }

    /// Construct with a consumer-supplied override (parsed from the env's
    /// `platform_packages` line in `platformio.ini`). The default
    /// `platform.json`-resolved URL / version / checksum are replaced;
    /// `cache_subdir` and `name` are preserved. See `PackageBase::with_override`
    /// and FastLED/fbuild#672.
    ///
    /// The override completely supersedes the platform.json-derived URL —
    /// there is no merge; the consumer's URL wins outright.
    pub fn with_override(project_dir: &Path, ovr: fbuild_config::PackageOverride) -> Self {
        Self {
            base: PackageBase::new(
                "esp32-arduino",
                ESP32_FRAMEWORK_VERSION,
                ESP32_FRAMEWORK_URL,
                "framework-arduinoespressif32",
                None,
                CacheSubdir::Platforms,
                project_dir,
            )
            .with_compact_windows_install()
            .with_override(ovr),
            install_dir: None,
        }
    }

    /// Override the resolved framework root directory directly.
    ///
    /// Useful when a framework tree is already materialized at a known path
    /// (for example in tests exercising downstream consumers without touching
    /// the global package cache).
    pub fn with_install_dir(mut self, dir: &Path) -> Self {
        self.install_dir = Some(dir.to_path_buf());
        self
    }

    /// Get the resolved root directory of the framework.
    pub(crate) fn resolved_dir(&self) -> PathBuf {
        self.install_dir
            .clone()
            .unwrap_or_else(|| find_framework_root(&self.base.install_path()))
    }

    /// Canonical identity of this installed framework's components, or `None`
    /// when it has none - an unstamped (legacy) tree, a required SDK variant
    /// with no tree or no stamp, or an ambiguous component set.
    ///
    /// This is the framework term of a prebuilt fingerprint (decision 8a):
    /// it is read from the stamps the components wrote in staging and is
    /// independent of which other chips were ever built into the same tree, so
    /// it can key a build fingerprint without a tree walk. `None` means the
    /// caller must treat the framework as unidentifiable and compile from
    /// source rather than inventing an identity.
    pub fn framework_identity(&self, mcu: &str, sdk_variant: &str) -> Option<String> {
        identity::framework_identity(&self.resolved_dir(), mcu, sdk_variant)
    }

    /// Return the ESP-IDF SDK version bundled with the installed framework.
    /// Legacy Arduino cores place it under `tools/sdk`; newer split SDKs use
    /// `tools/esp32-arduino-libs`.
    pub fn bundled_esp_idf_version(&self, mcu: &str) -> Option<String> {
        let root = self.resolved_dir();
        let suffix = Path::new("include/esp_common/include/esp_idf_version.h");
        let header = [
            root.join("tools/sdk").join(mcu).join(suffix),
            root.join("tools/esp32-arduino-libs").join(mcu).join(suffix),
        ]
        .into_iter()
        .find_map(|path| std::fs::read_to_string(path).ok())?;
        let value = |key: &str| {
            header.lines().find_map(|line| {
                let mut words = line.split_whitespace();
                (words.next() == Some("#define") && words.next() == Some(key))
                    .then(|| words.next()?.parse::<u32>().ok())
                    .flatten()
            })
        };
        Some(format!(
            "{}.{}.{}",
            value("ESP_IDF_VERSION_MAJOR")?,
            value("ESP_IDF_VERSION_MINOR")?,
            value("ESP_IDF_VERSION_PATCH")?
        ))
    }

    /// Validate the extracted framework has required structure.
    fn validate(install_dir: &Path) -> fbuild_core::Result<()> {
        let root = find_framework_root(install_dir);

        let cores_dir = root.join("cores").join("esp32");
        if !cores_dir.exists() {
            return Err(fbuild_core::FbuildError::PackageError(format!(
                "ESP32 framework missing cores/esp32/ directory (in {})",
                root.display()
            )));
        }

        let arduino_h = cores_dir.join("Arduino.h");
        if !arduino_h.exists() {
            return Err(fbuild_core::FbuildError::PackageError(
                "ESP32 framework missing cores/esp32/Arduino.h".to_string(),
            ));
        }

        Ok(())
    }
}

/// Subtrees that belong to another component: the SDK/MCU merge writes into them
/// after the core install commits, so they are excluded from the core's identity
/// (decision 8a).
const CORE_EXCLUDED_SUBTREES: &[&str] = &["tools/esp32-arduino-libs", "tools/.libs-archives"];

/// No post-extract mutation of the core's own subtree runs after the staging
/// tree is final, so the recipe starts at 0. Bump it when one is added: a tree
/// mutated after it was stamped must not keep the same identity.
const CORE_RECIPE: u32 = 0;

/// Write the core component's identity into the framework root in `staging`.
///
/// A component with no stamp has no identity, and the prebuilt planner then
/// compiles from source; there is no backfill that re-hashes an installed tree.
fn stamp_core_component(staging: &Path, version: &str) -> fbuild_core::Result<()> {
    use fbuild_packages_fetch::component_id::{ComponentIdentity, content_id, write_stamp};

    let root = find_framework_root(staging);
    let content_id = content_id(&root, CORE_EXCLUDED_SUBTREES)?;
    write_stamp(
        &root,
        &ComponentIdentity::new("core", version, content_id, CORE_RECIPE),
    )
}

#[async_trait::async_trait]
impl crate::Package for Esp32Framework {
    async fn ensure_installed(&self) -> fbuild_core::Result<PathBuf> {
        if self.is_installed() {
            return Ok(self.resolved_dir());
        }

        // Identity is taken in staging, after every staging mutation and before
        // the atomic rename (docs/design/artifact-serving-decisions.md §8a).
        let version = self.base.version.clone();
        let install_path = self
            .base
            .staged_install(move |staging| {
                Self::validate(staging)?;
                stamp_core_component(staging, &version)
            })
            .await?;
        Ok(find_framework_root(&install_path))
    }

    fn is_installed(&self) -> bool {
        if !self.base.is_cached() {
            return false;
        }
        let root = find_framework_root(&self.base.install_path());
        root.join("cores").join("esp32").join("Arduino.h").exists()
    }

    fn get_info(&self) -> PackageInfo {
        self.base.get_info()
    }
}

impl Framework for Esp32Framework {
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
