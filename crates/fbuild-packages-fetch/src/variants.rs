//! Self-contained ESP SDK archive selection; integrity failures never change source.
use std::path::Path;

use fbuild_core::path::NormalizedPath;
use fbuild_core::{FbuildError, Result};

use crate::downloader::{
    self,
    manifest::{
        EntryLookup, MirrorEntry, SliceEntry, artifact_mirrors_env_opt_out, encode_key_for_url,
        expand_mirror_urls, extract_bucket_key_with_mirrors,
    },
};

const LIBS: &str = "framework-arduinoespressif32-libs";

/// The unified Xtensa toolchain. It is also published as per-chip slices,
/// because `lib/<chip>` is the bulk of the 660 MB tree (FastLED/fbuild#1944).
const XTENSA_TOOLCHAIN: &str = "toolchain-xtensa-esp-elf";

/// The SAME artifact under the name `Esp32Toolchain` gives it
/// (`crates/fbuild-toolchain/src/toolchain/esp32.rs`, `new`/`from_resolved`).
///
/// The shard is looked up by URL, so the name only selects the owner -- but a
/// name the map does not know means "not sliced", silently. Publishing the
/// slices while this alias was missing made every ESP32-S3 build download the
/// whole 176 MB unified archive: the `@esp-toolchain` shard was never even
/// fetched, because the toolchain package is called `esp32-xtensa-gcc`
/// (FastLED/fbuild#1944).
const XTENSA_TOOLCHAIN_PACKAGE: &str = "esp32-xtensa-gcc";

/// Manifest shard that lists the slices for `name`, when the artifact is
/// published as per-chip slices at all.
///
/// The RISC-V toolchain stays whole: its multilib directories are ISA
/// variants (`rv32imc/ilp32`), not chips, so there is nothing chip-shaped to
/// slice. `select` therefore returns the whole bundle for it by construction.
fn slice_shard(name: &str) -> Option<&'static str> {
    match name {
        LIBS => Some("@esp-libs"),
        XTENSA_TOOLCHAIN | XTENSA_TOOLCHAIN_PACKAGE => Some("@esp-toolchain"),
        _ => None,
    }
}

/// Whether a fetch may be satisfied by a per-chip prebuilt **slice**, or must
/// take the whole published bundle.
///
/// Decision 1 of `docs/design/artifact-serving-decisions.md` makes
/// `--no-prebuilt-libs` the only public opt-out, and requires it to change what
/// is fetched rather than only what is printed. A per-chip slice *is* the
/// prebuilt artifact (`lib/<chip>` is the bulk of the tree), so a build that
/// must compile framework libraries from source cannot use one: it needs the
/// complete published bundle (FastLED/fbuild#2196).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PrebuiltLibsPolicy {
    /// Default: the per-chip slice is the smaller download.
    #[default]
    Slices,
    /// `--no-prebuilt-libs` / `FBUILD_NO_PREBUILT_LIBS`: never a slice.
    WholeBundle,
}

impl PrebuiltLibsPolicy {
    /// The policy a build request's `fetches_prebuilt_libs()` verdict implies.
    ///
    /// The decision itself is made once, at the CLI boundary
    /// (`fbuild_build::prebuilt::PrebuiltPolicy`); the fetch layer only needs
    /// the boolean, so it takes the verdict and not the whole enum.
    #[must_use]
    pub fn from_fetches_libs(fetches_prebuilt_libs: bool) -> Self {
        if fetches_prebuilt_libs {
            Self::Slices
        } else {
            Self::WholeBundle
        }
    }

    /// Whether the per-chip slice branch may be selected.
    #[must_use]
    pub fn allows_slices(self) -> bool {
        matches!(self, Self::Slices)
    }
}

