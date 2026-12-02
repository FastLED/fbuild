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
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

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
    loaded: Mutex<HashMap<String, Option<Arc<MirrorManifest>>>>,
    /// Owners already given a one-shot miss-triggered revalidation in this
    /// process, and the refreshed Index obtained if revalidation succeeded.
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
        self.serial
    }

    /// Validated `mirrors[]` declared on this Index, in published order.
    #[cfg(test)]
    pub(crate) fn mirrors(&self) -> &[MirrorBackend] {
        &self.mirrors
    }

    /// Active artifact mirror base URLs (trailing `/` stripped):
    /// `FBUILD_ARTIFACT_MIRRORS` when set, else this manifest's `mirrors[]`.
    pub(crate) fn effective_mirrors(&self) -> Vec<String> {
        if let Some(refreshed) = self
            .refreshed
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
        {
            return effective_mirrors_for(&refreshed.mirrors);
        }
        effective_mirrors_for(&self.mirrors)
    }

    /// The entry for `url`: from this document, else from `owner`'s shard,
    /// fetched (once per process) on first use. Tells an owner this document
    /// does not list apart from an owner whose shard it lists but could not load
    /// (FastLED/fbuild#1825 item 4): the second case means the bucket's bytes
    /// for the URL are unverified, which the caller may want to deprioritise.
    ///
    /// On a miss against a cached manifest older than `revalidate_min_age`,
    /// forces a one-shot synchronous conditional refetch per owner before
    /// concluding the artifact is absent (Decision 3, FastLED/fbuild#2239).
    pub(crate) async fn entry_lookup(&self, url: &str, owner: Option<&str>) -> EntryLookup {
        let refreshed = self
            .refreshed
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Some(refreshed) = refreshed {
            return refreshed.entry_lookup_direct(url, owner).await;
        }
        let initial = self.entry_lookup_direct(url, owner).await;
        if !matches!(initial, EntryLookup::NotListed) {
            return initial;
        }
        if let Some(refreshed) = self.revalidate_on_miss(owner).await {
            return refreshed.entry_lookup_direct(url, owner).await;
        }
        initial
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
        if is_fresh(cache_file.as_path(), source.revalidate_min_age) {
            return None;
        }
        let token = owner.unwrap_or("").to_string();
        {
            let mut seen = self
                .revalidated_owners
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if !seen.insert(token) {
                return None;
            }
        }
        let reloaded = load_with_options(
            &source.client,
            &source.bases,
            Some(cache_file.as_path()),
            Duration::ZERO,
            source.revalidate_min_age,
        )
        .await
        .map(Arc::new)?;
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
        self.shards.keys().any(|key| key.starts_with("@names-"))
    }

    /// `owner`'s shard (an Index key, see [`owner_key`]), telling an owner
    /// the Index does not list apart from a shard that could not be loaded.
    pub(crate) async fn owner_shard(&self, owner: &str) -> ShardLookup {
        if !self.shards.contains_key(owner) {
            return ShardLookup::NotListed;
        }
        self.shard(owner)
            .await
            .map_or(ShardLookup::Unavailable, ShardLookup::Loaded)
    }

    async fn shard(&self, owner: &str) -> Option<Arc<MirrorManifest>> {
        if let Some(hit) = self.loaded_shard(owner) {
            return hit;
        }
        let shard_ref = self.shards.get(owner)?;
        let source = self.source.as_ref()?;
        let shard = load_shard(source, owner, shard_ref).await.map(Arc::new);
        self.loaded
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(owner.to_string(), shard.clone());
        shard
    }

    fn loaded_shard(&self, owner: &str) -> Option<Option<Arc<MirrorManifest>>> {
        self.loaded
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(owner)
            .cloned()
    }

    pub(crate) fn base_url(&self) -> Option<&str> {
        self.resolved_base
            .as_deref()
            .or_else(|| self.source.as_ref()?.bases.first().map(String::as_str))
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
/// its root directory.
fn is_safe_relative_path(path: &str) -> bool {
    !path.is_empty()
        && !path.starts_with('/')
        && !path.contains(['\\', '?', '#', ':'])
        && !path.chars().any(|c| c.is_whitespace() || c.is_control())
        && path
            .split('/')
            .all(|seg| !seg.is_empty() && seg != "." && seg != "..")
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

/// Lowercased hostname of `rest` (the URL after `scheme://`), with port and
/// IPv6 brackets stripped.
fn host_of(rest: &str) -> String {
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host = if authority.starts_with('[') {
        authority.split(']').next().map(|h| &h[1..]).unwrap_or("")
    } else {
        authority.rsplit_once(':').map_or(authority, |(h, _)| h)
    };
    host.to_ascii_lowercase()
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

/// True when `base_url` is a valid `mirrors[]` / `FBUILD_ARTIFACT_MIRRORS`
/// entry: HTTPS (or loopback HTTP for tests), no query/fragment/credentials,
/// and host on the allowlist (Decision 5, FastLED/fbuild#2239).
pub(crate) fn is_allowed_mirror_base(base_url: &str) -> bool {
    let (rest, loopback) = if let Some(rest) = base_url.strip_prefix("https://") {
        (rest, false)
    } else if let Some(rest) = base_url.strip_prefix("http://").filter(|r| is_loopback(r)) {
        (rest, true)
    } else {
        return false;
    };
    if rest.contains(['?', '#', '@']) || rest.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return false;
    }
    let host = host_of(rest);
    if host.is_empty() {
        return false;
    }
    loopback || is_allowlisted_mirror_host(&host)
}

/// Parse `mirrors[]` from raw JSON entries. Unlike asset entries, one malformed
/// or disallowed mirror entry is dropped with a warning while the remaining
/// entries stay usable (Decision 5).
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
        let trimmed = base_url.trim_end_matches('/');
        if !is_allowed_mirror_base(trimmed) {
            tracing::warn!("dropping disallowed mirror base_url {base_url:?}");
            continue;
        }
        let id = obj
            .get("id")
            .and_then(serde_json::Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or(trimmed)
            .to_string();
        let weight = obj
            .get("weight")
            .and_then(serde_json::Value::as_u64)
            .and_then(|w| u32::try_from(w).ok())
            .unwrap_or(100);
        if out.iter().any(|m: &MirrorBackend| m.base_url == trimmed) {
            continue;
        }
        out.push(MirrorBackend {
            id,
            base_url: trimmed.to_string(),
            weight,
        });
    }
    out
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
        let trimmed = raw.trim_end_matches('/');
        if trimmed.is_empty() {
            continue;
        }
        if !is_allowed_mirror_base(trimmed) {
            tracing::warn!("ignoring disallowed {ARTIFACT_MIRRORS_ENV} entry {raw:?}");
            continue;
        }
        if !out.iter().any(|existing| existing == trimmed) {
            out.push(trimmed.to_string());
        }
    }
    out
}

