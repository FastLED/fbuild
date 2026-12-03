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

/// Exact hosts allowed as `mirrors[]` / `FBUILD_ARTIFACT_MIRRORS` origins.
const ALLOWED_MIRROR_EXACT_HOSTS: &[&str] = &[
    "artifacts.fbuild.dev",
    "fastled.github.io",
    "github.com",
    "objects.githubusercontent.com",
    "raw.githubusercontent.com",
];

/// Domain suffixes allowed as `mirrors[]` / `FBUILD_ARTIFACT_MIRRORS` origins
/// (must have a non-empty subdomain label before the leading dot).
const ALLOWED_MIRROR_HOST_SUFFIXES: &[&str] = &[
    ".r2.dev",
    ".r2.cloudflarestorage.com",
    ".digitaloceanspaces.com",
    ".backblazeb2.com",
    ".s3.amazonaws.com",
];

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

    async fn owner_shard_direct(&self, owner: &str) -> ShardLookup {
        if !self.shards.contains_key(owner) {
            return ShardLookup::NotListed;
        }
        self.shard(owner)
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

/// True when `host` (lowercased, brackets stripped) is a loopback host.
fn is_loopback_host(host: &str) -> bool {
    matches!(host, "127.0.0.1" | "localhost" | "::1" | "[::1]")
}

/// True when `host` is on the compiled-in mirror host allowlist (Decision 5).
fn is_allowlisted_mirror_host(host: &str) -> bool {
    if ALLOWED_MIRROR_EXACT_HOSTS.contains(&host) {
        return true;
    }
    ALLOWED_MIRROR_HOST_SUFFIXES
        .iter()
        .any(|suffix| host.ends_with(suffix) && host.len() > suffix.len())
}

/// Validate and canonicalize a `mirrors[]` / `FBUILD_ARTIFACT_MIRRORS` base URL
/// via `reqwest::Url` (WHATWG parser). Rejects backslashes (preventing
/// `https://attacker.example\.r2.dev` allowlist bypass), credentials, query,
/// fragment, whitespace/control chars, non-default ports on non-loopback hosts,
/// and `..` path segments. Returns the canonicalized URL with trailing `/`
/// stripped (scheme and host lowercased).
pub(crate) fn canonicalize_mirror_base(base_url: &str) -> Option<String> {
    if base_url.contains('\\')
        || base_url
            .chars()
            .any(|c| c.is_whitespace() || c.is_control())
    {
        return None;
    }
    let rest = base_url
        .strip_prefix("https://")
        .or_else(|| base_url.strip_prefix("http://"))?;
    if rest.is_empty() || rest.starts_with('/') {
        return None;
    }
    if let Some((_, raw_path)) = rest.split_once('/') {
        let trimmed_raw = raw_path.trim_end_matches('/');
        if !trimmed_raw.is_empty() && !is_safe_relative_path(trimmed_raw) {
            return None;
        }
    }
    let parsed = reqwest::Url::parse(base_url).ok()?;
    if !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return None;
    }
    let host = parsed.host_str()?.to_ascii_lowercase();
    let loopback = is_loopback_host(&host);
    match parsed.scheme() {
        "https" => {
            if !loopback {
                if !is_allowlisted_mirror_host(&host) {
                    return None;
                }
                if parsed.port().is_some_and(|p| p != 443) {
                    return None;
                }
            }
        }
        "http" if loopback => {}
        _ => return None,
    }
    let raw_path = parsed.path().trim_matches('/');
    if !raw_path.is_empty() && !is_safe_relative_path(raw_path) {
        return None;
    }
    Some(parsed.as_str().trim_end_matches('/').to_string())
}

