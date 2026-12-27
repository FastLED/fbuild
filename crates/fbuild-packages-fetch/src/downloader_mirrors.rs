//! Mirror fallback for downloads (FastLED/fbuild#1463): the primary URL gets
//! the full retry policy first, then each configured mirror in turn.
//! `FBUILD_DOWNLOAD_MIRROR_FIRST` flips that order for operators who trust
//! their mirror more than the vendor, keeping the primary as the last resort.

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use fbuild_core::path::NormalizedPath;
use fbuild_core::{FbuildError, Result};
use sha2::Digest;

use super::manifest::{
    self, ARTIFACT_MIRRORS_ENV, EntryLookup, MirrorEntry, artifact_mirrors_env_opt_out,
    encode_key_for_url, expand_mirror_urls, extract_bucket_key_with_mirrors, is_loopback_url,
    parse_artifact_mirrors_env,
};
use super::{
    DownloadProgress, RetryTiming, download_file_with_progress_named, get_with_retry_timed,
    hex_encode, host_cache, sha256_file_streaming_async, verify_checksum,
};

/// Env var that moves the configured mirrors ahead of the primary URL.
pub(crate) const MIRROR_FIRST_ENV: &str = "FBUILD_DOWNLOAD_MIRROR_FIRST";

/// Env var listing operator-configured mirrors.
pub(super) const MIRRORS_ENV: &str = "FBUILD_DOWNLOAD_MIRRORS";

/// Primary public artifact mirror (Cloudflare R2 `fbuild` bucket — free egress,
/// FastLED/fbuild#2239), served from its custom domain (FastLED/fbuild#2262).
/// Object keys are [`mirror_path`]s.
pub(super) const R2_MIRROR: &str = "https://fbuild.zachvorhies.com/{path}";

/// Secondary built-in artifact mirror (DigitalOcean Spaces `fbuild`, `sfo3`),
/// kept as failover behind R2 (FastLED/fbuild#1806, #2239).
pub(super) const DO_SPACES_MIRROR: &str = "https://fbuild.sfo3.digitaloceanspaces.com/{path}";

/// Primary built-in mirror template (alias for [`R2_MIRROR`]).
#[cfg(test)]
pub(super) const DEFAULT_MIRROR: &str = R2_MIRROR;

/// Ordered built-in mirrors used when `FBUILD_DOWNLOAD_MIRRORS` is unset and
/// no manifest `mirrors[]` entry overrides them.
pub(crate) const DEFAULT_MIRRORS: &[&str] = &[R2_MIRROR, DO_SPACES_MIRROR];

/// Consecutive host-level failures before a mirror host is tripped
/// (Decision 5, FastLED/fbuild#2239).
pub(crate) const CIRCUIT_BREAKER_THRESHOLD: u32 = 3;

/// Cooldown before a tripped mirror host gets a half-open probe request in a
/// long-lived process such as `fbuild-daemon` (Decision 5: 10 minutes).
pub(super) const CIRCUIT_BREAKER_COOLDOWN: Duration = Duration::from_secs(10 * 60);

#[derive(Debug, Default)]
struct HostBreakerState {
    failures: u32,
    tripped_until: Option<Instant>,
}

/// Stable partition: candidates for which `tripped` is false first, tripped
/// ones last, keeping the original order within each group. Tripped mirrors
/// stay as a last resort so a recovered host still in cooldown is probed once
/// the healthy candidates fail (#2263); when every candidate is tripped this
/// degenerates to probing all of them in order.
pub(crate) fn tripped_last<T>(items: Vec<T>, mut tripped: impl FnMut(&T) -> bool) -> Vec<T> {
    let (mut active, last): (Vec<T>, Vec<T>) = items.into_iter().partition(|item| !tripped(item));
    active.extend(last);
    active
}

/// Per-process mirror host circuit breaker with time-bounded cooldown and
/// half-open probing. Never skips primary/vendor URLs, and never trips on
/// per-object HTTP 404 or local disk I/O errors.
#[derive(Debug)]
pub(crate) struct MirrorCircuitBreaker {
    hosts: Mutex<HashMap<String, HostBreakerState>>,
    cooldown: Duration,
}

impl Default for MirrorCircuitBreaker {
    fn default() -> Self {
        Self::new()
    }
}

impl MirrorCircuitBreaker {
    pub(crate) fn new() -> Self {
        Self::with_cooldown(CIRCUIT_BREAKER_COOLDOWN)
    }

    pub(crate) fn with_cooldown(cooldown: Duration) -> Self {
        Self {
            hosts: Mutex::new(HashMap::new()),
            cooldown,
        }
    }

