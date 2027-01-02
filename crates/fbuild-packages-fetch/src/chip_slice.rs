//! Per-chip archive slices for packages installed through [`PackageBase`]
//! (FastLED/fbuild#1944).
//!
//! The ESP32 toolchain ships one 660 MB tree for every Xtensa chip, but the
//! per-chip SDK libraries (`lib/esp32`, `lib/esp32s2`, `lib/esp32s3`, ...) are
//! the removable bulk: the compiler, linker and top-level multilibs are chip
//! shared. `ci/slice_toolchain.py` publishes one archive per chip, and a
//! package that knows its chip prefers that archive when the mirror lists it.
//!
//! Two rules make the client side safe:
//!
//! * A slice installs into its own chip-scoped cache directory. A slice holds
//!   ONE chip's libraries, so putting it in the shared directory would let a
//!   build for a different chip find a tree that looks installed and fail at
//!   link. A whole archive keeps the shared directory, which serves every
//!   chip, and is preferred when it already exists (no re-download for hosts
//!   that installed before slicing existed).
//! * A slice that IS listed is authoritative: a corrupt one fails the install
//!   instead of quietly downloading the full archive, so a bad publish is
//!   visible rather than merely slow. Only "no slice published for this chip"
//!   falls back.
use std::path::Path;

use fbuild_core::path::NormalizedPath;

use crate::install_status::{self, InstallPhase, InstallRole};
use crate::{PackageBase, downloader, variants};

impl PackageBase {
    /// The chip-scoped install path, when this package prefers a slice.
    pub fn chip_install_path(&self) -> Option<NormalizedPath> {
        let chip = self.slice_chip.as_deref()?;
        if let Some(path) = self.compact_install_path(Some(chip)) {
            return Some(path);
        }
        let shared = self.install_path();
        let name = shared.file_name()?.to_string_lossy().into_owned();
        Some(NormalizedPath::new(
            shared.with_file_name(format!("{name}+{chip}")),
        ))
    }

    /// Where a fresh install commits, and the index version of its row. Only a
    /// slice is chip-scoped: a whole archive serves every chip, so it takes the
    /// shared path instead of being stored once per chip (FastLED/fbuild#2781).
    pub(crate) fn install_target(
        &self,
        slice: Option<&variants::SliceFetch>,
    ) -> (NormalizedPath, String) {
        match slice.and_then(|_| self.chip_install_path()) {
            Some(path) => (path, self.effective_version()),
            None => (
                NormalizedPath::new(self.install_path()),
                self.version.clone(),
            ),
        }
    }

    /// Prefer a published per-chip slice for `chip`. The token is normalized
    /// exactly like the manifest's slice keys.
    pub fn set_slice_variant(&mut self, chip: &str) {
        self.slice_chip = Some(variants::chip_name(chip));
    }

    /// Builder form of [`Self::set_slice_variant`].
    pub fn with_slice_variant(mut self, chip: &str) -> Self {
        self.set_slice_variant(chip);
        self
    }

    /// The install directory actually on disk: the shared tree when it exists
    /// (a whole archive serves every chip), else this chip's slice.
    pub fn installed_path(&self) -> NormalizedPath {
        if let Some(hit) = self.seed_entry().and_then(|entry| entry.lookup()) {
            return hit;
        }
        self.installed_dirs()
            .into_iter()
            .find(|path| Self::is_complete_install(path.as_path()))
            .unwrap_or_else(|| NormalizedPath::new(self.install_path()))
    }

    /// Shared install first, then this chip's slice.
    pub(crate) fn installed_dirs(&self) -> Vec<NormalizedPath> {
        let mut dirs = vec![NormalizedPath::new(self.install_path())];
        dirs.extend(self.chip_install_path());
        dirs
    }

    pub(crate) fn is_complete_install(path: &Path) -> bool {
        path.is_dir() && crate::disk_cache::paths::install_complete_sentinel(path).exists()
    }

    /// The first candidate install dir that is a *complete* install.
    ///
    /// Candidates are the shared path and this chip's slice dir, in that
    /// order (see `installed_dirs`). Existence alone is not a hit: only a
    /// directory carrying the `.install_complete` sentinel counts, because
    /// anything else is a partial tree that must be repaired
    /// (FastLED/fbuild#2043).
    pub(crate) fn complete_install_dir(&self) -> Option<NormalizedPath> {
        self.installed_dirs()
            .into_iter()
            .find(|path| Self::is_complete_install(path.as_path()))
    }

