//! Mirror fallback for downloads (FastLED/fbuild#1463): the primary URL gets
//! the full retry policy first, then each configured mirror in turn.
//! `FBUILD_DOWNLOAD_MIRROR_FIRST` flips that order for operators who trust
//! their mirror more than the vendor, keeping the primary as the last resort.

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Mutex, OnceLock};

use fbuild_core::path::NormalizedPath;
use fbuild_core::{FbuildError, Result};
use sha2::Digest;

use super::manifest::{
    self, ARTIFACT_MIRRORS_ENV, EntryLookup, MirrorEntry, expand_mirror_urls,
    extract_bucket_key_from_url, is_loopback_url, parse_artifact_mirrors_env,
};
use super::{
    DownloadProgress, RetryTiming, download_file_with_progress_named, get_with_retry_timed,
    hex_encode, verify_checksum,
};

/// Env var that moves the configured mirrors ahead of the primary URL.
pub(super) const MIRROR_FIRST_ENV: &str = "FBUILD_DOWNLOAD_MIRROR_FIRST";

/// Env var listing operator-configured mirrors.
pub(super) const MIRRORS_ENV: &str = "FBUILD_DOWNLOAD_MIRRORS";

/// Primary public artifact mirror (Cloudflare R2 `fbuild` bucket — free egress,
/// FastLED/fbuild#2239). Object keys are [`mirror_path`]s.
pub(super) const R2_MIRROR: &str = "https://pub-7c5c27ede6434441a4ba3cd065938e8c.r2.dev/{path}";

/// Secondary built-in artifact mirror (DigitalOcean Spaces `fbuild`, `sfo3`),
/// kept as failover behind R2 (FastLED/fbuild#1806, #2239).
pub(super) const DO_SPACES_MIRROR: &str = "https://fbuild.sfo3.digitaloceanspaces.com/{path}";

/// Primary built-in mirror template (alias for [`R2_MIRROR`]).
#[cfg(test)]
pub(super) const DEFAULT_MIRROR: &str = R2_MIRROR;

/// Ordered built-in mirrors used when `FBUILD_DOWNLOAD_MIRRORS` is unset and
/// no manifest `mirrors[]` entry overrides them.
pub(crate) const DEFAULT_MIRRORS: &[&str] = &[R2_MIRROR, DO_SPACES_MIRROR];

/// Consecutive failures before a mirror host is skipped for the rest of the
/// process (Decision 5, FastLED/fbuild#2239).
pub(super) const CIRCUIT_BREAKER_THRESHOLD: u32 = 3;

/// Per-process mirror host circuit breaker. Never skips primary/vendor URLs.
#[derive(Debug, Default)]
pub(crate) struct MirrorCircuitBreaker {
    failures: Mutex<HashMap<String, u32>>,
}

impl MirrorCircuitBreaker {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn is_tripped(&self, url: &str) -> bool {
        let Some(host) = mirror_host(url) else {
            return false;
        };
        self.failures
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&host)
            .copied()
            .unwrap_or(0)
            >= CIRCUIT_BREAKER_THRESHOLD
    }

    pub(crate) fn record_failure(&self, url: &str) {
        let Some(host) = mirror_host(url) else {
            return;
        };
        let mut map = self.failures.lock().unwrap_or_else(|e| e.into_inner());
        let count = map.entry(host.clone()).or_insert(0);
        *count = count.saturating_add(1);
        if *count == CIRCUIT_BREAKER_THRESHOLD {
            tracing::warn!(
                "mirror host {host} failed {CIRCUIT_BREAKER_THRESHOLD} consecutive times; \
                 skipping it for the rest of this process"
            );
        }
    }

    pub(crate) fn record_success(&self, url: &str) {
        let Some(host) = mirror_host(url) else {
            return;
        };
        self.failures
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&host);
    }
}

pub(crate) fn circuit_breaker() -> &'static MirrorCircuitBreaker {
    static BREAKER: OnceLock<MirrorCircuitBreaker> = OnceLock::new();
    BREAKER.get_or_init(MirrorCircuitBreaker::new)
}

fn mirror_host(url: &str) -> Option<String> {
    let (_, rest) = url.split_once("://")?;
    let authority = rest.split(['/', '?', '#']).next()?;
    if authority.is_empty() {
        return None;
    }
    Some(authority.to_ascii_lowercase())
}

