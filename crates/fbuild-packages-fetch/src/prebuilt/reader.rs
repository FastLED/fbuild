//! Catalog-specific reader, deliberately independent of the Release-only
//! mirror reader (#1882).
//!
//! Every shard read — a fresh cache hit, a network fetch, or the stale cache
//! used when no source answers — is validated by the descriptor the Index
//! published for that tool: exact `size_bytes` **and** SHA-256, then the
//! `Catalog` shape. A stale copy that no longer matches the current Index is
//! therefore a miss, never a silent substitute.
use super::{Asset, MissReason, Query, Resolution, sha256, valid_sha};
use fbuild_core::path::NormalizedPath;
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    path::Path,
    time::{Duration, SystemTime},
};

const LIMIT: usize = 8 * 1024 * 1024;
const DEFAULT_SOURCES: &[&str] = &[
    "https://fastled.github.io/fbuild/mirror/manifest.json",
    "https://raw.githubusercontent.com/FastLED/fbuild/main/site/mirror/manifest.json",
];

#[derive(Deserialize)]
struct Index {
    kind: String,
    schema_version: u32,
    #[serde(default)]
    serial: Option<u64>,
    #[serde(default)]
    mirrors: Vec<serde_json::Value>,
    tools: BTreeMap<String, Tool>,
}

#[derive(Default, Serialize, Deserialize)]
struct IndexMeta {
    #[serde(default)]
    etag: Option<String>,
    #[serde(default)]
    last_modified: Option<String>,
    #[serde(default)]
    serial: Option<u64>,
    #[serde(default)]
    source_url: Option<String>,
    /// SHA-256 of the Index body these validators describe (#2263).
    #[serde(default)]
    body_sha256: Option<String>,
}
#[derive(Deserialize)]
struct Tool {
    descriptor: Descriptor,
}
#[derive(Deserialize)]
struct Descriptor {
    url: String,
    sha256: String,
    size_bytes: u64,
}
#[derive(Deserialize)]
struct Catalog {
    kind: String,
    schema_version: u32,
    tool: String,
    channels: BTreeMap<String, String>,
    releases: Vec<Release>,
}
#[derive(Deserialize)]
struct Release {
    tool: String,
    version: String,
    #[serde(default)]
    min_client_version: u32,
    platforms: Vec<ReleasePlatform>,
}
#[derive(Deserialize)]
struct ReleasePlatform {
    platform: Platform,
    variant: Variant,
    asset: Asset,
}
#[derive(Deserialize)]
struct Platform {
    os: String,
    arch: String,
    abi: String,
}
#[derive(Deserialize)]
struct Variant {
    flavor: String,
}

pub struct Reader {
    cache: NormalizedPath,
    sources: Vec<String>,
    client: reqwest::Client,
}
impl Reader {
    pub fn new(root: &Path, sources: Vec<String>, client: reqwest::Client) -> Self {
        Self {
            cache: NormalizedPath::new(root).join("mirror-manifest"),
            sources,
            client,
        }
    }

    pub fn from_environment(root: &Path) -> Self {
        let sources = std::env::var("FBUILD_MIRROR_MANIFEST_URL").map_or_else(
            |_| DEFAULT_SOURCES.iter().map(|s| (*s).to_owned()).collect(),
            |v| {
                v.split(|c: char| c == ',' || c.is_whitespace())
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .collect()
            },
        );
        Self::new(
            root,
            sources,
            crate::http::client_with_timeout(Duration::from_secs(10)),
        )
    }

    fn index_cache(&self) -> NormalizedPath {
        self.cache.join(format!(
            "prebuilt-index-{}.json",
            &sha256(self.sources.join("\n").as_bytes())[..16]
        ))
    }

    pub(super) fn shard_cache(&self, tool: &str) -> NormalizedPath {
        self.cache.join(format!(
            "prebuilt-shard-{}.json",
            &sha256(format!("{}\n{tool}", self.sources.join("\n")).as_bytes())[..16]
        ))
    }

