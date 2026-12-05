//! Manifest loading: the in-process TTL cache, the on-disk cache and the
//! conditional-GET fallback ladder (FastLED/fbuild#1810, #2241).

use super::*;

/// Manifest sources: `FBUILD_MIRROR_MANIFEST_URL` when set (empty disables),
/// otherwise fbuild's published locations.
pub(crate) fn manifest_urls() -> Vec<String> {
    match std::env::var(MANIFEST_URL_ENV) {
        Ok(value) => value
            .split(|c: char| c == ',' || c.is_whitespace())
            .filter(|u| !u.is_empty())
            .map(str::to_string)
            .collect(),
        Err(_) => DEFAULT_MANIFEST_URLS
            .iter()
            .map(|u| u.to_string())
            .collect(),
    }
}

/// Cache file for a given source list, so an overridden source never
/// shares (or poisons) the default source's cache.
pub(in crate::downloader) fn cache_path(cache_root: &Path, sources: &[String]) -> NormalizedPath {
    let digest = Sha256::digest(sources.join("\n").as_bytes());
    let key: String = digest[..8].iter().map(|b| format!("{b:02x}")).collect();
    NormalizedPath::new(cache_root)
        .join("mirror-manifest")
        // `v2`: the registry index format (#1829); an older cached document
        // has no `@names-` shards, so it must not be reused.
        .join(format!("manifest-v2-{key}.json"))
}

/// Effective manifest fresh TTL: `FBUILD_MIRROR_MANIFEST_TTL_SECS` when set
/// and valid, otherwise [`CACHE_TTL`].
pub(crate) fn manifest_ttl() -> Duration {
    std::env::var(MANIFEST_TTL_ENV)
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .map(Duration::from_secs)
        .unwrap_or(CACHE_TTL)
}

/// In-memory TTL-aware manifest cache for long-lived processes such as
/// `fbuild-daemon` (FastLED/fbuild#2241). Re-fetches when `ttl` elapses (or
/// after `negative_ttl` when the prior fetch returned `None`), serialized by
/// a single-flight mutex so concurrent requests do not stampede.
pub(crate) struct ProcessManifestCache {
    state: tokio::sync::RwLock<Option<CachedManifestEntry>>,
    refresh_lock: tokio::sync::Mutex<()>,
}

pub(super) struct CachedManifestEntry {
    manifest: Option<Arc<MirrorManifest>>,
    sources: Vec<String>,
    fetched_at: Instant,
}

impl ProcessManifestCache {
    pub(crate) fn new() -> Self {
        Self {
            state: tokio::sync::RwLock::new(None),
            refresh_lock: tokio::sync::Mutex::new(()),
        }
    }

    pub(crate) async fn get_or_refresh(
        &self,
        client: &reqwest::Client,
        sources: &[String],
        cache: Option<&Path>,
        ttl: Duration,
        negative_ttl: Duration,
    ) -> Option<Arc<MirrorManifest>> {
        if sources.is_empty() {
            return None;
        }
        if let Some(hit) = self.read_fresh(sources, ttl, negative_ttl).await {
            return hit;
        }
        let _guard = self.refresh_lock.lock().await;
        if let Some(hit) = self.read_fresh(sources, ttl, negative_ttl).await {
            return hit;
        }
        let loaded = load_with(client, sources, cache, ttl).await.map(Arc::new);
        let mut guard = self.state.write().await;
        *guard = Some(CachedManifestEntry {
            manifest: loaded.clone(),
            sources: sources.to_vec(),
            fetched_at: Instant::now(),
        });
        loaded
    }

    async fn read_fresh(
        &self,
        sources: &[String],
        ttl: Duration,
        negative_ttl: Duration,
    ) -> Option<Option<Arc<MirrorManifest>>> {
        let guard = self.state.read().await;
        let entry = guard.as_ref()?;
        if entry.sources != sources {
            return None;
        }
        let window = if entry.manifest.is_some() {
            ttl
        } else {
            negative_ttl.min(ttl)
        };
        if !window.is_zero() && entry.fetched_at.elapsed() < window {
            return Some(entry.manifest.clone());
        }
        None
    }
}