    pub(crate) fn is_tripped(&self, url: &str) -> bool {
        let Some(host) = mirror_host(url) else {
            return false;
        };
        let mut map = self.hosts.lock().unwrap_or_else(|e| e.into_inner());
        let Some(state) = map.get_mut(&host) else {
            return false;
        };
        let Some(until) = state.tripped_until else {
            return false;
        };
        if Instant::now() < until {
            return true;
        }
        // Cooldown expired: allow a half-open probe request. Keeping
        // `failures >= threshold` means a failed probe immediately re-trips.
        state.tripped_until = None;
        false
    }

    pub(crate) fn record_failure(&self, url: &str) {
        let Some(host) = mirror_host(url) else {
            return;
        };
        let mut map = self.hosts.lock().unwrap_or_else(|e| e.into_inner());
        let state = map.entry(host.clone()).or_default();
        state.failures = state.failures.saturating_add(1);
        if state.failures >= CIRCUIT_BREAKER_THRESHOLD {
            let was_tripped = state.tripped_until.is_some();
            state.tripped_until = Some(Instant::now() + self.cooldown);
            if !was_tripped {
                tracing::warn!(
                    "mirror host {host} failed {} consecutive times; skipping it for {}s",
                    state.failures,
                    self.cooldown.as_secs()
                );
            }
        }
    }

    /// Record a download error only when it reflects a host-level mirror
    /// failure (connect/TLS/timeout/5xx/corrupt bytes) rather than a missing
    /// object (HTTP 404) or local disk error.
    pub(crate) fn record_error(&self, url: &str, error: &FbuildError) {
        if is_host_failure(error) {
            self.record_failure(url);
        }
    }

    pub(crate) fn record_success(&self, url: &str) {
        let Some(host) = mirror_host(url) else {
            return;
        };
        self.hosts
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&host);
    }
}

/// True when `error` indicates a mirror host/service problem rather than a
/// single missing object (HTTP 404) or local filesystem error.
pub(crate) fn is_host_failure(error: &FbuildError) -> bool {
    if matches!(error, FbuildError::Io(_)) {
        return false;
    }
    let msg = error.to_string();
    let is_404 = msg.contains("HTTP 404");
    let is_local_disk = msg.contains("failed to write partial download")
        || msg.contains("failed to clear partial download")
        || msg.contains("failed to replace ")
        || msg.contains("failed to move completed download")
        || msg.contains("No space left on device")
        || msg.contains("disk full");
    !is_404 && !is_local_disk
}

pub(crate) fn circuit_breaker() -> &'static MirrorCircuitBreaker {
    static BREAKER: OnceLock<MirrorCircuitBreaker> = OnceLock::new();
    BREAKER.get_or_init(MirrorCircuitBreaker::new)
}

fn mirror_host(url: &str) -> Option<String> {
    let parsed = reqwest::Url::parse(url).ok()?;
    let host = parsed.host_str()?.to_ascii_lowercase();
    Some(match parsed.port() {
        Some(port) => format!("{host}:{port}"),
        None => host,
    })
}

/// Mirror bases from a `FBUILD_DOWNLOAD_MIRRORS` value (comma or whitespace
/// separated). Each entry is either a base URL, to which the file name is
/// appended, or a template containing `{filename}` or `{path}`.
fn parse_mirrors(value: &str) -> Vec<String> {
    let mut out = Vec::new();
    for raw in value.split(|c: char| c == ',' || c.is_whitespace()) {
        if !raw.is_empty() && !out.iter().any(|existing| existing == raw) {
            out.push(raw.to_string());
        }
    }
    out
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
    /// Only the generated candidate gets the cache's one-request budget.
    pub host_cache: Option<usize>,
}