    pub async fn resolve(&self, query: &Query) -> Resolution {
        self.resolve_with_ttl(query, crate::downloader::manifest::manifest_ttl())
            .await
    }

    pub(super) async fn resolve_with_ttl(&self, query: &Query, ttl: Duration) -> Resolution {
        match self.resolve_inner(query, ttl).await {
            Some(asset) => Resolution::Hit(asset),
            None => Resolution::Miss(MissReason(
                "index unavailable, invalid shard, or no exact fingerprint match".into(),
            )),
        }
    }

    async fn resolve_inner(&self, query: &Query, ttl: Duration) -> Option<Asset> {
        if !valid_sha(&query.fp) || self.sources.is_empty() {
            return None;
        }
        let index_bytes = self.load_index(&self.index_cache(), ttl).await?;
        let index = parse_index(&index_bytes)?;
        let tool = format!("prebuilt-{}", query.framework);
        let descriptor = &index.tools.get(&tool)?.descriptor;
        if !valid_sha(&descriptor.sha256) || descriptor.size_bytes > LIMIT as u64 {
            return None;
        }
        let urls: Vec<_> = self
            .sources
            .iter()
            .filter_map(|s| {
                reqwest::Url::parse(s)
                    .ok()?
                    .join(&descriptor.url)
                    .ok()
                    .map(|u| u.to_string())
            })
            .collect();
        // The Catalog shard is content-addressed by `(size_bytes, sha256)`:
        // a cached copy matching the Index's descriptor needs no refetch.
        let bytes = self
            .load_verified_shard(&self.shard_cache(&tool), &urls, |b| {
                b.len() as u64 == descriptor.size_bytes
                    && sha256(b) == descriptor.sha256
                    && serde_json::from_slice::<Catalog>(b).is_ok()
            })
            .await?;
        let catalog: Catalog = serde_json::from_slice(&bytes).ok()?;
        if catalog.kind != "Catalog"
            || catalog.schema_version != 1
            || catalog.tool != tool
            || catalog.channels.get(&query.version)? != &query.version
        {
            return None;
        }
        let index_mirrors = crate::downloader::manifest::effective_mirrors_for(
            &crate::downloader::manifest::parse_mirror_entries(&index.mirrors),
        );
        let overrides = std::env::var("FBUILD_DOWNLOAD_MIRRORS").ok();
        let first = std::env::var("FBUILD_DOWNLOAD_MIRROR_FIRST")
            .map_or(true, |v| fbuild_core::env_flag::parse(&v) == Some(true));
        find_matching_asset(
            catalog,
            &tool,
            query,
            &index_mirrors,
            overrides.as_deref(),
            first,
        )
    }

    async fn load_index(&self, path: &Path, ttl: Duration) -> Option<Vec<u8>> {
        let cached = std::fs::read(path)
            .ok()
            .filter(|b| b.len() <= LIMIT && parse_index(b).is_some());
        if cached.is_some() && !ttl.is_zero() && fresh(path, ttl) {
            return cached;
        }
        let prev_meta = read_index_meta(path);
        // `max`, not preference: a stale sidecar must never lower the floor
        // below the cached body's own serial (#2263).
        let min_serial = prev_meta
            .serial
            .max(cached.as_deref().and_then(index_serial));
        let cached_sha = cached.as_deref().map(sha256);

        for url in &self.sources {
            // Validators are replayed only to the source that issued them and
            // only while they still describe the body on disk (#2263).
            let cond = (prev_meta.source_url.as_deref() == Some(url.as_str())
                && cached_sha.is_some()
                && prev_meta.body_sha256 == cached_sha)
                .then_some(&prev_meta);
            match self.fetch_index_conditional(url, cond, min_serial).await {
                IndexFetch::Fresh {
                    bytes,
                    serial,
                    etag,
                    last_modified,
                } => {
                    let meta = IndexMeta {
                        etag,
                        last_modified,
                        serial: serial.max(min_serial),
                        source_url: Some(url.clone()),
                        body_sha256: Some(sha256(&bytes)),
                    };
                    return Some(commit_index(path, bytes, &meta));
                }
                IndexFetch::NotModified { .. } if cond.is_none() => {}
                IndexFetch::NotModified {
                    etag,
                    last_modified,
                } => {
                    if let Some(bytes) = cached {
                        touch_mtime(path);
                        write_index_meta(
                            path,
                            &IndexMeta {
                                etag: etag.or(prev_meta.etag),
                                last_modified: last_modified.or(prev_meta.last_modified),
                                serial: min_serial,
                                source_url: Some(url.clone()),
                                body_sha256: prev_meta.body_sha256.clone(),
                            },
                        );
                        return Some(bytes);
                    }
                }
                IndexFetch::Failed => {}
            }
        }
        cached
    }