/// A package fetch with an optional board MCU hint. ESP SDK libs and the
/// unified Xtensa toolchain use it.
pub struct FetchRequest<'a> {
    pub name: &'a str,
    pub version: &'a str,
    pub url: &'a str,
    pub variant: Option<&'a str>,
    /// Whether this request may take a per-chip slice
    /// (FastLED/fbuild#2196, decision 1).
    pub prebuilt_libs: PrebuiltLibsPolicy,
}

pub(crate) struct Selection {
    pub(crate) url: String,
    pub(crate) fallback_urls: Vec<String>,
    pub(crate) slice: Option<SliceEntry>,
    pub(crate) chip: Option<String>,
    pub(crate) checksum: Option<String>,
}

pub(crate) fn chip_name(mcu: &str) -> String {
    mcu.to_ascii_lowercase()
        .replace('-', "")
        .replacen("esp32_", "esp32", 1)
}

fn expand_slice_urls(
    slice: &SliceEntry,
    resolved_url: &str,
    index_mirrors: &[String],
) -> Vec<String> {
    if index_mirrors.is_empty() && artifact_mirrors_env_opt_out() {
        return vec![resolved_url.to_string()];
    }
    let key = slice
        .key
        .as_deref()
        .map(encode_key_for_url)
        .or_else(|| extract_bucket_key_with_mirrors(resolved_url, index_mirrors));
    let Some(key) = key else {
        return vec![resolved_url.to_string()];
    };
    let mirrors: Vec<String> = if !index_mirrors.is_empty() {
        index_mirrors.to_vec()
    } else {
        downloader::mirrors::DEFAULT_MIRRORS
            .iter()
            .filter_map(|tmpl| tmpl.strip_suffix("/{path}").map(str::to_string))
            .collect()
    };
    expand_mirror_urls(&mirrors, &key, &[resolved_url.to_string()])
}

fn resolve_slice_url(base: &str, slice_url: &str) -> Result<String> {
    if slice_url.contains("://") {
        return reqwest::Url::parse(slice_url)
            .map(String::from)
            .map_err(|e| FbuildError::PackageError(format!("invalid slice URL: {e}")));
    }
    reqwest::Url::parse(base)
        .and_then(|b| b.join(slice_url))
        .map(String::from)
        .map_err(|e| FbuildError::PackageError(format!("invalid slice base URL: {e}")))
}

#[cfg(test)]
fn select(
    request: &FetchRequest<'_>,
    entry: Option<&MirrorEntry>,
    base: &str,
) -> Result<Selection> {
    select_with_mirrors(request, entry, base, &[])
}

pub(crate) fn select_with_mirrors(
    request: &FetchRequest<'_>,
    entry: Option<&MirrorEntry>,
    base: &str,
    index_mirrors: &[String],
) -> Result<Selection> {
    if !request.prebuilt_libs.allows_slices() && slice_shard(request.name).is_some() {
        tracing::info!(
            "prebuilt libs disabled; {} takes the whole published bundle, never a chip slice",
            request.name
        );
    }
    let chip = request
        .variant
        .filter(|_| request.prebuilt_libs.allows_slices() && slice_shard(request.name).is_some())
        .map(chip_name);
    if let (Some(chip), Some(entry)) = (&chip, entry) {
        if !entry.yanked {
            if let Some(slice) = entry.slices.as_ref().and_then(|s| s.get(chip)) {
                let resolved = resolve_slice_url(base, &slice.url)?;
                let mut candidates = expand_slice_urls(slice, &resolved, index_mirrors);
                let primary = candidates.remove(0);
                return Ok(Selection {
                    url: primary,
                    fallback_urls: candidates,
                    slice: Some(slice.clone()),
                    checksum: Some(slice.sha256.clone()),
                    chip: Some(chip.clone()),
                });
            }
            tracing::info!("no ESP libs slice for {chip}; using mirrored whole bundle");
        }
    }
    let mut whole_candidates = whole_bundle_candidates(request.url, entry, index_mirrors);
    let whole_url = whole_candidates.remove(0);
    Ok(Selection {
        url: whole_url,
        fallback_urls: whole_candidates,
        slice: None,
        chip: None,
        checksum: entry.filter(|e| !e.yanked).and_then(|e| e.sha256.clone()),
    })
}

