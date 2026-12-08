//! Server-side download fallback settings (FastLED/fbuild#1810, #1815).
//!
//! fbuild publishes [manifest.json](https://github.com/zackees/manifest.json)
//! v1 documents on its GitHub Pages site. A `Release`'s
//! `components[].asset` lists the `urls[]` one artifact can be fetched from,
//! in the order fbuild should try them, plus an optional `sha256`. Changing
//! the documents changes every client's fallback order without an fbuild
//! release.
//!
//! The top document may instead be an `Index` mapping each registry owner to
//! a shard `Release` through a `{url, sha256, size_bytes}` descriptor, so the
//! checksums of every object in the bucket fit without one huge document. A
//! shard is fetched only when a download from its owner is resolved, must
//! hash to its descriptor, and is cached by owner; a stale cached shard is
//! used when no source serves the current one.
//!
//! The document is fetched at most once per process and cached under the
//! cache root. Fallback ladder: fresh cache, then each manifest URL, then the
//! stale cache, then nothing (the caller uses the built-in mirror from
//! FastLED/fbuild#1806). A document that fails validation is never used: one
//! bad entry rejects the whole document, so a half-trusted manifest cannot
//! steer some downloads.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};

use fbuild_core::path::NormalizedPath;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// Env var overriding where the manifest is fetched from (comma or
/// whitespace separated). Set but empty disables the manifest.
pub(super) const MANIFEST_URL_ENV: &str = "FBUILD_MIRROR_MANIFEST_URL";

/// Env var overriding the Index's `mirrors[]` list (comma or whitespace
/// separated `base_url` entries, allowlist-checked). Set but empty disables
/// Index-driven mirror expansion (FastLED/fbuild#2239, Decision 5).
pub(crate) const ARTIFACT_MIRRORS_ENV: &str = "FBUILD_ARTIFACT_MIRRORS";

/// Env var overriding the manifest fresh TTL in seconds (test/CI escape hatch;
/// Decision 3).
pub(super) const MANIFEST_TTL_ENV: &str = "FBUILD_MIRROR_MANIFEST_TTL_SECS";

/// Where fbuild's manifest is published: GitHub Pages first, the raw file on
/// `main` as the second source when Pages is down or mid-deploy.
const DEFAULT_MANIFEST_URLS: &[&str] = &[
    "https://fastled.github.io/fbuild/mirror/manifest.json",
    "https://raw.githubusercontent.com/FastLED/fbuild/main/site/mirror/manifest.json",
];

/// A cached copy younger than this is used without asking the server
/// (Decision 3: 5 minutes so backend switches and newly published slices land
/// promptly via cheap conditional GETs).
pub(crate) const CACHE_TTL: Duration = Duration::from_secs(5 * 60);

/// Minimum age of a cached manifest before a lookup miss forces a one-shot
/// synchronous conditional refetch (Decision 3).
const MISS_REVALIDATE_MIN_AGE: Duration = Duration::from_secs(60);

/// Short cooldown before retrying when an initial manifest load failed (`None`)
/// in a long-lived daemon process, so transient startup outages recover cleanly.
const NEGATIVE_CACHE_TTL: Duration = Duration::from_secs(30);

/// Bodies larger than this are rejected rather than parsed.
pub(super) const MAX_MANIFEST_BYTES: usize = 8 * 1024 * 1024;

/// Per-source fetch budget; the manifest must never stall a build.
const FETCH_TIMEOUT: Duration = Duration::from_secs(10);

/// The `kind`s and `schema_version` this reader understands.
const RELEASE_KIND: &str = "Release";
const INDEX_KIND: &str = "Index";
const EXPECTED_SCHEMA_VERSION: u32 = 1;

#[path = "downloader_mirror_urls.rs"]
mod urls;
pub(crate) use urls::*;

#[path = "downloader_mirror_manifest_cache.rs"]
mod cache;
pub(crate) use cache::*;

/// One artifact storage mirror declared on an `Index` document
/// (FastLED/fbuild#2239, Decision 5).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MirrorBackend {
    pub id: String,
    pub base_url: String,
    pub weight: u32,
}

#[derive(Deserialize)]
struct Document {
    kind: String,
    schema_version: u32,
    #[serde(default)]
    serial: Option<u64>,
    #[serde(default)]
    mirrors: Vec<serde_json::Value>,
    #[serde(default)]
    components: Vec<Component>,
    #[serde(default)]
    tools: HashMap<String, ToolDoc>,
}