/// The process-wide manifest, refreshed automatically when `manifest_ttl()`
/// elapses so long-lived `fbuild-daemon` instances pick up live `mirrors[]`
/// backend switchovers without restart.
pub(crate) async fn current() -> Option<Arc<MirrorManifest>> {
    // Unit tests must not reach the network; they drive [`load_with`] or
    // [`ProcessManifestCache`].
    if cfg!(test) {
        return None;
    }
    static CACHE: OnceLock<ProcessManifestCache> = OnceLock::new();
    let sources = manifest_urls();
    if sources.is_empty() {
        return None;
    }
    let cache = cache_path(&fbuild_paths::get_cache_root(), &sources);
    let client = crate::http::client_with_timeout(FETCH_TIMEOUT);
    CACHE
        .get_or_init(ProcessManifestCache::new)
        .get_or_refresh(
            &client,
            &sources,
            Some(cache.as_path()),
            manifest_ttl(),
            NEGATIVE_CACHE_TTL,
        )
        .await
}

/// Walk the fallback ladder: fresh cache, each source (with conditional GET),
/// stale cache. The result can fetch its shards and revalidate once on miss.
pub(crate) async fn load_with(
    client: &reqwest::Client,
    sources: &[String],
    cache: Option<&Path>,
    ttl: Duration,
) -> Option<MirrorManifest> {
    load_with_options(client, sources, cache, ttl, MISS_REVALIDATE_MIN_AGE).await
}

pub(crate) async fn load_with_options(
    client: &reqwest::Client,
    sources: &[String],
    cache: Option<&Path>,
    ttl: Duration,
    revalidate_min_age: Duration,
) -> Option<MirrorManifest> {
    let source = ShardSource {
        client: client.clone(),
        bases: sources.to_vec(),
        cache_dir: cache.and_then(Path::parent).map(NormalizedPath::new),
        cache_file: cache.map(NormalizedPath::new),
        revalidate_min_age,
    };
    load_document(client, sources, cache, ttl)
        .await
        .map(|manifest| manifest.with_source(source))
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub(super) struct CacheMeta {
    #[serde(default)]
    etag: Option<String>,
    #[serde(default)]
    last_modified: Option<String>,
    #[serde(default)]
    serial: Option<u64>,
    #[serde(default)]
    source_url: Option<String>,
    /// SHA-256 of the cached body these validators describe (#2263). The
    /// validators are only replayed when the on-disk body still matches, so
    /// an interrupted body/meta write can never pair different revisions.
    #[serde(default)]
    body_sha256: Option<String>,
}

/// Highest serial known from the persisted state: the cached body's own
/// serial and the meta floor. `max`, not preference, so a stale meta left by
/// a failed write can never lower the rollback floor (#2263).
pub(super) fn serial_floor(body: Option<u64>, meta: Option<u64>) -> Option<u64> {
    body.max(meta)
}

/// Conditional validators for `source`, only when they were issued by that
/// source *and* describe the body currently on disk.
fn validators_for<'a>(
    meta: &'a CacheMeta,
    source: &str,
    cached_body_sha: Option<&str>,
) -> Option<&'a CacheMeta> {
    let same_source = meta.source_url.as_deref() == Some(source);
    let same_body = cached_body_sha.is_some() && meta.body_sha256.as_deref() == cached_body_sha;
    (same_source && same_body).then_some(meta)
}

pub(super) fn meta_path(cache: &Path) -> NormalizedPath {
    NormalizedPath::new(cache.with_extension("meta.json"))
}