impl Candidates {
    /// `urls` tried primary-first, or mirrors-first with the primary last.
    pub fn new(urls: Vec<String>, mirror_first: bool) -> Self {
        let order = attempt_order(urls.len(), mirror_first);
        Self {
            urls,
            order,
            mirror_sha256: None,
            host_cache: None,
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
    resolve_pinned_candidates(url, None).await
}

pub(super) async fn resolve_pinned_candidates(url: &str, expected: Option<&str>) -> Candidates {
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
    let mut candidates = match lookup {
        EntryLookup::Found(entry) if entry.yanked => {
            return Candidates::new(vec![url.into()], false);
        }
        EntryLookup::Found(entry) => {
            resolve_with_mirrors(url, Some(entry.as_ref()), &index_mirrors)
        }
        EntryLookup::NotListed => resolve_with_mirrors(url, None, &index_mirrors),
        EntryLookup::Unavailable => resolve_unverified_with(url, &index_mirrors),
    };
    host_cache::prepend(&mut candidates, expected);
    candidates
}

/// Operator mirror candidates for `url` in attempt order when
/// `FBUILD_DOWNLOAD_MIRRORS` is set (which also disables manifest lookup),
/// so callers that bypass [`resolve_candidates`] still honour it (#2263).
pub(crate) fn operator_candidate_urls(url: &str) -> Option<Vec<String>> {
    std::env::var(MIRRORS_ENV).ok()?;
    let candidates = resolve_with_mirrors(url, None, &[]);
    Some(
        candidates
            .order
            .iter()
            .map(|&i| candidates.urls[i].clone())
            .collect(),
    )
}

/// Built-in mirror templates, prefixed with any Index-declared `mirrors[]`.
/// Returns empty when `FBUILD_ARTIFACT_MIRRORS` is explicitly set to empty.
fn default_mirror_templates(index_mirrors: &[String]) -> Vec<String> {
    if index_mirrors.is_empty() && artifact_mirrors_env_opt_out() {
        return Vec::new();
    }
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
/// first and the configured/built-in buckets stay last resorts.
#[cfg(test)]
pub(super) fn resolve_unverified(url: &str) -> Candidates {
    resolve_unverified_with(url, &[])
}

pub(super) fn resolve_unverified_with(url: &str, index_mirrors: &[String]) -> Candidates {
    if std::env::var(MIRROR_FIRST_ENV).is_ok() {
        return resolve_with_mirrors(url, None, index_mirrors);
    }
    if mirror_path(url).is_none() {
        return Candidates::new(vec![url.to_string()], false);
    }
    Candidates::new(
        candidate_urls(url, &default_mirror_templates(index_mirrors)),
        false,
    )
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
#[cfg(test)]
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
pub(crate) fn canonical_url(url: &str) -> String {
    url.replace(' ', "%20")
}

fn from_manifest(url: &str, entry: &MirrorEntry, index_mirrors: &[String]) -> Candidates {
    if entry.yanked {
        return Candidates::new(vec![url.to_string()], false);
    }
    let canonical = canonical_url(url);
    let is_primary = |u: &String| *u == url || *u == canonical;
    // Prefer explicit raw `entry.key` (percent-encoded for HTTP), then the
    // exact wire-encoded bucket path already published in `entry.urls`
    // (preserving `%2520` vs `%20` across all 5,620+ real shards), falling back
    // to `mirror_path(&canonical)` only when neither is present.
    let bucket_key = entry
        .key
        .as_deref()
        .map(encode_key_for_url)
        .or_else(|| {
            entry
                .urls
                .iter()
                .find_map(|u| extract_bucket_key_with_mirrors(u, index_mirrors))
        })
        .or_else(|| mirror_path(&canonical));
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
        host_cache: None,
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
pub(crate) fn mirror_first_requested() -> bool {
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
        let candidate = if mirror.contains("{path}") || mirror.contains("{filename}") {
            // Both, so a template naming both never ships a literal
            // placeholder in the request.
            mirror
                .replace("{path}", path)
                .replace("{filename}", filename)
        } else {
            format!("{}/{}", mirror.trim_end_matches('/'), filename)
        };
        if !urls.contains(&candidate) {
            urls.push(candidate);
        }
    }
    urls
}

/// The error to report when every candidate failed: the primary URL's own
/// failure, plus a note naming only mirrors that were actually tried.
fn all_candidates_failed(primary: FbuildError, tried_mirrors: &[String]) -> FbuildError {
    if tried_mirrors.is_empty() {
        return primary;
    }
    FbuildError::PackageError(format!(
        "{primary}; also tried {} mirror(s): {}",
        tried_mirrors.len(),
        tried_mirrors.join(", ")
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

async fn verify_mirror_file_digest(path: &Path, expected: &str) -> std::result::Result<(), String> {
    let actual = sha256_file_streaming_async(path)
        .await
        .map_err(|error| format!("cannot read {}: {error}", path.display()))?;
    if actual == expected {
        Ok(())
    } else {
        Err(format!(
            "mirror bytes have sha256 {actual}, manifest expects {expected}"
        ))
    }
}

async fn cleanup_rejected_mirror_file(url: &str, reason: &str, dest_dir: &Path, filename: &str) {
    tracing::warn!("rejecting {url}: {reason}");
    let _ = tokio::fs::remove_file(dest_dir.join(filename)).await;
    let _ = tokio::fs::remove_file(dest_dir.join(format!("{filename}.part"))).await;
}

/// [`accept_mirror_bytes`] for a file downloaded into `dest_dir`, using
/// streaming SHA-256 so large archives are never buffered whole in RAM.
/// A rejected file is deleted with its part file, so neither seeds the next
/// candidate's resume.
async fn accept_mirror_file(
    candidates: &Candidates,
    url: &str,
    dest_dir: &Path,
    filename: &str,
) -> bool {
    let accepted = match &candidates.mirror_sha256 {
        None => Ok(()),
        Some(expected) => verify_mirror_file_digest(&dest_dir.join(filename), expected).await,
    };
    match accepted {
        Ok(()) => {
            tracing::warn!("served from mirror {url}");
            true
        }
        Err(reason) => {
            cleanup_rejected_mirror_file(url, &reason, dest_dir, filename).await;
            false
        }
    }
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
    let mut tried_mirrors = Vec::new();
    let order = tripped_last(candidates.order.clone(), |&index| {
        index != 0 && breaker.is_tripped(&urls[index])
    });
    for index in order {
        let url = &urls[index];
        if index != 0 {
            tried_mirrors.push(url.clone());
        }
        let result = if candidates.host_cache == Some(index) {
            host_cache::get_bytes(client, url, timing).await
        } else {
            get_with_retry_timed(client, url, timing).await
        };
        match result {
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
                    breaker.record_error(url, &error);
                }
            }
        }
    }
    Err(all_candidates_failed(
        primary_error.expect("the primary URL is always one of the candidates"),
        &tried_mirrors,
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
    let mut tried_mirrors = Vec::new();
    let order = tripped_last(candidates.order.clone(), |&index| {
        index != 0 && breaker.is_tripped(&urls[index])
    });
    for index in order {
        let url = &urls[index];
        if index != 0 {
            tried_mirrors.push(url.clone());
        }
        let _ = tokio::fs::remove_file(dest_dir.join(format!("{filename}.part"))).await;
        match download_file_with_progress_named(
            client,
            url,
            &filename,
            dest_dir,
            on_progress,
            host_cache::timing_for(candidates.host_cache == Some(index), timing, timing),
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
                    breaker.record_error(url, &error);
                }
            }
        }
    }
    Err(all_candidates_failed(
        primary_error.expect("the primary URL is always one of the candidates"),
        &tried_mirrors,
    ))
}

/// Stream an integrity-pinned artifact (such as a per-chip slice) across an
/// ordered list of mirror URLs with fast mirror failover, streaming size cap,
/// streaming SHA-256 verification, and per-host circuit-breaker failover
/// (FastLED/fbuild#2239, #2241).
pub(crate) async fn download_verified_candidates(
    urls: &[String],
    filename: &str,
    dest_dir: &Path,
    expected_size: u64,
    expected_sha256: &str,
) -> Result<NormalizedPath> {
    let mut noop = |_p: &DownloadProgress| {};
    download_verified_candidates_with_progress(
        urls,
        filename,
        dest_dir,
        expected_size,
        expected_sha256,
        &mut noop,
    )
    .await
}

/// Like [`download_verified_candidates`], forwarding download progress updates.
pub(crate) async fn download_verified_candidates_with_progress(
    urls: &[String],
    filename: &str,
    dest_dir: &Path,
    expected_size: u64,
    expected_sha256: &str,
    on_progress: &mut (dyn FnMut(&DownloadProgress) + Send),
) -> Result<NormalizedPath> {
    let client = super::http::client();
    let timing = RetryTiming::from_env();
    download_streaming_candidates_with(
        client,
        urls,
        StreamDownload {
            filename,
            dest_dir,
            expected_size: Some(expected_size),
            expected_sha256: Some(expected_sha256),
        },
        on_progress,
        timing,
        circuit_breaker(),
    )
    .await
}

/// Stream a whole-bundle artifact across pre-resolved mirror + vendor
/// candidates with optional SHA-256 verification and circuit-breaker failover
/// (never buffering the response in RAM or re-entering `resolve_candidates`).
pub(crate) async fn download_whole_streaming_candidates(
    urls: &[String],
    filename: &str,
    dest_dir: &Path,
    expected_sha256: Option<&str>,
) -> Result<NormalizedPath> {
    let client = super::http::client();
    let timing = RetryTiming::from_env();
    let mut noop = |_p: &DownloadProgress| {};
    download_streaming_candidates_with(
        client,
        urls,
        StreamDownload {
            filename,
            dest_dir,
            expected_size: None,
            expected_sha256,
        },
        &mut noop,
        timing,
        circuit_breaker(),
    )
    .await
}

#[cfg(test)]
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
    let mut noop = |_p: &DownloadProgress| {};
    download_streaming_candidates_with(
        client,
        urls,
        StreamDownload {
            filename,
            dest_dir,
            expected_size: Some(expected_size),
            expected_sha256: Some(expected_sha256),
        },
        &mut noop,
        timing,
        breaker,
    )
    .await
}

/// Destination and integrity requirements shared by every candidate.
pub(super) struct StreamDownload<'a> {
    pub filename: &'a str,
    pub dest_dir: &'a Path,
    pub expected_size: Option<u64>,
    pub expected_sha256: Option<&'a str>,
}

pub(super) async fn download_streaming_candidates_with(
    client: &reqwest::Client,
    urls: &[String],
    download: StreamDownload<'_>,
    on_progress: &mut (dyn FnMut(&DownloadProgress) + Send),
    timing: RetryTiming,
    breaker: &MirrorCircuitBreaker,
) -> Result<NormalizedPath> {
    if urls.is_empty() {
        return Err(FbuildError::PackageError(
            "no candidate URLs to download verified artifact".into(),
        ));
    }
    // Tripped mirrors are retried last rather than dropped; when all are
    // tripped every candidate is still probed in order.
    let (urls, has_cache) = host_cache::prepend_urls(urls, download.expected_sha256);
    let ranked = tripped_last(
        urls.iter()
            .enumerate()
            .map(|(i, u)| (u, has_cache && i == 0, breaker.is_tripped(u)))
            .collect(),
        |&(_, _, tripped)| tripped,
    );
    let active = ranked.iter().filter(|&&(_, _, tripped)| !tripped).count();
    let target = NormalizedPath::new(download.dest_dir).join(download.filename);
    let part = download
        .dest_dir
        .join(format!("{}.part", download.filename));
    let mut errors: Vec<String> = Vec::new();
    let total = ranked.len();

    for (idx, (url, is_cache, _)) in ranked.into_iter().enumerate() {
        let mut candidate_timing = if uses_fast_failover(idx, total, active) {
            timing.fast_failover()
        } else {
            timing
        };
        if let Some(size) = download.expected_size {
            candidate_timing = candidate_timing.with_max_bytes(size);
        }
        candidate_timing = host_cache::timing_for(is_cache, candidate_timing, timing);
        match try_streaming_candidate(
            client,
            url,
            &download,
            target.as_path(),
            &part,
            on_progress,
            candidate_timing,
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
                breaker.record_error(url, &error);
                errors.push(format!("{url}: {error}"));
            }
        }
    }
    Err(FbuildError::PackageError(format!(
        "all {} mirror candidate(s) failed: {}",
        errors.len(),
        errors.join("; ")
    )))
}

/// Whether candidate `idx` (of `total`, the first `active` untripped) gets
/// the one-attempt fast-failover budget. The last untripped candidate keeps
/// the full budget when only tripped last-resort candidates follow it, and
/// the final candidate always does (#2263).
pub(super) fn uses_fast_failover(idx: usize, total: usize, active: usize) -> bool {
    idx + 1 < total && idx + 1 != active
}

async fn try_streaming_candidate(
    client: &reqwest::Client,
    url: &str,
    download: &StreamDownload<'_>,
    target: &Path,
    part: &Path,
    on_progress: &mut (dyn FnMut(&DownloadProgress) + Send),
    timing: RetryTiming,
) -> Result<()> {
    let _ = tokio::fs::remove_file(part).await;
    let _ = tokio::fs::remove_file(target).await;
    download_file_with_progress_named(
        client,
        url,
        download.filename,
        download.dest_dir,
        on_progress,
        timing,
    )
    .await?;
    verify_optional_size_and_digest(
        target,
        url,
        download.expected_size,
        download.expected_sha256,
    )
}

fn verify_optional_size_and_digest(
    path: &Path,
    url: &str,
    expected_size: Option<u64>,
    expected_sha256: Option<&str>,
) -> Result<()> {
    if let Some(expected_size) = expected_size {
        let actual_size = std::fs::metadata(path)?.len();
        if actual_size != expected_size {
            return Err(FbuildError::PackageError(format!(
                "slice size mismatch for {url}: listed {expected_size} bytes, downloaded {actual_size}"
            )));
        }
    }
    if let Some(expected_sha256) = expected_sha256 {
        verify_checksum(path, expected_sha256)?;
    }
    Ok(())
}