#[derive(Deserialize)]
struct ToolDoc {
    descriptor: Option<DescriptorDoc>,
}

#[derive(Deserialize)]
struct DescriptorDoc {
    url: String,
    sha256: String,
    size_bytes: u64,
}

/// Where an owner's shard lives and what it must hash to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ShardRef {
    /// Absolute URL, or a path relative to the document that listed it.
    pub url: String,
    pub sha256: String,
    pub size_bytes: u64,
}

/// What a loaded manifest needs to fetch its shards (and revalidate on miss).
#[derive(Debug)]
struct ShardSource {
    client: reqwest::Client,
    /// The manifest sources; a relative shard URL is tried against each.
    bases: Vec<String>,
    cache_dir: Option<NormalizedPath>,
    /// Exact manifest cache file, when disk caching is enabled.
    cache_file: Option<NormalizedPath>,
    /// Minimum cached age before a miss triggers a one-shot refetch.
    revalidate_min_age: Duration,
}

#[derive(Deserialize)]
struct Component {
    #[serde(default)]
    id: Option<String>,
    asset: Option<AssetDoc>,
}

#[derive(Deserialize)]
struct AssetDoc {
    #[serde(default)]
    key: Option<String>,
    #[serde(default)]
    urls: Vec<String>,
    #[serde(default)]
    sha256: String,
    #[serde(default)]
    yanked: bool,
    #[serde(default)]
    provides: Vec<String>,
    #[serde(default)]
    slices: Option<HashMap<String, SliceEntry>>,
}

/// An integrity-pinned, self-contained chip archive. Unknown fields remain compatible.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub(crate) struct SliceEntry {
    #[serde(default)]
    pub key: Option<String>,
    pub url: String,
    pub sha256: String,
    pub size: u64,
    pub format: String,
}

/// One artifact's fallback settings.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct MirrorEntry {
    /// The component id; in fbuild's shards, `owner/type/name/version/file`.
    pub id: Option<String>,
    /// Optional provider-agnostic bucket object key (Decision 2/5).
    pub key: Option<String>,
    /// PlatformIO `system` values the archive serves; empty means any host.
    pub systems: Vec<String>,
    /// Every URL serving this artifact, in the order to try them.
    pub urls: Vec<String>,
    /// Lowercase hex SHA-256 the bytes must match, when published.
    pub sha256: Option<String>,
    /// The publisher withdrew this artifact's mirrors.
    pub yanked: bool,
    pub slices: Option<HashMap<String, SliceEntry>>,
}

/// A validated manifest, indexed by every URL it lists, plus the shards of
/// an `Index`.
#[derive(Debug, Default)]
pub(crate) struct MirrorManifest {
    by_url: HashMap<String, Arc<MirrorEntry>>,
    /// Every asset entry, in document order.
    entries: Vec<Arc<MirrorEntry>>,
    shards: HashMap<String, ShardRef>,
    /// Monotonic document serial, when published (Decision 3).
    serial: Option<u64>,
    /// Ordered artifact mirror backends declared by an Index (Decision 5).
    mirrors: Vec<MirrorBackend>,
    source: Option<ShardSource>,
    resolved_base: Option<String>,
    loaded: Mutex<HashMap<String, Arc<MirrorManifest>>>,
    /// Owners already given a one-shot miss-triggered revalidation in this
    /// manifest instance, serialized by `revalidate_lock` so concurrent misses
    /// await the in-flight refresh rather than returning `NotListed` early.
    revalidate_lock: tokio::sync::Mutex<()>,
    revalidated_owners: Mutex<HashSet<String>>,
    refreshed: Mutex<Option<Arc<MirrorManifest>>>,
}