pub(super) fn read_meta(cache: &Path) -> CacheMeta {
    std::fs::read(meta_path(cache))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

pub(super) fn write_meta(cache: &Path, meta: &CacheMeta) {
    if let Ok(bytes) = serde_json::to_vec(meta) {
        write_cache(meta_path(cache).as_path(), &bytes);
    }
}

pub(super) fn read_cache_from(cache: &Path, sources: &[String]) -> Option<MirrorManifest> {
    let mut manifest = read_cache(cache)?;
    let meta = read_meta(cache);
    manifest.resolved_base = meta
        .source_url
        .filter(|base| sources.contains(base))
        .or_else(|| {
            std::fs::read_to_string(cache.with_extension("source-url"))
                .ok()
                .filter(|base| sources.contains(base))
        });
    Some(manifest)
}

pub(super) enum ConditionalFetch {
    Fresh {
        bytes: Vec<u8>,
        manifest: Box<MirrorManifest>,
        etag: Option<String>,
        last_modified: Option<String>,
    },
    NotModified {
        etag: Option<String>,
        last_modified: Option<String>,
    },
}

pub(super) async fn load_document(
    client: &reqwest::Client,
    sources: &[String],
    cache: Option<&Path>,
    ttl: Duration,
) -> Option<MirrorManifest> {
    if let Some(cache) = cache {
        if !ttl.is_zero() && is_fresh(cache, ttl) {
            if let Some(manifest) = read_cache_from(cache, sources) {
                return Some(manifest);
            }
        }
    }
    if let Some(fresh) = load_document_network(client, sources, cache).await {
        return Some(fresh);
    }
    cache.and_then(|c| read_cache_from(c, sources))
}

/// Attempt conditional network fetch across `sources`, returning `Some` only
/// when a source responded with a valid `200 OK` or `304 Not Modified` (never
/// silently falling back to a stale cache without network confirmation).
pub(super) async fn load_document_network(
    client: &reqwest::Client,
    sources: &[String],
    cache: Option<&Path>,
) -> Option<MirrorManifest> {
    let cached_manifest = cache.and_then(|c| read_cache_from(c, sources));
    let prev_meta = cache.map(read_meta).unwrap_or_default();
    let cached_serial = serial_floor(
        cached_manifest.as_ref().and_then(MirrorManifest::serial),
        prev_meta.serial,
    );
    let cached_body_sha = cached_body_sha256(cache, cached_manifest.is_some());

    for source in sources {
        // Only send ETag / Last-Modified back to the same source URL that issued
        // them; cross-source validators can trigger false 304s on fallback mirrors.
        let cond_meta = validators_for(&prev_meta, source, cached_body_sha.as_deref());
        match fetch_conditional(client, source, cond_meta, cached_serial).await {
            Ok(ConditionalFetch::Fresh {
                bytes,
                mut manifest,
                etag,
                last_modified,
            }) => {
                manifest.resolved_base = Some(source.clone());
                let meta = CacheMeta {
                    etag,
                    last_modified,
                    serial: serial_floor(manifest.serial, cached_serial),
                    source_url: Some(source.clone()),
                    body_sha256: Some(sha256_hex(&bytes)),
                };
                persist_fresh(cache, source, &bytes, &meta);
                return Some(*manifest);
            }
            Ok(ConditionalFetch::NotModified {
                etag,
                last_modified,
            }) => {
                if let Some(mut manifest) = cached_manifest {
                    manifest.resolved_base = Some(source.clone());
                    let meta = CacheMeta {
                        etag: etag.or(prev_meta.etag),
                        last_modified: last_modified.or(prev_meta.last_modified),
                        serial: serial_floor(manifest.serial, cached_serial),
                        source_url: Some(source.clone()),
                        body_sha256: prev_meta.body_sha256.clone(),
                    };
                    refresh_not_modified(cache, &meta);
                    return Some(manifest);
                }
                tracing::warn!("mirror manifest {source}: HTTP 304 without a cached document");
            }
            Err(error) => tracing::warn!("mirror manifest {source}: {error}"),
        }
    }
    None
}

/// A `304` revalidated the cached body: bump its mtime and record validators.
fn refresh_not_modified(cache: Option<&Path>, meta: &CacheMeta) {
    if let Some(cache) = cache {
        touch_cache_mtime(cache);
        write_meta(cache, meta);
    }
}

/// Write a freshly fetched body, then the meta that describes it.
fn persist_fresh(cache: Option<&Path>, source: &str, bytes: &[u8], meta: &CacheMeta) {
    let Some(cache) = cache else {
        return;
    };
    if write_cache(cache, bytes) {
        write_cache(&cache.with_extension("source-url"), source.as_bytes());
        write_meta(cache, meta);
    }
}

/// SHA-256 of the cached body on disk, when a valid cached document exists.
fn cached_body_sha256(cache: Option<&Path>, has_manifest: bool) -> Option<String> {
    let cache = cache.filter(|_| has_manifest)?;
    std::fs::read(cache).ok().map(|bytes| sha256_hex(&bytes))
}

pub(super) fn touch_cache_mtime(path: &Path) {
    if let Ok(file) = std::fs::OpenOptions::new().write(true).open(path) {
        let _ = file.set_modified(SystemTime::now());
    }
}

pub(super) async fn fetch_conditional(
    client: &reqwest::Client,
    source: &str,
    prev_meta: Option<&CacheMeta>,
    min_serial: Option<u64>,
) -> Result<ConditionalFetch, String> {
    if !is_allowed_url(source) {
        return Err("not an https URL".to_string());
    }
    let mut request = client.get(source);
    if let Some(meta) = prev_meta {
        if let Some(etag) = &meta.etag {
            request = request.header(reqwest::header::IF_NONE_MATCH, etag);
        } else if let Some(lm) = &meta.last_modified {
            request = request.header(reqwest::header::IF_MODIFIED_SINCE, lm);
        }
    }
    let mut response = request.send().await.map_err(|e| e.to_string())?;
    let etag = header_string(response.headers(), reqwest::header::ETAG);
    let last_modified = header_string(response.headers(), reqwest::header::LAST_MODIFIED);
    if response.status() == reqwest::StatusCode::NOT_MODIFIED {
        // A 304 only revalidates the body our validators describe (#2263).
        if prev_meta.is_none() {
            return Err("HTTP 304 to an unconditional request".to_string());
        }
        return Ok(ConditionalFetch::NotModified {
            etag,
            last_modified,
        });
    }
    if !response.status().is_success() {
        return Err(format!("HTTP {}", response.status()));
    }
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|e| e.to_string())? {
        body.extend_from_slice(&chunk);
        if body.len() > MAX_MANIFEST_BYTES {
            return Err(format!("body exceeds {MAX_MANIFEST_BYTES} bytes"));
        }
    }
    let manifest = MirrorManifest::parse(&body)?;
    if let Some(prev) = min_serial {
        match manifest.serial {
            Some(next) if next < prev => {
                return Err(format!("manifest serial rolled back from {prev} to {next}"));
            }
            None => {
                return Err(format!("manifest omitted serial (cached serial is {prev})"));
            }
            Some(_) => {}
        }
    }
    Ok(ConditionalFetch::Fresh {
        bytes: body,
        manifest: Box::new(manifest),
        etag,
        last_modified,
    })
}