/// Mirror bases from a `FBUILD_DOWNLOAD_MIRRORS` value (comma or whitespace
/// separated). Each entry is either a base URL, to which the file name is
/// appended, or a template containing `{filename}` or `{path}`.
fn parse_mirrors(value: &str) -> Vec<String> {
    value
        .split(|c: char| c == ',' || c.is_whitespace())
        .filter(|m| !m.is_empty())
        .map(str::to_string)
        .collect()
}

/// Where one download may come from and in which order.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Candidates {
    /// The primary URL at index 0, then every mirror.
    pub urls: Vec<String>,
    /// Indices into `urls` in the order to try them; always includes 0.
    pub order: Vec<usize>,
    /// SHA-256 that bytes served by a mirror must match, when known.
    pub mirror_sha256: Option<String>,
}

impl Candidates {
    /// `urls` tried primary-first, or mirrors-first with the primary last.
    pub fn new(urls: Vec<String>, mirror_first: bool) -> Self {
        let order = attempt_order(urls.len(), mirror_first);
        Self {
            urls,
            order,
            mirror_sha256: None,
        }
    }
}

/// [`resolve_with`] using the server-side manifest (FastLED/fbuild#1810),
/// which is consulted only when no operator mirrors are configured and the
/// download is not to the loopback host.
pub(crate) fn manifest_enabled(url: &str) -> bool {
    std::env::var(MIRRORS_ENV).is_err() && !is_loopback_url(url)
}

pub(super) async fn resolve_candidates(url: &str) -> Candidates {
    let manifest = if manifest_enabled(url) {
        manifest::current().await
    } else {
        None
    };
    let canonical = canonical_url(url);
    let index_mirrors: Vec<String> = match &manifest {
        Some(m) => m.effective_mirrors(),
        None => std::env::var(ARTIFACT_MIRRORS_ENV)
            .ok()
            .map(|v| parse_artifact_mirrors_env(&v))
            .unwrap_or_default(),
    };
    let lookup = match &manifest {
        Some(manifest) => {
            manifest
                .entry_lookup(&canonical, registry_owner(&canonical).as_deref())
                .await
        }
        None => EntryLookup::NotListed,
    };
    match lookup {
        EntryLookup::Found(entry) => {
            resolve_with_mirrors(url, Some(entry.as_ref()), &index_mirrors)
        }
        EntryLookup::NotListed => resolve_with_mirrors(url, None, &index_mirrors),
        EntryLookup::Unavailable => resolve_unverified(url),
    }
}

/// Built-in mirror templates, prefixed with any Index-declared `mirrors[]`.
fn default_mirror_templates(index_mirrors: &[String]) -> Vec<String> {
    let mut out = Vec::with_capacity(index_mirrors.len() + DEFAULT_MIRRORS.len());
    for base in index_mirrors {
        let tmpl = format!("{}/{{path}}", base.trim_end_matches('/'));
        if !out.contains(&tmpl) {
            out.push(tmpl);
        }
    }
    for &builtin in DEFAULT_MIRRORS {
        let tmpl = builtin.to_string();
        if !out.contains(&tmpl) {
            out.push(tmpl);
        }
    }
    out
}

/// Candidates when the manifest indexes this URL's owner but that owner's
/// shard could not be loaded (FastLED/fbuild#1825 item 4): no SHA-256 from the
/// manifest guards the bucket's bytes for the object, so the vendor is tried
/// first and the built-in buckets stay last resorts. A download the caller
/// verifies anyway is unaffected; an explicit `FBUILD_DOWNLOAD_MIRROR_FIRST`
/// keeps the operator's order.
pub(super) fn resolve_unverified(url: &str) -> Candidates {
    if std::env::var(MIRROR_FIRST_ENV).is_ok() {
        return resolve_with(url, None);
    }
    if mirror_path(url).is_none() {
        return Candidates::new(vec![url.to_string()], false);
    }
    Candidates::new(candidate_urls(url, &default_mirror_templates(&[])), false)
}