fn whole_bundle_candidates(
    request_url: &str,
    entry: Option<&MirrorEntry>,
    index_mirrors: &[String],
) -> Vec<String> {
    let mut candidates = entry
        .filter(|e| !e.yanked)
        .map(|e| {
            let key = e.key.as_deref().map(encode_key_for_url).or_else(|| {
                e.urls
                    .iter()
                    .find_map(|u| extract_bucket_key_with_mirrors(u, index_mirrors))
            });
            match key {
                Some(key) if !index_mirrors.is_empty() => {
                    expand_mirror_urls(index_mirrors, &key, &e.urls)
                }
                _ => e.urls.clone(),
            }
        })
        .unwrap_or_default();
    if candidates.is_empty() {
        candidates.push(request_url.to_string());
    }
    if std::env::var(downloader::mirrors::MIRROR_FIRST_ENV).is_ok()
        && !downloader::mirrors::mirror_first_requested()
    {
        candidates.retain(|u| u != request_url);
        candidates.insert(0, request_url.to_string());
    }
    candidates
}

/// A chip slice the mirror publishes for one artifact, with its integrity
/// pins. Exactly what a download needs; no cache layout, no extraction.
#[derive(Debug, Clone)]
pub(crate) struct SliceFetch {
    pub url: String,
    pub fallback_urls: Vec<String>,
    pub sha256: String,
    pub size: u64,
}

impl SliceFetch {
    /// Ordered mirror URLs to try for this slice (primary first, then fallbacks).
    pub(crate) fn candidate_urls(&self) -> Vec<String> {
        let mut urls = Vec::with_capacity(1 + self.fallback_urls.len());
        urls.push(self.url.clone());
        for url in &self.fallback_urls {
            if !urls.contains(url) {
                urls.push(url.clone());
            }
        }
        urls
    }
}

/// Look up the published slice for `chip` without downloading it.
///
/// `None` means "use the artifact's own URL": no slice is published for this
/// name, this chip, or this artifact, or the manifest is unavailable. A slice
/// that IS listed is authoritative — a corrupt one is a hard error upstream,
/// not a reason to silently fetch the whole archive.
pub(crate) async fn published_slice(
    name: &str,
    version: &str,
    url: &str,
    chip: &str,
) -> Option<SliceFetch> {
    let shard = slice_shard(name)?;
    if !downloader::manifest_enabled(url) {
        return None;
    }
    let manifest = downloader::published_manifest().await?;
    let canonical = downloader::mirrors::canonical_url(url);
    let norm_chip = chip_name(chip);
    let mut entry = match manifest.entry_lookup(&canonical, Some(shard)).await {
        EntryLookup::Found(entry) => Some(entry),
        EntryLookup::NotListed | EntryLookup::Unavailable => None,
    };
    if let Some(ref e) = entry {
        let missing_slice =
            !e.yanked && e.slices.as_ref().and_then(|s| s.get(&norm_chip)).is_none();
        if missing_slice {
            if let Some(EntryLookup::Found(fresh)) = manifest
                .revalidate_slice_miss(&canonical, Some(shard), &norm_chip)
                .await
            {
                entry = Some(fresh);
            }
        }
    }
    let request = FetchRequest {
        name,
        version,
        url,
        variant: Some(chip),
        prebuilt_libs: PrebuiltLibsPolicy::Slices,
    };
    let index_mirrors = manifest.effective_mirrors();
    let base = manifest.active_base_url().unwrap_or_default();
    let selection = select_with_mirrors(&request, entry.as_deref(), &base, &index_mirrors).ok()?;
    let slice = selection.slice?;
    Some(SliceFetch {
        url: selection.url,
        fallback_urls: selection.fallback_urls,
        sha256: slice.sha256,
        size: slice.size,
    })
}