/// Parse `mirrors[]` from raw JSON entries. Unlike asset entries, one malformed
/// or disallowed mirror entry is dropped with a warning while the remaining
/// entries stay usable (Decision 5). Entries with `weight == 0` are drained
/// (omitted), and remaining entries are stably sorted by descending `weight`.
pub(crate) fn parse_mirror_entries(raw: &[serde_json::Value]) -> Vec<MirrorBackend> {
    let mut out = Vec::new();
    for entry in raw {
        let Some(obj) = entry.as_object() else {
            tracing::warn!("dropping non-object mirrors[] entry");
            continue;
        };
        let Some(base_url) = obj.get("base_url").and_then(serde_json::Value::as_str) else {
            tracing::warn!("dropping mirrors[] entry without string base_url");
            continue;
        };
        let Some(canonical) = canonicalize_mirror_base(base_url) else {
            tracing::warn!("dropping disallowed mirror base_url {base_url:?}");
            continue;
        };
        let weight = obj
            .get("weight")
            .and_then(serde_json::Value::as_u64)
            .and_then(|w| u32::try_from(w).ok())
            .unwrap_or(100);
        if weight == 0 {
            continue;
        }
        let id = obj
            .get("id")
            .and_then(serde_json::Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or(&canonical)
            .to_string();
        if out.iter().any(|m: &MirrorBackend| m.base_url == canonical) {
            continue;
        }
        out.push(MirrorBackend {
            id,
            base_url: canonical,
            weight,
        });
    }
    out.sort_by_key(|b| std::cmp::Reverse(b.weight));
    out
}

/// True when `FBUILD_ARTIFACT_MIRRORS` is explicitly set to an empty/whitespace
/// value (opting out of Index-driven and default artifact mirror expansion).
pub(crate) fn artifact_mirrors_env_opt_out() -> bool {
    std::env::var(ARTIFACT_MIRRORS_ENV)
        .ok()
        .is_some_and(|v| parse_artifact_mirrors_env(&v).is_empty())
}

/// Effective artifact mirror base URLs: `FBUILD_ARTIFACT_MIRRORS` when set
/// (comma/whitespace separated, allowlist-filtered; empty disables), else the
/// Index's declared `mirrors[]`.
pub(crate) fn effective_mirrors_for(declared: &[MirrorBackend]) -> Vec<String> {
    if let Ok(override_val) = std::env::var(ARTIFACT_MIRRORS_ENV) {
        return parse_artifact_mirrors_env(&override_val);
    }
    declared.iter().map(|m| m.base_url.clone()).collect()
}

pub(crate) fn parse_artifact_mirrors_env(value: &str) -> Vec<String> {
    let mut out = Vec::new();
    for raw in value.split(|c: char| c == ',' || c.is_whitespace()) {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Some(canonical) = canonicalize_mirror_base(trimmed) else {
            tracing::warn!("ignoring disallowed {ARTIFACT_MIRRORS_ENV} entry {raw:?}");
            continue;
        };
        if !out.iter().any(|existing| existing == &canonical) {
            out.push(canonical);
        }
    }
    out
}

/// Percent-encode a raw S3/R2 object key into an HTTP URL path segment sequence,
/// matching Python's `urllib.parse.quote(key, safe="/-_.~")` (notably encoding
/// literal `%` to `%25` and spaces to `%20`).
pub(crate) fn encode_key_for_url(key: &str) -> String {
    let clean = key.trim_start_matches('/');
    clean
        .bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'/' | b'-' | b'_' | b'.' | b'~' => {
                char::from(b).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

/// Extract a provider-agnostic wire-encoded object key from a URL hosted on a
/// known artifact storage mirror (e.g. `https://fbuild.sfo3.digitaloceanspaces.com/<key>`,
/// `https://pub-....r2.dev/<key>`, or Backblaze B2 `https://f003.backblazeb2.com/file/<bucket>/<key>`).
/// Returns `None` for vendor origin URLs or unsafe paths.
pub(crate) fn extract_bucket_key_from_url(url: &str) -> Option<String> {
    extract_bucket_key_with_mirrors(url, &[])
}

/// Like [`extract_bucket_key_from_url`], also stripping any matching prefix from
/// `mirrors` first (handles path-style bucket URLs such as `/file/<bucket>/...`
/// or loopback test mirrors).
pub(crate) fn extract_bucket_key_with_mirrors(url: &str, mirrors: &[String]) -> Option<String> {
    if url.contains('\\') || url.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return None;
    }
    let rest = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))?;
    if rest.is_empty() || rest.starts_with('/') {
        return None;
    }
    let (_, raw_path) = rest.split_once('/')?;
    if raw_path.is_empty() || !is_safe_relative_path(raw_path) {
        return None;
    }
    let parsed = reqwest::Url::parse(url).ok()?;
    if !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return None;
    }
    let canonical_url = parsed.as_str();
    for base in mirrors {
        let prefix = format!("{}/", base.trim_end_matches('/'));
        if let Some(rest) = canonical_url.strip_prefix(&prefix) {
            let trimmed = rest.trim_start_matches('/');
            return is_safe_relative_path(trimmed).then(|| trimmed.to_string());
        }
    }
    if parsed.scheme() != "https" {
        return None;
    }
    let host = parsed.host_str()?.to_ascii_lowercase();
    let is_bucket_host = host == "artifacts.fbuild.dev"
        || ALLOWED_MIRROR_HOST_SUFFIXES
            .iter()
            .any(|suffix| host.ends_with(suffix) && host.len() > suffix.len());
    if !is_bucket_host {
        return None;
    }
    let mut path = parsed.path().trim_start_matches('/');
    if host.ends_with(".backblazeb2.com") {
        if let Some(after_file) = path.strip_prefix("file/") {
            if let Some((_, rest)) = after_file.split_once('/') {
                path = rest.trim_start_matches('/');
            }
        }
    }
    is_safe_relative_path(path).then(|| path.to_string())
}

/// Expand wire-encoded `key` across `mirrors` ahead of `existing`, preserving
/// order and deduplicating identical URLs.
pub(crate) fn expand_mirror_urls(
    mirrors: &[String],
    key: &str,
    existing: &[String],
) -> Vec<String> {
    let clean_key = key.trim_start_matches('/');
    let mut out = Vec::with_capacity(mirrors.len() + existing.len());
    if !clean_key.is_empty() && is_safe_relative_path(clean_key) {
        for base in mirrors {
            let url = format!("{}/{}", base.trim_end_matches('/'), clean_key);
            if !out.contains(&url) {
                out.push(url);
            }
        }
    }
    for url in existing {
        if !out.contains(url) {
            out.push(url.clone());
        }
    }
    out
}