impl MirrorManifest {
    /// Parse and validate a manifest body. Any invalid entry rejects the
    /// whole document.
    pub fn parse(bytes: &[u8]) -> Result<Self, String> {
        if bytes.len() > MAX_MANIFEST_BYTES {
            return Err(format!(
                "manifest is {} bytes, over the {MAX_MANIFEST_BYTES} byte limit",
                bytes.len()
            ));
        }
        let doc: Document =
            serde_json::from_slice(bytes).map_err(|e| format!("manifest is not valid: {e}"))?;
        if doc.kind != RELEASE_KIND && doc.kind != INDEX_KIND {
            return Err(format!(
                "manifest kind is {:?}, expected {RELEASE_KIND:?} or {INDEX_KIND:?}",
                doc.kind
            ));
        }
        if doc.schema_version != EXPECTED_SCHEMA_VERSION {
            return Err(format!(
                "manifest schema_version is {}, expected {EXPECTED_SCHEMA_VERSION}",
                doc.schema_version
            ));
        }
        let mirrors = parse_mirror_entries(&doc.mirrors);
        let serial = doc.serial;
        let shards = if doc.kind == INDEX_KIND {
            validate_shards(doc.tools)?
        } else {
            HashMap::new()
        };
        let mut by_url = HashMap::new();
        let mut entries = Vec::new();
        for (index, component) in doc.components.into_iter().enumerate() {
            let Some(asset) = component.asset else {
                continue;
            };
            let entry = Arc::new(
                validate_asset(component.id, asset)
                    .map_err(|e| format!("component {index}: {e}"))?,
            );
            entries.push(entry.clone());
            for url in &entry.urls {
                if by_url.insert(url.clone(), entry.clone()).is_some() {
                    return Err(format!("component {index}: {url} is listed twice"));
                }
            }
        }
        Ok(Self {
            by_url,
            entries,
            shards,
            serial,
            mirrors,
            ..Self::default()
        })
    }

    /// The entry listing `url` in this document itself, if any.
    #[cfg(test)]
    pub fn lookup(&self, url: &str) -> Option<&MirrorEntry> {
        self.by_url.get(url).map(Arc::as_ref)
    }

    /// The shard descriptor for `owner`, if this is an `Index` listing it.
    #[cfg(test)]
    pub fn shard_ref(&self, owner: &str) -> Option<&ShardRef> {
        self.shards.get(owner)
    }

    /// Monotonic document serial, when published (Decision 3).
    pub(crate) fn serial(&self) -> Option<u64> {
        if let Some(refreshed) = self.active_refreshed() {
            return refreshed.serial;
        }
        self.serial
    }

    /// Validated `mirrors[]` declared on this Index, ordered by priority.
    #[cfg(test)]
    pub(crate) fn mirrors(&self) -> &[MirrorBackend] {
        &self.mirrors
    }