/// Extract a provider-agnostic object key from a URL hosted on a known artifact
/// storage mirror (e.g. `https://fbuild.sfo3.digitaloceanspaces.com/<key>` or
/// `https://pub-....r2.dev/<key>`). Returns `None` for vendor origin URLs.
pub(crate) fn extract_bucket_key_from_url(url: &str) -> Option<String> {
    let rest = url.strip_prefix("https://")?;
    if rest.contains(['?', '#']) {
        return None;
    }
    let (authority, path) = rest.split_once('/')?;
    if path.is_empty() || authority.contains('@') {
        return None;
    }
    let host = host_of(rest);
    let is_bucket_host = host == "artifacts.fbuild.dev"
        || ALLOWED_MIRROR_HOST_SUFFIXES
            .iter()
            .any(|suffix| host.ends_with(suffix) && host.len() > suffix.len());
    is_bucket_host.then(|| path.trim_start_matches('/').to_string())
}

/// Expand `key` across `mirrors` ahead of `existing`, preserving order and
/// deduplicating identical URLs.
pub(crate) fn expand_mirror_urls(
    mirrors: &[String],
    key: &str,
    existing: &[String],
) -> Vec<String> {
    let clean_key = key.trim_start_matches('/');
    let mut out = Vec::with_capacity(mirrors.len() + existing.len());
    if !clean_key.is_empty() {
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
    let Some(rest) = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://").filter(|r| is_loopback(r)))
    else {
        return false;
    };
    let host = rest.split(['/', '?', '#']).next().unwrap_or("");
    !host.is_empty()
        && !host.contains('@')
        && !rest.chars().any(|c| c.is_whitespace() || c.is_control())
}

/// True when the authority of `rest` (a URL with its scheme removed) is a
/// loopback host.
fn is_loopback(rest: &str) -> bool {
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host = if authority.starts_with('[') {
        authority.split(']').next().map(|h| &h[1..]).unwrap_or("")
    } else {
        authority.rsplit_once(':').map_or(authority, |(h, _)| h)
    };
    matches!(host, "127.0.0.1" | "localhost" | "::1")
}

/// True when `url` points at the loopback host. Such downloads never consult
/// the manifest.
pub(super) fn is_loopback_url(url: &str) -> bool {
    url.split_once("://")
        .is_some_and(|(_, rest)| is_loopback(rest))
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

/// The process-wide manifest, loaded on first use.
pub(crate) async fn current() -> Option<Arc<MirrorManifest>> {
    // Unit tests must not reach the network; they drive [`load_with`].
    if cfg!(test) {
        return None;
    }
    static MANIFEST: tokio::sync::OnceCell<Option<Arc<MirrorManifest>>> =
        tokio::sync::OnceCell::const_new();
    MANIFEST
        .get_or_init(|| async {
            let sources = manifest_urls();
            if sources.is_empty() {
                return None;
            }
            let cache = cache_path(&fbuild_paths::get_cache_root(), &sources);
            let client = super::http::client_with_timeout(FETCH_TIMEOUT);
            load_with(&client, &sources, Some(cache.as_path()), manifest_ttl())
                .await
                .map(Arc::new)
        })
        .await
        .clone()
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
    let cached_manifest = cache.and_then(|c| read_cache_from(c, sources));
    let prev_meta = cache.map(read_meta).unwrap_or_default();
    let cached_serial = prev_meta
        .serial
        .or_else(|| cached_manifest.as_ref().and_then(MirrorManifest::serial));

    for source in sources {
        let cond_meta = cached_manifest.as_ref().map(|_| &prev_meta);
        match fetch_conditional(client, source, cond_meta, cached_serial).await {
            Ok(ConditionalFetch::Fresh {
                bytes,
                mut manifest,
                etag,
                last_modified,
            }) => {
                manifest.resolved_base = Some(source.clone());
                if let Some(cache) = cache {
                    write_cache(cache, &bytes);
                    write_cache(&cache.with_extension("source-url"), source.as_bytes());
                    write_meta(
                        cache,
                        &CacheMeta {
                            etag,
                            last_modified,
                            serial: manifest.serial,
                            source_url: Some(source.clone()),
                        },
                    );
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
                        if let Ok(bytes) = std::fs::read(cache) {
                            write_cache(cache, &bytes);
                        }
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
            }
            Err(error) => tracing::warn!("mirror manifest {source}: {error}"),
        }
    }
    cached_manifest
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
    if let (Some(prev), Some(next)) = (min_serial, manifest.serial) {
        if next < prev {
            return Err(format!("manifest serial rolled back from {prev} to {next}"));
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
/// torn document. Failure only costs the cache.
fn write_cache(path: &Path, bytes: &[u8]) {
    let Some(dir) = path.parent() else {
        return;
    };
    let result = std::fs::create_dir_all(dir).and_then(|()| {
        let mut temp = tempfile::NamedTempFile::new_in(dir)?;
        std::io::Write::write_all(&mut temp, bytes)?;
        temp.persist(path).map(drop).map_err(|e| e.error)
    });
    if let Err(error) = result {
        tracing::warn!(
            "could not cache mirror manifest at {}: {error}",
            path.display()
        );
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