    async fn fetch_index_conditional(
        &self,
        url: &str,
        cond: Option<&IndexMeta>,
        min_serial: Option<u64>,
    ) -> IndexFetch {
        if !allowed_url(url) {
            return IndexFetch::Failed;
        }
        let mut req = self.client.get(url);
        if let Some(meta) = cond {
            if let Some(etag) = &meta.etag {
                req = req.header(reqwest::header::IF_NONE_MATCH, etag);
            } else if let Some(lm) = &meta.last_modified {
                req = req.header(reqwest::header::IF_MODIFIED_SINCE, lm);
            }
        }
        let Ok(mut resp) = req.send().await else {
            return IndexFetch::Failed;
        };
        let etag = header_str(resp.headers(), reqwest::header::ETAG);
        let last_modified = header_str(resp.headers(), reqwest::header::LAST_MODIFIED);
        if resp.status() == reqwest::StatusCode::NOT_MODIFIED {
            return IndexFetch::NotModified {
                etag,
                last_modified,
            };
        }
        if !resp.status().is_success() {
            return IndexFetch::Failed;
        }
        let mut bytes = Vec::new();
        while let Ok(Some(chunk)) = resp.chunk().await {
            if bytes
                .len()
                .checked_add(chunk.len())
                .is_none_or(|n| n > LIMIT)
            {
                return IndexFetch::Failed;
            }
            bytes.extend_from_slice(&chunk);
        }
        let Some(index) = parse_index(&bytes) else {
            return IndexFetch::Failed;
        };
        if let Some(prev) = min_serial {
            match index.serial {
                Some(next) if next < prev => return IndexFetch::Failed,
                None => return IndexFetch::Failed,
                Some(_) => {}
            }
        }
        IndexFetch::Fresh {
            bytes,
            serial: index.serial,
            etag,
            last_modified,
        }
    }

    async fn load_verified_shard(
        &self,
        path: &Path,
        urls: &[String],
        validate: impl Fn(&[u8]) -> bool,
    ) -> Option<Vec<u8>> {
        if let Some(cached) = std::fs::read(path)
            .ok()
            .filter(|b| b.len() <= LIMIT && validate(b))
        {
            return Some(cached);
        }
        for url in urls {
            if let Some(bytes) = self.fetch(url).await.filter(|b| validate(b)) {
                write_atomic(path, &bytes);
                return Some(bytes);
            }
        }
        None
    }

    async fn fetch(&self, url: &str) -> Option<Vec<u8>> {
        if !allowed_url(url) {
            return None;
        }
        let mut response = self
            .client
            .get(url)
            .send()
            .await
            .ok()?
            .error_for_status()
            .ok()?;
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await.ok()? {
            if bytes.len().checked_add(chunk.len())? > LIMIT {
                return None;
            }
            bytes.extend_from_slice(&chunk);
        }
        Some(bytes)
    }
}

enum IndexFetch {
    Fresh {
        bytes: Vec<u8>,
        serial: Option<u64>,
        etag: Option<String>,
        last_modified: Option<String>,
    },
    NotModified {
        etag: Option<String>,
        last_modified: Option<String>,
    },
    Failed,
}