/// Candidates for `url`, highest precedence first:
///
/// 1. `FBUILD_DOWNLOAD_MIRRORS` set (even empty, which opts out): exactly
///    those mirrors, ordered by `FBUILD_DOWNLOAD_MIRROR_FIRST`.
/// 2. An entry in the server-side manifest listing `url`: its URLs expanded
///    across any Index `mirrors[]` in published order (or
///    `FBUILD_DOWNLOAD_MIRROR_FIRST`'s, when set), its SHA-256 guarding mirror
///    bytes. A yanked entry means the primary only.
/// 3. Index `mirrors[]` + built-in [`DEFAULT_MIRRORS`] for hosts the bucket
///    mirrors, tried first unless `FBUILD_DOWNLOAD_MIRROR_FIRST` says otherwise.
/// 4. The primary URL alone.
pub(super) fn resolve_with(url: &str, entry: Option<&MirrorEntry>) -> Candidates {
    resolve_with_mirrors(url, entry, &[])
}

pub(super) fn resolve_with_mirrors(
    url: &str,
    entry: Option<&MirrorEntry>,
    index_mirrors: &[String],
) -> Candidates {
    if let Ok(value) = std::env::var(MIRRORS_ENV) {
        return Candidates::new(
            candidate_urls(url, &parse_mirrors(&value)),
            mirror_first_requested(),
        );
    }
    if let Some(entry) = entry {
        return from_manifest(url, entry, index_mirrors);
    }
    if mirror_path(url).is_none() {
        return Candidates::new(vec![url.to_string()], false);
    }
    let mirror_first = std::env::var(MIRROR_FIRST_ENV).map_or(true, |_| mirror_first_requested());
    Candidates::new(
        candidate_urls(url, &default_mirror_templates(index_mirrors)),
        mirror_first,
    )
}

/// The form the manifest lists a URL in. The registry API hands out
/// download URLs with a literal space in some owner and package names
/// (`.../download/dmytro korniienko/...`); the manifest, like the request on
/// the wire, has `%20`.
pub(super) fn canonical_url(url: &str) -> String {
    url.replace(' ', "%20")
}

fn from_manifest(url: &str, entry: &MirrorEntry, index_mirrors: &[String]) -> Candidates {
    if entry.yanked {
        return Candidates::new(vec![url.to_string()], false);
    }
    let canonical = canonical_url(url);
    let is_primary = |u: &String| *u == url || *u == canonical;
    let bucket_key = entry
        .key
        .clone()
        .or_else(|| mirror_path(&canonical))
        .or_else(|| {
            entry
                .urls
                .iter()
                .find_map(|u| extract_bucket_key_from_url(u))
        });
    let published_urls = match bucket_key.as_deref() {
        Some(key) if !index_mirrors.is_empty() => {
            expand_mirror_urls(index_mirrors, key, &entry.urls)
        }
        _ => entry.urls.clone(),
    };
    let mut urls = vec![url.to_string()];
    urls.extend(published_urls.iter().filter(|u| !is_primary(u)).cloned());
    let mut order: Vec<usize> = if std::env::var(MIRROR_FIRST_ENV).is_ok() {
        attempt_order(urls.len(), mirror_first_requested())
    } else {
        published_urls
            .iter()
            .filter_map(|u| {
                if is_primary(u) {
                    Some(0)
                } else {
                    urls.iter().position(|c| c == u)
                }
            })
            .collect()
    };
    // The primary is always tried: its error is the one reported, and a
    // manifest that omits it must never leave it out.
    if !order.contains(&0) {
        order.push(0);
    }
    Candidates {
        urls,
        order,
        mirror_sha256: entry.sha256.clone(),
    }
}

/// `Err` naming both digests when `bytes` do not hash to `expected`.
fn check_mirror_digest(bytes: &[u8], expected: &str) -> std::result::Result<(), String> {
    let actual = hex_encode(&sha2::Sha256::digest(bytes));
    if actual == expected {
        Ok(())
    } else {
        Err(format!(
            "mirror bytes have sha256 {actual}, manifest expects {expected}"
        ))
    }
}

/// True when `FBUILD_DOWNLOAD_MIRROR_FIRST` is truthy: the mirrors are then
/// tried before the primary URL. Parsed by [`fbuild_core::env_flag`], the one
/// canonical truth table for every fbuild flag (FastLED/fbuild#1798).
pub(super) fn mirror_first_requested() -> bool {
    fbuild_core::env_flag::is_set(MIRROR_FIRST_ENV)
}