    fn active_refreshed(&self) -> Option<Arc<MirrorManifest>> {
        self.refreshed
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Active artifact mirror base URLs (trailing `/` stripped):
    /// `FBUILD_ARTIFACT_MIRRORS` when set, else this manifest's `mirrors[]`.
    pub(crate) fn effective_mirrors(&self) -> Vec<String> {
        if let Some(refreshed) = self.active_refreshed() {
            return effective_mirrors_for(&refreshed.mirrors);
        }
        effective_mirrors_for(&self.mirrors)
    }

    /// The entry for `url`: from this document, else from `owner`'s shard,
    /// fetched on first use. Tells an owner this document does not list apart
    /// from an owner whose shard it lists but could not load
    /// (FastLED/fbuild#1825 item 4): the second case means the bucket's bytes
    /// for the URL are unverified, which the caller may want to deprioritise.
    ///
    /// On a miss against a cached manifest older than `revalidate_min_age`,
    /// forces a one-shot synchronous conditional refetch per owner before
    /// concluding the artifact is absent (Decision 3, FastLED/fbuild#2239).
    pub(crate) async fn entry_lookup(&self, url: &str, owner: Option<&str>) -> EntryLookup {
        let initial = match self.active_refreshed() {
            Some(refreshed) => refreshed.entry_lookup_direct(url, owner).await,
            None => self.entry_lookup_direct(url, owner).await,
        };
        if !matches!(initial, EntryLookup::NotListed) {
            return initial;
        }
        if let Some(refreshed) = self.revalidate_on_miss(owner).await {
            return refreshed.entry_lookup_direct(url, owner).await;
        }
        initial
    }

    /// Force a one-shot miss-triggered revalidation for a missing chip slice
    /// on an already-listed artifact (Decision 3, FastLED/fbuild#2241).
    pub(crate) async fn revalidate_slice_miss(
        &self,
        url: &str,
        owner: Option<&str>,
        chip: &str,
    ) -> Option<EntryLookup> {
        let token = format!("{}#{chip}", owner.unwrap_or(""));
        let refreshed = self.revalidate_on_miss(Some(&token)).await?;
        Some(refreshed.entry_lookup_direct(url, owner).await)
    }

    async fn entry_lookup_direct(&self, url: &str, owner: Option<&str>) -> EntryLookup {
        if let Some(entry) = self.by_url.get(url) {
            return EntryLookup::Found(entry.clone());
        }
        let Some(owner) = owner else {
            return EntryLookup::NotListed;
        };
        if !self.shards.contains_key(owner) {
            return EntryLookup::NotListed;
        }
        match self.shard(owner).await {
            Some(shard) => shard
                .by_url
                .get(url)
                .cloned()
                .map_or(EntryLookup::NotListed, EntryLookup::Found),
            None => EntryLookup::Unavailable,
        }
    }

    async fn revalidate_on_miss(&self, owner: Option<&str>) -> Option<Arc<MirrorManifest>> {
        let source = self.source.as_ref()?;
        let cache_file = source.cache_file.as_ref()?;
        let _guard = self.revalidate_lock.lock().await;
        let token = owner.unwrap_or("").to_string();
        if self
            .revalidated_owners
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(&token)
        {
            return self.active_refreshed();
        }
        if is_fresh(cache_file.as_path(), source.revalidate_min_age) {
            return self.active_refreshed();
        }
        self.revalidated_owners
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(token);
        let reloaded =
            load_document_network(&source.client, &source.bases, Some(cache_file.as_path()))
                .await
                .map(|manifest| {
                    Arc::new(manifest.with_source(ShardSource {
                        client: source.client.clone(),
                        bases: source.bases.clone(),
                        cache_dir: source.cache_dir.clone(),
                        cache_file: source.cache_file.clone(),
                        revalidate_min_age: source.revalidate_min_age,
                    }))
                })?;
        *self.refreshed.lock().unwrap_or_else(|e| e.into_inner()) = Some(reloaded.clone());
        Some(reloaded)
    }

    /// Every asset entry of this document.
    pub(crate) fn entries(&self) -> &[Arc<MirrorEntry>] {
        &self.entries
    }

    /// Whether this Index carries the `@names-` shards of the registry
    /// index format (#1829).
    pub(crate) fn lists_names(&self) -> bool {
        if let Some(refreshed) = self.active_refreshed() {
            return refreshed
                .shards
                .keys()
                .any(|key| key.starts_with("@names-"));
        }
        self.shards.keys().any(|key| key.starts_with("@names-"))
    }

    /// `owner`'s shard (an Index key, see [`owner_key`]), telling an owner
    /// the Index does not list apart from a shard that could not be loaded.
    /// Consults any refreshed Index and triggers one-shot miss revalidation
    /// when `owner` is absent from a stale cached Index.
    pub(crate) async fn owner_shard(&self, owner: &str) -> ShardLookup {
        let initial = match self.active_refreshed() {
            Some(refreshed) => refreshed.owner_shard_direct(owner).await,
            None => self.owner_shard_direct(owner).await,
        };
        if !matches!(initial, ShardLookup::NotListed) {
            return initial;
        }
        if let Some(refreshed) = self.revalidate_on_miss(Some(owner)).await {
            return refreshed.owner_shard_direct(owner).await;
        }
        initial
    }

    fn resolve_shard_key<'a>(&'a self, owner: &'a str) -> Option<&'a str> {
        if self.shards.contains_key(owner) {
            return Some(owner);
        }
        self.shards
            .keys()
            .filter(|key| key.eq_ignore_ascii_case(owner))
            .map(String::as_str)
            .min()
    }

    async fn owner_shard_direct(&self, owner: &str) -> ShardLookup {
        let Some(key) = self.resolve_shard_key(owner) else {
            return ShardLookup::NotListed;
        };
        self.shard(key)
            .await
            .map_or(ShardLookup::Unavailable, ShardLookup::Loaded)
    }

    async fn shard(&self, owner: &str) -> Option<Arc<MirrorManifest>> {
        if let Some(hit) = self.loaded_shard(owner) {
            return Some(hit);
        }
        let shard_ref = self.shards.get(owner)?;
        let source = self.source.as_ref()?;
        let shard = load_shard(source, owner, shard_ref).await.map(Arc::new)?;
        self.loaded
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(owner.to_string(), shard.clone());
        Some(shard)
    }

    fn loaded_shard(&self, owner: &str) -> Option<Arc<MirrorManifest>> {
        self.loaded
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(owner)
            .cloned()
    }

    #[cfg(test)]
    pub(crate) fn base_url(&self) -> Option<&str> {
        self.resolved_base
            .as_deref()
            .or_else(|| self.source.as_ref()?.bases.first().map(String::as_str))
    }

    /// Base URL of the active (possibly revalidated) manifest.
    pub(crate) fn active_base_url(&self) -> Option<String> {
        if let Some(refreshed) = self.active_refreshed() {
            return refreshed.active_base_url_direct();
        }
        self.active_base_url_direct()
    }

    fn active_base_url_direct(&self) -> Option<String> {
        self.resolved_base
            .clone()
            .or_else(|| self.source.as_ref()?.bases.first().cloned())
    }

    fn with_source(mut self, source: ShardSource) -> Self {
        self.source = Some(source);
        self
    }
}

/// Outcome of [`MirrorManifest::entry_lookup`] (FastLED/fbuild#1825).
pub(crate) enum EntryLookup {
    /// An entry listing the URL, from the document itself or its owner's shard.
    Found(Arc<MirrorEntry>),
    /// Neither the document nor a loaded shard lists the URL.
    NotListed,
    /// The Index lists the owner's shard but it could not be loaded, so no
    /// entry can be derived and nothing verifies bytes served for this URL.
    Unavailable,
}

/// Outcome of [`MirrorManifest::owner_shard`].
pub(crate) enum ShardLookup {
    NotListed,
    Unavailable,
    Loaded(Arc<MirrorManifest>),
}

/// Index key of the names shard listing the owners of packages called
/// `name`: `@names-` plus the first hex digit of the SHA-256 of the
/// ASCII-lowercased name, as `names_bucket` in `ci/gen_mirror_manifest.py`.
pub(crate) fn names_key(name: &str) -> String {
    let digest = sha256_hex(name.to_ascii_lowercase().as_bytes());
    format!("@names-{}", &digest[..1])
}

/// Index keys that may hold the names shard for `name`: the plain spelling,
/// and the percent-encoded spelling an index generated from the mirror bucket
/// carries whenever the registry download path encodes the name
/// (`ESP32 HUB75 LED MATRIX PANEL DMA Display` -> `ESP32%20HUB75...`). Bucket
/// keys are the registry's own paths, so `names_bucket` in
/// `ci/gen_mirror_manifest.py` hashes the encoded spelling while a `lib_deps`
/// spec carries the display name (#2019). Trying both spellings resolves
/// either generation of the index.
pub(crate) fn names_keys(name: &str) -> Vec<String> {
    let encoded = encode_component(name);
    let mut keys = vec![names_key(name)];
    if encoded != name {
        keys.push(names_key(&encoded));
    }
    keys
}

/// Percent-encode one path segment the way `urllib.parse.quote(text,
/// safe="%")` in `ci/gen_mirror_manifest.py` does: unreserved bytes and `%`
/// survive, every other byte becomes `%XX` with upper-case hex digits.
pub(crate) fn encode_component(text: &str) -> String {
    text.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'_' | b'.' | b'-' | b'~' | b'%' => {
                char::from(b).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

/// Percent-decode one component id segment. Bytes that are not a valid escape
/// are kept, and the result is lossily decoded as UTF-8, so an id that carries
/// no escape round-trips unchanged.
pub(crate) fn decode_component(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match (bytes[index], bytes.get(index + 1), bytes.get(index + 2)) {
            (b'%', Some(high), Some(low)) => match (hex_value(*high), hex_value(*low)) {
                (Some(high), Some(low)) => {
                    out.push(high * 16 + low);
                    index += 3;
                }
                _ => {
                    out.push(bytes[index]);
                    index += 1;
                }
            },
            (byte, _, _) => {
                out.push(byte);
                index += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// The Index key for a registry owner: escaped like `urllib.parse.quote(owner,
/// safe="%")` in `ci/gen_mirror_manifest.py`, so `@` can never be an owner.
pub(crate) fn owner_key(owner: &str) -> String {
    owner
        .bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'_' | b'.' | b'-' | b'~' | b'%' => {
                char::from(b).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

fn is_sha256_hex(hex: &str) -> bool {
    hex.len() == 64 && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// A shard URL is an allowed absolute URL or a plain relative path that
/// cannot climb out of the directory the manifest was served from.
fn is_allowed_shard_url(url: &str) -> bool {
    if url.contains("://") {
        return is_allowed_url(url);
    }
    !url.is_empty()
        && !url.starts_with('/')
        && !url.contains(['\\', '?', '#', ':'])
        && !url.chars().any(|c| c.is_whitespace() || c.is_control())
        && url
            .split('/')
            .all(|seg| !seg.is_empty() && seg != "." && seg != "..")
}

fn validate_shards(tools: HashMap<String, ToolDoc>) -> Result<HashMap<String, ShardRef>, String> {
    let mut shards = HashMap::new();
    for (owner, tool) in tools {
        let Some(descriptor) = tool.descriptor else {
            return Err(format!("index entry {owner:?} has no descriptor"));
        };
        if owner.is_empty() || owner.contains('/') {
            return Err(format!("index entry {owner:?} is not an owner name"));
        }
        if !is_allowed_shard_url(&descriptor.url) {
            return Err(format!("shard url {:?} is not allowed", descriptor.url));
        }
        if !is_sha256_hex(&descriptor.sha256) {
            return Err(format!(
                "shard {owner:?} sha256 is not 64 lowercase hex digits"
            ));
        }
        if descriptor.size_bytes > MAX_MANIFEST_BYTES as u64 {
            return Err(format!(
                "shard {owner:?} exceeds {MAX_MANIFEST_BYTES} bytes"
            ));
        }
        shards.insert(
            owner,
            ShardRef {
                url: descriptor.url,
                sha256: descriptor.sha256,
                size_bytes: descriptor.size_bytes,
            },
        );
    }
    Ok(shards)
}

/// `rel` resolved against the directory of `base` (a manifest source URL).
fn resolve_shard_url(base: &str, rel: &str) -> String {
    if rel.contains("://") {
        return rel.to_string();
    }
    match base.rfind('/') {
        Some(slash) => format!("{}{rel}", &base[..=slash]),
        None => rel.to_string(),
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Parse shard bytes; a shard must be a flat `Release`.
fn parse_shard(bytes: &[u8]) -> Result<MirrorManifest, String> {
    let shard = MirrorManifest::parse(bytes)?;
    if !shard.shards.is_empty() {
        return Err("a shard may not be an Index".to_string());
    }
    Ok(shard)
}

/// Fetch and verify `owner`'s shard: verified cache, each source, then the
/// stale cache.
async fn load_shard(
    source: &ShardSource,
    owner: &str,
    shard_ref: &ShardRef,
) -> Option<MirrorManifest> {
    let cache = source.cache_dir.as_ref().map(|dir| {
        dir.join("shards").join(format!(
            "shard-{}.json",
            &sha256_hex(owner.as_bytes())[..16]
        ))
    });
    let cached = cache.as_ref().and_then(|c| std::fs::read(c.as_path()).ok());
    if let Some(shard) = cached.as_deref().and_then(|b| verified_shard(b, shard_ref)) {
        return Some(shard);
    }
    for base in &source.bases {
        let url = resolve_shard_url(base, &shard_ref.url);
        match fetch_shard(&source.client, &url, shard_ref).await {
            Ok((bytes, shard)) => {
                if let Some(cache) = &cache {
                    write_cache(cache.as_path(), &bytes);
                }
                return Some(shard);
            }
            Err(error) => tracing::warn!("mirror shard {url}: {error}"),
        }
    }
    let shard = cached.and_then(|bytes| parse_shard(&bytes).ok());
    report_shard_outcome(owner, shard.as_ref());
    shard
}

/// A stale-but-verified shard is still usable; having none means the owner's
/// objects cannot be verified from the mirror right now, which the download
/// path deprioritises (FastLED/fbuild#1825).
fn report_shard_outcome(owner: &str, shard: Option<&MirrorManifest>) {
    match shard {
        Some(_) => tracing::warn!("using a stale cached mirror shard for {owner}"),
        None => tracing::warn!(
            "mirror shard for {owner} is unavailable; bytes for its objects are unverified"
        ),
    }
}

/// `bytes` parsed as a shard, if they hash to `shard_ref`.
fn verified_shard(bytes: &[u8], shard_ref: &ShardRef) -> Option<MirrorManifest> {
    (sha256_hex(bytes) == shard_ref.sha256)
        .then(|| parse_shard(bytes).ok())
        .flatten()
}

/// Fetch one candidate shard URL and verify it against `shard_ref`.
async fn fetch_shard(
    client: &reqwest::Client,
    url: &str,
    shard_ref: &ShardRef,
) -> Result<(Vec<u8>, MirrorManifest), String> {
    if !is_allowed_url(url) {
        return Err("not an https URL".to_string());
    }
    let limit = usize::try_from(shard_ref.size_bytes).unwrap_or(MAX_MANIFEST_BYTES);
    let bytes = fetch_bytes(client, url, limit).await?;
    if sha256_hex(&bytes) != shard_ref.sha256 {
        return Err("sha256 does not match the index".to_string());
    }
    let shard = parse_shard(&bytes)?;
    Ok((bytes, shard))
}

/// A plain relative object key or relative URL path that cannot climb out of
/// its root directory. Allows benign consecutive dots inside filenames (e.g.
/// `foo..bar.tar.zst`) while rejecting `.` / `..` segments in raw or
/// percent-encoded form (`%2e%2e`, `%2f`, `%5c`).
pub(crate) fn is_safe_relative_path(path: &str) -> bool {
    if path.is_empty()
        || path.starts_with('/')
        || path.contains(['\\', '?', '#', ':'])
        || path.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return false;
    }
    path.split('/').all(is_safe_path_segment)
}

fn is_safe_path_segment(seg: &str) -> bool {
    if seg.is_empty() || seg == "." || seg == ".." {
        return false;
    }
    let decoded = decode_component(seg);
    decoded != "."
        && decoded != ".."
        && !decoded.contains(['/', '\\'])
        && !decoded.chars().any(|c| c.is_control())
}

fn validate_asset(id: Option<String>, asset: AssetDoc) -> Result<MirrorEntry, String> {
    if asset.urls.is_empty() {
        return Err("asset has no urls".to_string());
    }
    for (i, url) in asset.urls.iter().enumerate() {
        if !is_allowed_url(url) {
            return Err(format!("{url:?} is not an https URL"));
        }
        if asset.urls[..i].contains(url) {
            return Err(format!("{url} is listed twice"));
        }
    }
    if let Some(key) = &asset.key {
        if !is_safe_relative_path(key) {
            return Err(format!("invalid asset key {key:?}"));
        }
    }
    let sha256 = match asset.sha256.as_str() {
        "" => None,
        hex if is_sha256_hex(hex) => Some(hex.to_string()),
        other => return Err(format!("sha256 {other:?} is not 64 lowercase hex digits")),
    };
    if let Some(bad) = asset
        .provides
        .iter()
        .find(|s| s.is_empty() || s.chars().any(|c| c.is_whitespace() || c.is_control()))
    {
        return Err(format!("provides entry {bad:?} is not a system name"));
    }
    if let Some(slices) = &asset.slices {
        validate_slices(slices)?;
    }
    Ok(MirrorEntry {
        id,
        key: asset.key,
        systems: asset.provides,
        urls: asset.urls,
        sha256,
        yanked: asset.yanked,
        slices: asset.slices,
    })
}

fn validate_slices(slices: &HashMap<String, SliceEntry>) -> Result<(), String> {
    for (chip, slice) in slices {
        let url_ok = is_allowed_url(&slice.url) || is_safe_relative_path(&slice.url);
        let key_ok = slice.key.as_deref().is_none_or(is_safe_relative_path);
        if !chip.starts_with("esp32")
            || !chip.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
            || !is_sha256_hex(&slice.sha256)
            || slice.format != "tar.zst"
            || !url_ok
            || !key_ok
        {
            return Err(format!("invalid slice {chip:?}"));
        }
    }
    Ok(())
}

#[cfg(test)]
mod slice_base_tests {
    use super::*;

    #[tokio::test]
    async fn cached_manifest_keeps_successful_pages_base() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = tmp.path().join("manifest.json");
        let sources = vec![
            "https://bucket.example/manifest.json".to_string(),
            "https://example.github.io/fbuild/mirror/manifest.json".to_string(),
        ];
        std::fs::write(
            &cache,
            br#"{"kind":"Release","schema_version":1,"components":[]}"#,
        )
        .unwrap();
        std::fs::write(cache.with_extension("source-url"), &sources[1]).unwrap();
        let manifest = load_with(&reqwest::Client::new(), &sources, Some(&cache), CACHE_TTL)
            .await
            .unwrap();
        assert_eq!(manifest.base_url(), Some(sources[1].as_str()));
    }
}