pub(super) fn header_string(
    headers: &reqwest::header::HeaderMap,
    name: reqwest::header::HeaderName,
) -> Option<String> {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// GET `url`, refusing bodies over `limit` bytes.
pub(super) async fn fetch_bytes(
    client: &reqwest::Client,
    url: &str,
    limit: usize,
) -> Result<Vec<u8>, String> {
    let mut response = client.get(url).send().await.map_err(|e| e.to_string())?;
    if !response.status().is_success() {
        return Err(format!("HTTP {}", response.status()));
    }
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|e| e.to_string())? {
        body.extend_from_slice(&chunk);
        if body.len() > limit {
            return Err(format!("body exceeds {limit} bytes"));
        }
    }
    Ok(body)
}

pub(super) fn is_fresh(path: &Path, ttl: Duration) -> bool {
    std::fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|modified| SystemTime::now().duration_since(modified).ok())
        .is_some_and(|age| age < ttl)
}

#[cfg(test)]
pub(crate) fn backdate_cache_for_test(path: &Path, age: Duration) {
    let target = SystemTime::now()
        .checked_sub(age)
        .unwrap_or(SystemTime::UNIX_EPOCH);
    if let Ok(file) = std::fs::OpenOptions::new().write(true).open(path) {
        let _ = file.set_modified(target);
    }
}

pub(super) fn read_cache(path: &Path) -> Option<MirrorManifest> {
    let bytes = std::fs::read(path).ok()?;
    match MirrorManifest::parse(&bytes) {
        Ok(manifest) => Some(manifest),
        Err(error) => {
            tracing::warn!(
                "ignoring cached mirror manifest {}: {error}",
                path.display()
            );
            None
        }
    }
}

/// Write through a sibling temp file so a concurrent reader never sees a
/// torn document. Returns `true` if the cache file was updated.
pub(super) fn write_cache(path: &Path, bytes: &[u8]) -> bool {
    let Some(dir) = path.parent() else {
        return false;
    };
    let result = std::fs::create_dir_all(dir).and_then(|()| {
        let mut temp = tempfile::NamedTempFile::new_in(dir)?;
        std::io::Write::write_all(&mut temp, bytes)?;
        temp.persist(path).map(drop).map_err(|e| e.error)
    });
    match result {
        Ok(()) => true,
        Err(error) => {
            tracing::warn!(
                "could not cache mirror manifest at {}: {error}",
                path.display()
            );
            false
        }
    }
}