/// Attempt order over [`candidate_urls`]'s output. The primary (index 0)
/// leads; under `mirror_first` the mirrors lead and the primary becomes the
/// last resort, so a stale mirror can never be the only thing tried.
pub(super) fn attempt_order(count: usize, mirror_first: bool) -> Vec<usize> {
    if mirror_first && count > 1 {
        (1..count).chain(std::iter::once(0)).collect()
    } else {
        (0..count).collect()
    }
}

/// Host serving PlatformIO registry downloads, whose `/download/`-relative
/// path a mirror bucket reproduces key for key.
const REGISTRY_DOWNLOAD_HOST: &str = "dl.registry.platformio.org";

/// Vendor hosts, besides the PlatformIO registry, whose files fbuild's bucket
/// mirrors under `vendor/<host>/<path>` (FastLED/fbuild#2029). ARM's toolchain
/// tarballs are served only from `developer.arm.com`, which answers 503 for
/// hours at a time and takes every nRF52 build with it; the bucket copy lets a
/// build survive that. Keys stay inside the `vendor/` root so the registry
/// index does not mistake a host for a package owner.
const MIRRORED_VENDOR_HOSTS: &[&str] = &["developer.arm.com"];

/// The registry owner of `url` (the first [`registry_path`] segment), which
/// names its manifest shard. `None` off the registry: a mirrored vendor host
/// has no owner and therefore no shard.
pub(super) fn registry_owner(url: &str) -> Option<String> {
    registry_path(url).map(|path| path.split('/').next().unwrap_or_default().to_string())
}

/// The key a mirror bucket stores `url` under, or `None` when the bucket does
/// not mirror `url`'s host at all.
///
/// - a PlatformIO registry download maps to everything after `/download/`,
///   e.g. `platformio/tool/framework-arduino-avr/5.4.0/…tar.gz`;
/// - a [`MIRRORED_VENDOR_HOSTS`] URL maps to `vendor/<host>/<path>`, its own
///   path untouched, so publishing a vendor file needs no second rule.
///
/// GitHub and any other host (including a `/download/` segment off the
/// registry) are not mirrored (FastLED/fbuild#1815).
pub(super) fn mirror_path(url: &str) -> Option<String> {
    if let Some(path) = registry_path(url) {
        return Some(path);
    }
    let (host, path) = host_and_path(url)?;
    MIRRORED_VENDOR_HOSTS
        .contains(&host)
        .then(|| format!("vendor/{host}/{path}"))
}

fn host_and_path(url: &str) -> Option<(&str, &str)> {
    let (_, after_scheme) = url.split_once("://")?;
    after_scheme.split_once('/')
}

/// The registry layout's key for `url`, or `None` off `dl.registry.platformio.org`.
fn registry_path(url: &str) -> Option<String> {
    let (host, path) = host_and_path(url)?;
    match host {
        REGISTRY_DOWNLOAD_HOST => path.strip_prefix("download/").map(str::to_string),
        _ => None,
    }
}

/// `url` first, then the same file on each mirror, in order. A mirror entry is
/// a base URL (the file name is appended) or a template substituting
/// `{filename}` or `{path}`; `{path}` is [`mirror_path`] and falls back to the
/// file name on hosts the bucket does not mirror.
pub(super) fn candidate_urls(url: &str, mirrors: &[String]) -> Vec<String> {
    let filename = url.rsplit('/').next().unwrap_or("download");
    let mirrored = mirror_path(url);
    let path = mirrored.as_deref().unwrap_or(filename);
    let mut urls = vec![url.to_string()];
    for mirror in mirrors {
        urls.push(
            if mirror.contains("{path}") || mirror.contains("{filename}") {
                // Both, so a template naming both never ships a literal
                // placeholder in the request.
                mirror
                    .replace("{path}", path)
                    .replace("{filename}", filename)
            } else {
                format!("{}/{}", mirror.trim_end_matches('/'), filename)
            },
        );
    }
    urls
}

/// The error to report when every candidate failed: the primary URL's own
/// failure, plus a note that mirrors were tried.
fn all_candidates_failed(primary: FbuildError, tried: &[String]) -> FbuildError {
    if tried.len() <= 1 {
        return primary;
    }
    FbuildError::PackageError(format!(
        "{primary}; also tried {} mirror(s): {}",
        tried.len() - 1,
        tried[1..].join(", ")
    ))
}