fn archive_path(
    root: &Path,
    request: &FetchRequest<'_>,
    chip: Option<&str>,
    url: &str,
) -> NormalizedPath {
    let suffix = chip.map_or_else(String::new, |c| format!("+{c}"));
    let filename_url = if chip.is_none() { request.url } else { url };
    // Include vendor identity so two upstream URLs cannot alias a version.
    let identity = crate::cache::hash_url(request.url);
    NormalizedPath::from(
        root.join(identity)
            .join(format!("{}@{}{suffix}", request.name, request.version))
            .join(filename_url.rsplit('/').next().unwrap_or("archive.tar.xz")),
    )
}

impl FetchRequest<'_> {
    /// Fetch an archive into a variant-separated cache. A cached whole bundle
    /// serves every MCU. Slices are always checked, including cache hits.
    pub async fn fetch(&self, root: &Path) -> Result<NormalizedPath> {
        let whole = archive_path(root, self, None, self.url);
        if whole.is_file() {
            return Ok(whole);
        }
        let manifest = if downloader::manifest_enabled(self.url) {
            downloader::published_manifest().await
        } else {
            None
        };
        self.fetch_with_manifest(root, manifest.as_deref()).await
    }

    pub(crate) async fn fetch_with_manifest(
        &self,
        root: &Path,
        manifest: Option<&downloader::MirrorManifest>,
    ) -> Result<NormalizedPath> {
        let shard = slice_shard(self.name);
        let canonical = downloader::mirrors::canonical_url(self.url);
        let mut entry = match manifest {
            Some(m) => match m.entry_lookup(&canonical, shard).await {
                EntryLookup::Found(e) => Some(e),
                EntryLookup::NotListed | EntryLookup::Unavailable => None,
            },
            None => None,
        };
        if let (Some(m), Some(ref e), Some(variant)) = (manifest, &entry, self.variant) {
            if self.prebuilt_libs.allows_slices() && shard.is_some() && !e.yanked {
                let norm_chip = chip_name(variant);
                if e.slices.as_ref().and_then(|s| s.get(&norm_chip)).is_none() {
                    if let Some(EntryLookup::Found(fresh)) =
                        m.revalidate_slice_miss(&canonical, shard, &norm_chip).await
                    {
                        entry = Some(fresh);
                    }
                }
            }
        }
        let index_mirrors = manifest.map(|m| m.effective_mirrors()).unwrap_or_default();
        let base = manifest
            .and_then(|m| m.active_base_url())
            .unwrap_or_default();
        let selected = select_with_mirrors(self, entry.as_deref(), &base, &index_mirrors)?;
        self.fetch_selected(root, &selected).await
    }

    async fn fetch_selected(&self, root: &Path, selected: &Selection) -> Result<NormalizedPath> {
        let path = archive_path(root, self, selected.chip.as_deref(), &selected.url);
        if path.is_file() {
            verify(&path, selected.slice.as_ref())?;
            return Ok(path);
        }
        let parent = path
            .parent()
            .ok_or_else(|| FbuildError::PackageError("archive has no parent".into()))?;
        std::fs::create_dir_all(parent)?;
        // Download in scratch, verify once before publishing a cache hit.
        // Mirror failover and retries are permitted; whole-bundle fallback
        // after all slice mirrors fail is not.
        let scratch = tempfile::tempdir_in(parent)?;
        let downloaded = if let Some(slice) = &selected.slice {
            let mut candidates = vec![selected.url.clone()];
            candidates.extend(selected.fallback_urls.iter().cloned());
            downloader::download_verified_candidates(
                &candidates,
                "slice.tar.zst",
                scratch.path(),
                slice.size,
                &slice.sha256,
            )
            .await?
        } else {
            download_whole_candidates(selected, scratch.path()).await?
        };
        std::fs::rename(downloaded, &path)?;
        Ok(path)
    }
}