    /// Move a sentinel-less install directory aside so a fresh install can
    /// commit atomically at its path.
    ///
    /// Never deletes: the tree may hold a partial extract still worth
    /// diagnosing, and a repair must not destroy a user's data. The successor
    /// name is deterministic (`<name>.incomplete`), so repeated repairs replace
    /// the previous quarantine instead of accumulating trees.
    pub(crate) fn quarantine_incomplete_install(path: &Path) -> fbuild_core::Result<()> {
        if !path.exists() {
            return Ok(());
        }
        let aside = path.with_file_name(format!(
            "{}.incomplete",
            path.file_name().unwrap_or_default().to_string_lossy()
        ));
        if aside.is_dir() {
            let _ = std::fs::remove_dir_all(&aside);
        } else if aside.exists() {
            let _ = std::fs::remove_file(&aside);
        }
        fbuild_core::platform::fs::rename_path(path, &aside).map_err(|e| {
            fbuild_core::FbuildError::PackageError(format!(
                "failed to quarantine incomplete install at {}: {}",
                path.display(),
                e
            ))
        })?;
        tracing::warn!(
            "install at {} has no .install_complete sentinel; moved it to {} and reinstalling",
            path.display(),
            aside.display()
        );
        Ok(())
    }

    /// The cache version token, chip-scoped when a slice may be installed, so
    /// the DiskCache index keeps one row per chip.
    pub(crate) fn effective_version(&self) -> String {
        match &self.slice_chip {
            Some(chip) => format!("{}+{chip}", self.version),
            None => self.version.clone(),
        }
    }

    /// Download `slice` when given, else the whole artifact. The caller picked
    /// the install directory from the same value, so a slice cannot land in the
    /// shared one. Also returns whether a slice was fetched.
    ///
    /// The caller must know: `self.checksum` pins the WHOLE archive, so a slice
    /// — already verified against its own published digest in
    /// [`Self::download_slice`] — must not be re-checked against it. Doing so
    /// failed every slice install with `expected <whole sha>, got <slice sha>`
    /// (FastLED/fbuild#1944).
    pub(crate) async fn acquire_archive(
        &self,
        slice: Option<&variants::SliceFetch>,
        dir: &Path,
    ) -> fbuild_core::Result<(NormalizedPath, bool)> {
        match slice {
            Some(slice) => Ok((self.download_slice(slice, dir).await?, true)),
            None => Ok((self.download_whole(dir).await?, false)),
        }
    }

    /// The whole artifact, from its own URL.
    async fn download_whole(&self, dir: &Path) -> fbuild_core::Result<NormalizedPath> {
        tracing::info!("downloading {} v{}", self.name, self.version);
        let name = self.name.clone();
        let version = self.version.clone();
        downloader::download_file_with_progress_using(
            &self.url,
            dir,
            self.checksum.as_deref(),
            &mut |progress: &downloader::DownloadProgress| {
                install_status::publish_install_status(install_status::status(
                    &name,
                    Some(&version),
                    InstallPhase::Downloading,
                    InstallRole::Installer,
                    progress.format_message(),
                    None::<String>,
                ));
            },
        )
        .await
        .map(NormalizedPath::new)
    }

    pub(crate) async fn published_slice(&self) -> Option<variants::SliceFetch> {
        #[cfg(test)]
        if let Some(slice) = &self.forced_slice {
            return Some(slice.clone());
        }
        let chip = self.slice_chip.as_deref()?;
        variants::published_slice(&self.name, &self.version, &self.url, chip).await
    }

    async fn download_slice(
        &self,
        slice: &variants::SliceFetch,
        dir: &Path,
    ) -> fbuild_core::Result<NormalizedPath> {
        let chip = self.slice_chip.as_deref().unwrap_or("?");
        tracing::info!(
            "downloading {} v{} {} chip slice ({} MB)",
            self.name,
            self.version,
            chip,
            slice.size / 1_000_000
        );
        // `.tar.zst` so the extractor selects the zstd reader.
        let name = self.name.clone();
        let version = self.version.clone();
        downloader::download_verified_candidates_with_progress(
            &slice.candidate_urls(),
            "slice.tar.zst",
            dir,
            slice.size,
            &slice.sha256,
            &mut |progress: &downloader::DownloadProgress| {
                install_status::publish_install_status(install_status::status(
                    &name,
                    Some(&version),
                    InstallPhase::Downloading,
                    InstallRole::Installer,
                    progress.format_message(),
                    None::<String>,
                ));
            },
        )
        .await
    }
}