/// True when bytes served by mirror `url` may be used: they match the
/// manifest's SHA-256, or none is known.
fn accept_mirror_bytes(candidates: &Candidates, url: &str, bytes: &[u8]) -> bool {
    if let Some(expected) = &candidates.mirror_sha256 {
        if let Err(error) = check_mirror_digest(bytes, expected) {
            tracing::warn!("rejecting {url}: {error}");
            return false;
        }
    }
    tracing::warn!("served from mirror {url}");
    true
}

/// [`accept_mirror_bytes`] for a file downloaded into `dest_dir`. A rejected
/// file is deleted with its part file, so neither seeds the next
/// candidate's resume.
async fn accept_mirror_file(
    candidates: &Candidates,
    url: &str,
    dest_dir: &Path,
    filename: &str,
) -> bool {
    if candidates.mirror_sha256.is_none() {
        return accept_mirror_bytes(candidates, url, &[]);
    }
    let path = dest_dir.join(filename);
    let accepted = match tokio::fs::read(&path).await {
        Ok(bytes) => accept_mirror_bytes(candidates, url, &bytes),
        Err(error) => {
            tracing::warn!("rejecting {url}: cannot read {}: {error}", path.display());
            false
        }
    };
    if !accepted {
        let _ = tokio::fs::remove_file(&path).await;
        let _ = tokio::fs::remove_file(dest_dir.join(format!("{filename}.part"))).await;
    }
    accepted
}

/// Try each candidate URL in turn with the full retry policy; the first
/// success wins. A vendor outage that outlasts the primary's budget falls
/// through to the mirrors (FastLED/fbuild#1463).
pub(super) async fn get_from_candidates(
    client: &reqwest::Client,
    candidates: &Candidates,
    timing: RetryTiming,
) -> Result<Vec<u8>> {
    get_from_candidates_with_breaker(client, candidates, timing, circuit_breaker()).await
}

pub(super) async fn get_from_candidates_with_breaker(
    client: &reqwest::Client,
    candidates: &Candidates,
    timing: RetryTiming,
    breaker: &MirrorCircuitBreaker,
) -> Result<Vec<u8>> {
    let urls = &candidates.urls;
    let mut primary_error = None;
    for &index in &candidates.order {
        let url = &urls[index];
        if index != 0 && breaker.is_tripped(url) {
            tracing::debug!("skipping tripped mirror {url}");
            continue;
        }
        match get_with_retry_timed(client, url, timing).await {
            Ok(bytes) => {
                if index != 0 {
                    if !accept_mirror_bytes(candidates, url, &bytes) {
                        breaker.record_failure(url);
                        continue;
                    }
                    breaker.record_success(url);
                }
                return Ok(bytes);
            }
            Err(error) => {
                tracing::warn!("download from {url} failed: {error}");
                if index == 0 {
                    primary_error = Some(error);
                } else {
                    breaker.record_failure(url);
                }
            }
        }
    }
    Err(all_candidates_failed(
        primary_error.expect("the primary URL is always one of the candidates"),
        urls,
    ))
}

/// Streaming counterpart of [`get_from_candidates`].
pub(super) async fn download_from_candidates(
    client: &reqwest::Client,
    candidates: &Candidates,
    dest_dir: &Path,
    on_progress: &mut (dyn FnMut(&DownloadProgress) + Send),
    timing: RetryTiming,
) -> Result<()> {
    download_from_candidates_with_breaker(
        client,
        candidates,
        dest_dir,
        on_progress,
        timing,
        circuit_breaker(),
    )
    .await
}