fn find_matching_asset(
    catalog: Catalog,
    tool: &str,
    query: &Query,
    index_mirrors: &[String],
    overrides: Option<&str>,
    mirror_first: bool,
) -> Option<Asset> {
    for release in catalog.releases {
        if release.tool != tool
            || release.version != query.version
            || release.min_client_version > 1
        {
            continue;
        }
        for entry in release.platforms {
            if !platform_matches(&entry, query) {
                continue;
            }
            let mut asset = entry.asset;
            if overrides.is_none() && !index_mirrors.is_empty() {
                expand_prebuilt_asset_urls(&mut asset, index_mirrors);
            }
            asset.urls = super::operator_urls(&asset, query, overrides, mirror_first);
            return (!asset.urls.is_empty()).then_some(asset);
        }
    }
    None
}

fn platform_matches(entry: &ReleasePlatform, query: &Query) -> bool {
    entry.platform.os == "none"
        && entry.platform.arch == query.arch
        && entry.platform.abi == query.abi
        && entry.variant.flavor == format!("fp-{}", &query.fp[..16])
        && entry
            .asset
            .provides
            .contains(&format!("fbuild-fp:{}", query.fp))
        && valid_sha(&entry.asset.sha256)
        && entry.asset.size_bytes > 0
        && entry.asset.parts.is_empty()
        && !entry.asset.urls.is_empty()
        && entry.asset.urls.iter().all(|u| allowed_url(u))
}

fn expand_prebuilt_asset_urls(asset: &mut Asset, index_mirrors: &[String]) {
    let key = asset
        .urls
        .iter()
        .find_map(|u| {
            crate::downloader::manifest::extract_bucket_key_with_mirrors(u, index_mirrors)
        })
        .or_else(|| {
            asset.urls.iter().find_map(|u| {
                reqwest::Url::parse(u).ok().and_then(|p| {
                    let trimmed = p.path().trim_start_matches('/');
                    (trimmed.starts_with("v1/")
                        && crate::downloader::manifest::is_safe_relative_path(trimmed))
                    .then(|| trimmed.to_string())
                })
            })
        });
    if let Some(key) = key {
        asset.urls =
            crate::downloader::manifest::expand_mirror_urls(index_mirrors, &key, &asset.urls);
    }
}

fn header_str(
    headers: &reqwest::header::HeaderMap,
    name: reqwest::header::HeaderName,
) -> Option<String> {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn index_serial(bytes: &[u8]) -> Option<u64> {
    parse_index(bytes).and_then(|index| index.serial)
}

/// Publish a freshly fetched Index unless a concurrent refresh already
/// committed a newer serial; in that case return the newer document (#2263).
/// The check and the replace happen under one process-wide lock so two
/// refreshes that both started from the same floor cannot reorder.
fn commit_index(path: &Path, bytes: Vec<u8>, meta: &IndexMeta) -> Vec<u8> {
    static COMMIT: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _guard = COMMIT.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(current) = std::fs::read(path)
        .ok()
        .filter(|b| b.len() <= LIMIT && parse_index(b).is_some())
    {
        if index_serial(&current) > meta.serial.max(index_serial(&bytes)) {
            return current;
        }
    }
    if write_atomic(path, &bytes) {
        write_index_meta(path, meta);
    }
    bytes
}

fn read_index_meta(path: &Path) -> IndexMeta {
    std::fs::read(path.with_extension("meta.json"))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

fn write_index_meta(path: &Path, meta: &IndexMeta) {
    if let Ok(bytes) = serde_json::to_vec(meta) {
        write_atomic(&path.with_extension("meta.json"), &bytes);
    }
}

fn write_atomic(path: &Path, bytes: &[u8]) -> bool {
    let Some(parent) = path.parent() else {
        return false;
    };
    if std::fs::create_dir_all(parent).is_err() {
        return false;
    }
    let Ok(mut file) = tempfile::NamedTempFile::new_in(parent) else {
        return false;
    };
    use std::io::Write;
    file.write_all(bytes).is_ok() && file.persist(path).is_ok()
}

fn touch_mtime(path: &Path) {
    if let Ok(file) = std::fs::OpenOptions::new().write(true).open(path) {
        let _ = file.set_modified(SystemTime::now());
    }
}

fn parse_index(bytes: &[u8]) -> Option<Index> {
    let index: Index = serde_json::from_slice(bytes).ok()?;
    (index.kind == "Index" && index.schema_version == 1).then_some(index)
}

fn fresh(path: &Path, ttl: Duration) -> bool {
    std::fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| SystemTime::now().duration_since(t).ok())
        .is_some_and(|age| age < ttl)
}

pub(super) fn allowed_url(url: &str) -> bool {
    if url.contains('\\') || url.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return false;
    }
    reqwest::Url::parse(url).is_ok_and(|u| {
        u.username().is_empty()
            && u.password().is_none()
            && (u.scheme() == "https"
                || (u.scheme() == "http"
                    && matches!(u.host_str(), Some("127.0.0.1" | "localhost" | "[::1]"))))
    })
}