/// Production URLs are HTTPS; plain HTTP is allowed only to the loopback
/// host so tests can serve a manifest locally.
pub(super) fn is_allowed_url(url: &str) -> bool {
    if url.contains('\\') || url.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return false;
    }
    let Some(rest) = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
    else {
        return false;
    };
    if rest.is_empty() || rest.starts_with('/') {
        return false;
    }
    let Ok(parsed) = reqwest::Url::parse(url) else {
        return false;
    };
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return false;
    }
    let Some(host) = parsed.host_str() else {
        return false;
    };
    match parsed.scheme() {
        "https" => true,
        "http" => is_loopback_host(&host.to_ascii_lowercase()),
        _ => false,
    }
}

/// True when `url` points at the loopback host. Such downloads never consult
/// the manifest.
pub(super) fn is_loopback_url(url: &str) -> bool {
    reqwest::Url::parse(url)
        .ok()
        .and_then(|u| {
            u.host_str()
                .map(|h| is_loopback_host(&h.to_ascii_lowercase()))
        })
        .unwrap_or(false)
}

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
pub(super) fn cache_path(cache_root: &Path, sources: &[String]) -> NormalizedPath {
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

struct CachedManifestEntry {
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
    let client = super::http::client_with_timeout(FETCH_TIMEOUT);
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
struct CacheMeta {
    #[serde(default)]
    etag: Option<String>,
    #[serde(default)]
    last_modified: Option<String>,
    #[serde(default)]
    serial: Option<u64>,
    #[serde(default)]
    source_url: Option<String>,
}

fn meta_path(cache: &Path) -> std::path::PathBuf {
    cache.with_extension("meta.json")
}

fn read_meta(cache: &Path) -> CacheMeta {
    std::fs::read(meta_path(cache))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

fn write_meta(cache: &Path, meta: &CacheMeta) {
    if let Ok(bytes) = serde_json::to_vec(meta) {
        write_cache(&meta_path(cache), &bytes);
    }
}

fn read_cache_from(cache: &Path, sources: &[String]) -> Option<MirrorManifest> {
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

enum ConditionalFetch {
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

async fn load_document(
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
async fn load_document_network(
    client: &reqwest::Client,
    sources: &[String],
    cache: Option<&Path>,
) -> Option<MirrorManifest> {
    let cached_manifest = cache.and_then(|c| read_cache_from(c, sources));
    let prev_meta = cache.map(read_meta).unwrap_or_default();
    let cached_serial = prev_meta
        .serial
        .or_else(|| cached_manifest.as_ref().and_then(MirrorManifest::serial));

    for source in sources {
        // Only send ETag / Last-Modified back to the same source URL that issued
        // them; cross-source validators can trigger false 304s on fallback mirrors.
        let cond_meta = cached_manifest
            .as_ref()
            .filter(|_| prev_meta.source_url.as_deref() == Some(source.as_str()))
            .map(|_| &prev_meta);
        match fetch_conditional(client, source, cond_meta, cached_serial).await {
            Ok(ConditionalFetch::Fresh {
                bytes,
                mut manifest,
                etag,
                last_modified,
            }) => {
                manifest.resolved_base = Some(source.clone());
                if let Some(cache) = cache {
                    if write_cache(cache, &bytes) {
                        write_cache(&cache.with_extension("source-url"), source.as_bytes());
                        write_meta(
                            cache,
                            &CacheMeta {
                                etag,
                                last_modified,
                                serial: manifest.serial.or(cached_serial),
                                source_url: Some(source.clone()),
                            },
                        );
                    }
                }
                return Some(*manifest);
            }
            Ok(ConditionalFetch::NotModified {
                etag,
                last_modified,
            }) => {
                if let Some(mut manifest) = cached_manifest {
                    manifest.resolved_base = Some(source.clone());
                    if let Some(cache) = cache {
                        touch_cache_mtime(cache);
                        write_meta(
                            cache,
                            &CacheMeta {
                                etag: etag.or(prev_meta.etag),
                                last_modified: last_modified.or(prev_meta.last_modified),
                                serial: manifest.serial.or(cached_serial),
                                source_url: Some(source.clone()),
                            },
                        );
                    }
                    return Some(manifest);
                }
                tracing::warn!("mirror manifest {source}: HTTP 304 without a cached document");
            }
            Err(error) => tracing::warn!("mirror manifest {source}: {error}"),
        }
    }
    None
}

fn touch_cache_mtime(path: &Path) {
    if let Ok(file) = std::fs::OpenOptions::new().write(true).open(path) {
        let _ = file.set_modified(SystemTime::now());
    }
}

async fn fetch_conditional(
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

fn header_string(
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
async fn fetch_bytes(client: &reqwest::Client, url: &str, limit: usize) -> Result<Vec<u8>, String> {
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

fn is_fresh(path: &Path, ttl: Duration) -> bool {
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

fn read_cache(path: &Path) -> Option<MirrorManifest> {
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
fn write_cache(path: &Path, bytes: &[u8]) -> bool {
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