pub(super) async fn download_from_candidates_with_breaker(
    client: &reqwest::Client,
    candidates: &Candidates,
    dest_dir: &Path,
    on_progress: &mut (dyn FnMut(&DownloadProgress) + Send),
    timing: RetryTiming,
    breaker: &MirrorCircuitBreaker,
) -> Result<()> {
    let urls = &candidates.urls;
    // Every candidate lands under the primary URL's file name.
    let filename = urls[0].rsplit('/').next().unwrap_or("download").to_string();
    let mut primary_error = None;
    for &index in &candidates.order {
        let url = &urls[index];
        if index != 0 && breaker.is_tripped(url) {
            tracing::debug!("skipping tripped mirror {url}");
            continue;
        }
        let _ = tokio::fs::remove_file(dest_dir.join(format!("{filename}.part"))).await;
        match download_file_with_progress_named(
            client,
            url,
            &filename,
            dest_dir,
            on_progress,
            timing,
        )
        .await
        {
            Ok(()) => {
                if index != 0 {
                    if !accept_mirror_file(candidates, url, dest_dir, &filename).await {
                        breaker.record_failure(url);
                        continue;
                    }
                    breaker.record_success(url);
                }
                return Ok(());
            }
            Err(error) => {
                let _ = tokio::fs::remove_file(dest_dir.join(format!("{filename}.part"))).await;
                tracing::warn!("download from {url} failed: {error}");
                if index == 0 {
                    primary_error = Some(error);
                } else {
                    breaker.record_failure(url);
                }
            }
        }
    }
    Err(all_candidates_failed(
        primary_error.expect("the primary URL is always one of the candidates"),
        urls,
    ))
}

/// Stream an integrity-pinned artifact (such as a per-chip slice) across an
/// ordered list of mirror URLs with retries, disk streaming, exact size +
/// SHA-256 verification, and per-host circuit-breaker failover
/// (FastLED/fbuild#2239).
pub(crate) async fn download_verified_candidates(
    urls: &[String],
    filename: &str,
    dest_dir: &Path,
    expected_size: u64,
    expected_sha256: &str,
) -> Result<NormalizedPath> {
    let client = super::http::client();
    let timing = RetryTiming::from_env();
    download_verified_candidates_with(
        client,
        urls,
        filename,
        dest_dir,
        expected_size,
        expected_sha256,
        timing,
        circuit_breaker(),
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn download_verified_candidates_with(
    client: &reqwest::Client,
    urls: &[String],
    filename: &str,
    dest_dir: &Path,
    expected_size: u64,
    expected_sha256: &str,
    timing: RetryTiming,
    breaker: &MirrorCircuitBreaker,
) -> Result<NormalizedPath> {
    if urls.is_empty() {
        return Err(FbuildError::PackageError(
            "no candidate URLs to download verified artifact".into(),
        ));
    }
    let target = NormalizedPath::new(dest_dir).join(filename);
    let part = dest_dir.join(format!("{filename}.part"));
    let mut last_error: Option<FbuildError> = None;

    for url in urls {
        if breaker.is_tripped(url) {
            tracing::debug!("skipping tripped mirror {url}");
            continue;
        }
        match try_verified_candidate(
            client,
            url,
            filename,
            dest_dir,
            target.as_path(),
            &part,
            expected_size,
            expected_sha256,
            timing,
        )
        .await
        {
            Ok(()) => {
                breaker.record_success(url);
                return Ok(target);
            }
            Err(error) => {
                let _ = tokio::fs::remove_file(target.as_path()).await;
                let _ = tokio::fs::remove_file(&part).await;
                tracing::warn!("mirror {url} failed verification/download: {error}");
                breaker.record_failure(url);
                last_error = Some(error);
            }
        }
    }
    Err(last_error.unwrap_or_else(|| {
        FbuildError::PackageError(format!(
            "all {} mirror candidate(s) skipped by circuit breaker: {}",
            urls.len(),
            urls.join(", ")
        ))
    }))
}

#[allow(clippy::too_many_arguments)]
async fn try_verified_candidate(
    client: &reqwest::Client,
    url: &str,
    filename: &str,
    dest_dir: &Path,
    target: &Path,
    part: &Path,
    expected_size: u64,
    expected_sha256: &str,
    timing: RetryTiming,
) -> Result<()> {
    let _ = tokio::fs::remove_file(part).await;
    let _ = tokio::fs::remove_file(target).await;
    let mut progress = |_p: &DownloadProgress| {};
    download_file_with_progress_named(client, url, filename, dest_dir, &mut progress, timing)
        .await?;
    verify_size_and_digest(target, url, expected_size, expected_sha256)
}

fn verify_size_and_digest(
    path: &Path,
    url: &str,
    expected_size: u64,
    expected_sha256: &str,
) -> Result<()> {
    let actual_size = std::fs::metadata(path)?.len();
    if actual_size != expected_size {
        return Err(FbuildError::PackageError(format!(
            "slice size mismatch for {url}: listed {expected_size} bytes, downloaded {actual_size}"
        )));
    }
    verify_checksum(path, expected_sha256)
}