/// Whole-bundle candidates: operator mirrors (`FBUILD_DOWNLOAD_MIRRORS`, which
/// disables manifest lookup) first resolved like `download_file` did, then the
/// selection's own URLs not already listed (#2263).
pub(crate) fn whole_download_urls(selected: &Selection) -> Vec<String> {
    let mut candidates =
        downloader::mirrors::operator_candidate_urls(&selected.url).unwrap_or_default();
    for url in std::iter::once(&selected.url).chain(&selected.fallback_urls) {
        if !candidates.contains(url) {
            candidates.push(url.clone());
        }
    }
    candidates
}

async fn download_whole_candidates(selected: &Selection, scratch: &Path) -> Result<NormalizedPath> {
    let candidates = whole_download_urls(selected);
    let filename = selected
        .url
        .rsplit('/')
        .next()
        .filter(|s| !s.is_empty())
        .unwrap_or("archive.bin");
    downloader::download_whole_streaming_candidates(
        &candidates,
        filename,
        scratch,
        selected.checksum.as_deref(),
    )
    .await
}

fn verify(path: &Path, slice: Option<&SliceEntry>) -> Result<()> {
    if let Some(slice) = slice {
        if std::fs::metadata(path)?.len() != slice.size {
            return Err(FbuildError::PackageError(format!(
                "slice size mismatch: {}",
                path.display()
            )));
        }
        downloader::verify_checksum(path, &slice.sha256)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::downloader::manifest::MirrorManifest;
    use sha2::{Digest, Sha256};

    const VENDOR: &str = "https://vendor.example/esp32-3.3.5-libs.tar.xz";
    const BASE: &str = "https://bucket.example/manifest.json";

    fn request(chip: &str) -> FetchRequest<'_> {
        FetchRequest {
            name: LIBS,
            version: "3.3.5",
            url: VENDOR,
            variant: Some(chip),
            prebuilt_libs: PrebuiltLibsPolicy::default(),
        }
    }

    fn without_prebuilt(chip: &str) -> FetchRequest<'_> {
        FetchRequest {
            prebuilt_libs: PrebuiltLibsPolicy::WholeBundle,
            ..request(chip)
        }
    }

    fn manifest(with_slices: bool) -> MirrorManifest {
        let mut asset = serde_json::json!({"urls": ["https://mirror.example/whole.tar.xz", VENDOR], "sha256": "a".repeat(64)});
        if with_slices {
            asset["slices"] = serde_json::json!({"esp32s3": {"url": "slices/s3.tar.zst", "size": 3, "sha256": "b".repeat(64), "format": "tar.zst"}});
        }
        MirrorManifest::parse(&serde_json::to_vec(&serde_json::json!({"kind":"Release", "schema_version":1,"components":[{"asset":asset}]})).unwrap()).unwrap()
    }

    /// The toolchain slice has to be selected for the SAME chip token the
    /// slicer names its archives with, and never for a chip it has no slice
    /// for -- silently using another chip's compiler tree fails at link.
    #[tokio::test]
    async fn toolchain_slices_are_chip_scoped_and_xtensa_only() {
        let mut asset = serde_json::json!({"urls": ["https://mirror.example/tc.tar.gz", VENDOR]});
        asset["slices"] = serde_json::json!({
            "esp32s3": {"url": "slices/tc-esp32s3.tar.zst", "size": 3, "sha256": "c".repeat(64), "format": "tar.zst"}
        });
        let manifest = MirrorManifest::parse(
            &serde_json::to_vec(&serde_json::json!({
                "kind": "Release", "schema_version": 1,
                "components": [{"asset": asset}]
            }))
            .unwrap(),
        )
        .unwrap();
        let entry = match manifest.entry_lookup(VENDOR, None).await {
            EntryLookup::Found(entry) => entry,
            _ => panic!("missing entry"),
        };

        let toolchain = |chip: &'static str| FetchRequest {
            name: "toolchain-xtensa-esp-elf",
            version: "14.2.0_20241119",
            url: VENDOR,
            variant: Some(chip),
            prebuilt_libs: PrebuiltLibsPolicy::default(),
        };
        let sliced = select(&toolchain("ESP32-S3"), Some(&entry), BASE).unwrap();
        assert_eq!(
            sliced.url,
            "https://bucket.example/slices/tc-esp32s3.tar.zst"
        );
        assert_eq!(sliced.chip.as_deref(), Some("esp32s3"));
        // No slice for this chip: the whole archive is the fallback -- the
        // mirrored copy when the entry names one, else the vendor URL.
        let whole = select(&toolchain("esp32c2"), Some(&entry), BASE).unwrap();
        assert_eq!(whole.url, "https://mirror.example/tc.tar.gz");
        assert!(whole.slice.is_none());
        assert_eq!(
            select(&toolchain("esp32c2"), None, BASE).unwrap().url,
            VENDOR
        );
        // RISC-V multilibs are ISA-shaped, not chip-shaped: never sliced.
        let riscv = FetchRequest {
            name: "toolchain-riscv32-esp",
            ..toolchain("esp32c3")
        };
        assert!(select(&riscv, Some(&entry), BASE).unwrap().slice.is_none());
        assert_eq!(slice_shard(LIBS), Some("@esp-libs"));
        assert_eq!(
            slice_shard("toolchain-xtensa-esp-elf"),
            Some("@esp-toolchain")
        );
        assert_eq!(slice_shard("toolchain-riscv32-esp"), None);
        assert_eq!(slice_shard("platform-espressif32"), None);
    }

    /// Both names this artifact is constructed under must reach the shard.
    ///
    /// `esp32-xtensa-gcc` is what `Esp32Toolchain::new`/`from_resolved` pass to
    /// `PackageBase` in `crates/fbuild-toolchain/src/toolchain/esp32.rs`; the
    /// manifest name is what the slicer/publisher use. Looking the shard up by
    /// URL hides the difference until a real build silently downloads the whole
    /// archive (FastLED/fbuild#1944).
    #[test]
    fn every_name_the_esp_orchestrator_builds_resolves_to_the_toolchain_shard() {
        for name in [XTENSA_TOOLCHAIN, "esp32-xtensa-gcc"] {
            assert_eq!(slice_shard(name), Some("@esp-toolchain"), "{name}");
        }
        // The RISC-V toolchain keeps the whole archive under either of its
        // names: its multilibs are ISA variants, not chips.
        for name in ["toolchain-riscv32-esp", "esp32-riscv-gcc"] {
            assert_eq!(slice_shard(name), None, "{name}");
        }
    }

    #[test]
    fn mcu_normalization_preserves_engineering_sample_directory_suffix() {
        for (mcu, chip) in [
            ("ESP32-S3", "esp32s3"),
            ("esp32_s3", "esp32s3"),
            ("esp32p4_es", "esp32p4_es"),
        ] {
            assert_eq!(chip_name(mcu), chip);
        }
    }

    #[tokio::test]
    async fn old_and_new_manifests_selection_matrix_and_relative_bases() {
        let old = manifest(false);
        let new = manifest(true);
        let entry = match new.entry_lookup(VENDOR, None).await {
            EntryLookup::Found(e) => e,
            _ => panic!("missing entry"),
        };
        assert_eq!(select(&request("esp32s3"), None, BASE).unwrap().url, VENDOR);
        let old_entry = match old.entry_lookup(VENDOR, None).await {
            EntryLookup::Found(e) => e,
            _ => panic!("missing entry"),
        };
        assert!(old_entry.slices.is_none());
        assert_eq!(
            select(&request("esp32c3"), Some(&entry), BASE).unwrap().url,
            "https://mirror.example/whole.tar.xz"
        );
        for (base, expected) in [
            (BASE, "https://bucket.example/slices/s3.tar.zst"),
            (
                "https://fastled.github.io/fbuild/mirror/manifest.json",
                "https://fastled.github.io/fbuild/mirror/slices/s3.tar.zst",
            ),
        ] {
            let selection = select(&request("ESP32-S3"), Some(&entry), base).unwrap();
            assert_eq!(selection.url, expected);
            assert_eq!(selection.chip.as_deref(), Some("esp32s3"));
        }
        let mut other = request("esp32s3");
        other.name = "toolchain";
        assert!(select(&other, Some(&entry), BASE).unwrap().slice.is_none());
    }

    /// Decision 1's opt-out must change the SELECTION, not only the notice
    /// line (FastLED/fbuild#2196). With prebuilt libs disabled the fetch layer
    /// takes the whole published bundle and never the `@esp-libs` chip slice --
    /// a slice *is* the prebuilt artifact the user just refused.
    #[tokio::test]
    async fn disabled_prebuilt_libs_select_the_whole_bundle_never_a_slice() {
        let entry = match manifest(true).entry_lookup(VENDOR, None).await {
            EntryLookup::Found(entry) => entry,
            _ => panic!("missing entry"),
        };
        // The control: the same request with the default policy takes the slice,
        // so the assertion below cannot pass for the wrong reason.
        let sliced = select(&request("ESP32-S3"), Some(&entry), BASE).unwrap();
        assert_eq!(sliced.url, "https://bucket.example/slices/s3.tar.zst");

        let whole = select(&without_prebuilt("ESP32-S3"), Some(&entry), BASE).unwrap();
        assert_eq!(whole.url, "https://mirror.example/whole.tar.xz");
        assert!(whole.slice.is_none(), "a slice was selected while disabled");
        assert!(whole.chip.is_none(), "the selection is still chip-scoped");

        // No mirrored entry: the vendor URL, and still no slice.
        let direct = select(&without_prebuilt("ESP32-S3"), None, BASE).unwrap();
        assert_eq!(direct.url, VENDOR);
        assert!(direct.slice.is_none());
    }

    #[test]
    fn policy_from_the_build_request_verdict() {
        assert_eq!(
            PrebuiltLibsPolicy::from_fetches_libs(true),
            PrebuiltLibsPolicy::Slices
        );
        assert_eq!(
            PrebuiltLibsPolicy::from_fetches_libs(false),
            PrebuiltLibsPolicy::WholeBundle
        );
        assert_eq!(PrebuiltLibsPolicy::default(), PrebuiltLibsPolicy::Slices);
        assert!(PrebuiltLibsPolicy::default().allows_slices());
        assert!(!PrebuiltLibsPolicy::WholeBundle.allows_slices());
    }

    #[tokio::test]
    async fn slice_cache_is_chip_specific_and_whole_serves_both() {
        let tmp = tempfile::tempdir().unwrap();
        let s3 = request("esp32s3");
        let c3 = request("esp32c3");
        let slice = archive_path(tmp.path(), &s3, Some("esp32s3"), "s3.tar.zst");
        std::fs::create_dir_all(slice.parent().unwrap()).unwrap();
        std::fs::write(&slice, b"slice").unwrap();
        assert!(!archive_path(tmp.path(), &c3, Some("esp32c3"), "c3.tar.zst").exists());
        for request in [&s3, &c3] {
            assert!(!archive_path(tmp.path(), request, None, VENDOR).exists());
        }
        let whole = archive_path(tmp.path(), &s3, None, VENDOR);
        assert_eq!(
            whole,
            archive_path(
                tmp.path(),
                &s3,
                None,
                "https://mirror.example/renamed.tar.xz"
            )
        );
        std::fs::create_dir_all(whole.parent().unwrap()).unwrap();
        std::fs::write(&whole, b"whole").unwrap();
        assert_eq!(whole, archive_path(tmp.path(), &c3, None, VENDOR));
        assert_eq!(s3.fetch(tmp.path()).await.unwrap(), whole);
        assert_eq!(c3.fetch(tmp.path()).await.unwrap(), whole);
    }

    #[tokio::test]
    async fn corrupt_slice_is_hard_error_without_bundle_request() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buffer = [0; 2048];
            let n = stream.read(&mut buffer).unwrap();
            assert!(String::from_utf8_lossy(&buffer[..n]).starts_with("GET /slice "));
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\nConnection: close\r\n\r\nbad")
                .unwrap();
            listener.set_nonblocking(true).unwrap();
            // A bundle request would already be queued before fetch returns;
            // the test joins only after that return, below.
            listener
        });
        let tmp = tempfile::tempdir().unwrap();
        let selected = Selection {
            url: format!("http://{addr}/slice"),
            fallback_urls: Vec::new(),
            chip: Some("esp32s3".into()),
            checksum: None,
            slice: Some(SliceEntry {
                key: None,
                url: "slice".into(),
                sha256: format!("{:x}", Sha256::digest(b"ok!")),
                size: 3,
                format: "tar.zst".into(),
            }),
        };
        let error = request("esp32s3")
            .fetch_selected(tmp.path(), &selected)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("checksum mismatch"), "{error}");
        let listener = server.join().unwrap();
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
        let path = archive_path(
            tmp.path(),
            &request("esp32s3"),
            Some("esp32s3"),
            &selected.url,
        );
        assert!(!path.exists());
    }

    #[test]
    fn cached_slice_size_and_digest_are_verified() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("slice");
        std::fs::write(&path, b"abc").unwrap();
        let mut slice = SliceEntry {
            key: None,
            url: "slice".into(),
            sha256: format!("{:x}", Sha256::digest(b"abc")),
            size: 3,
            format: "tar.zst".into(),
        };
        verify(&path, Some(&slice)).unwrap();
        slice.size = 4;
        assert!(
            verify(&path, Some(&slice))
                .unwrap_err()
                .to_string()
                .contains("size mismatch")
        );
        slice.size = 3;
        slice.sha256 = "0".repeat(64);
        assert!(
            verify(&path, Some(&slice))
                .unwrap_err()
                .to_string()
                .contains("checksum mismatch")
        );
    }

    #[tokio::test]
    async fn slice_selection_expands_index_mirrors_ahead_of_shard_slice_url() {
        let spaces_slice = "https://fbuild.sfo3.digitaloceanspaces.com/v1/espressif/esp32-arduino-libs/release/3.3.5/esp32s3/esp32-arduino-libs-3.3.5-esp32s3.tar.zst";
        let r2_base = "https://pub-7c5c27ede6434441a4ba3cd065938e8c.r2.dev";
        let asset = serde_json::json!({
            "urls": ["https://fbuild.sfo3.digitaloceanspaces.com/v1/espressif/esp32-arduino-libs/release/3.3.5/whole/whole.tar.xz", VENDOR],
            "sha256": "a".repeat(64),
            "slices": {
                "esp32s3": {
                    "url": spaces_slice,
                    "size": 100,
                    "sha256": "b".repeat(64),
                    "format": "tar.zst"
                }
            }
        });
        let m = MirrorManifest::parse(
            &serde_json::to_vec(&serde_json::json!({
                "kind": "Release",
                "schema_version": 1,
                "components": [{"asset": asset}]
            }))
            .unwrap(),
        )
        .unwrap();
        let entry = match m.entry_lookup(VENDOR, None).await {
            EntryLookup::Found(e) => e,
            _ => panic!("missing entry"),
        };
        let selected = select_with_mirrors(
            &request("esp32s3"),
            Some(&entry),
            BASE,
            &[r2_base.to_string()],
        )
        .unwrap();
        assert_eq!(
            selected.url,
            format!(
                "{r2_base}/v1/espressif/esp32-arduino-libs/release/3.3.5/esp32s3/esp32-arduino-libs-3.3.5-esp32s3.tar.zst"
            )
        );
        assert!(
            selected.fallback_urls.contains(&spaces_slice.to_string()),
            "DO Spaces slice URL must remain as fallback: {:?}",
            selected.fallback_urls
        );
    }
}