#[cfg(test)]
mod serial_tests {
    //! #2263: rollback floor, body-bound validators, and commit ordering.
    use super::*;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    fn index(serial: u64) -> Vec<u8> {
        serde_json::to_vec(&serde_json::json!({
            "kind": "Index", "schema_version": 1, "serial": serial, "tools": {}
        }))
        .unwrap()
    }

    #[tokio::test]
    async fn stale_sidecar_neither_lowers_floor_nor_replays_validators() {
        let saw_inm = Arc::new(AtomicUsize::new(0));
        let saw = saw_inm.clone();
        let app = axum::Router::new().fallback(move |headers: axum::http::HeaderMap| {
            let saw = saw.clone();
            async move {
                use axum::response::IntoResponse;
                if headers.contains_key(axum::http::header::IF_NONE_MATCH) {
                    saw.fetch_add(1, Ordering::SeqCst);
                    return axum::http::StatusCode::NOT_MODIFIED.into_response();
                }
                ([(axum::http::header::ETAG, "\"e5\"")], index(5)).into_response()
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/manifest.json", listener.local_addr().unwrap());
        let task = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let temp = tempfile::tempdir().unwrap();
        let reader = Reader::new(temp.path(), vec![url.clone()], reqwest::Client::new());
        let path = reader.index_cache();
        std::fs::create_dir_all(path.as_path().parent().unwrap()).unwrap();
        // Body 6 committed, sidecar still describes an older body at serial 5.
        std::fs::write(path.as_path(), index(6)).unwrap();
        write_index_meta(
            path.as_path(),
            &IndexMeta {
                etag: Some("\"e5\"".into()),
                serial: Some(5),
                source_url: Some(url),
                body_sha256: Some(sha256(&index(5))),
                ..IndexMeta::default()
            },
        );
        let got = reader
            .load_index(path.as_path(), Duration::ZERO)
            .await
            .unwrap();
        assert_eq!(index_serial(&got), Some(6), "serial 5 must not replace 6");
        assert_eq!(
            saw_inm.load(Ordering::SeqCst),
            0,
            "mismatched validators sent"
        );
        task.abort();
    }

    #[test]
    fn commit_keeps_a_newer_concurrently_accepted_index() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("index.json");
        let meta = |serial| IndexMeta {
            serial: Some(serial),
            ..IndexMeta::default()
        };
        assert_eq!(commit_index(&path, index(7), &meta(7)), index(7));
        // A slower refresh that started from floor 5 must not overwrite 7.
        assert_eq!(commit_index(&path, index(6), &meta(6)), index(7));
        assert_eq!(std::fs::read(&path).unwrap(), index(7));
        // A newer document still wins.
        assert_eq!(commit_index(&path, index(8), &meta(8)), index(8));
        assert_eq!(std::fs::read(&path).unwrap(), index(8));
    }
}
