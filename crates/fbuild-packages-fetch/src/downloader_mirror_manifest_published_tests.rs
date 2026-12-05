//! Mirror-manifest tests against the published documents, shardless lookups
//! and #2239 backend-agnostic mirrors / freshness (split from
//! `downloader_mirror_manifest_tests.rs`).

use super::*;

// ------------------------------------------------------- published documents

fn site_mirror() -> fbuild_core::path::NormalizedPath {
    fbuild_core::path::NormalizedPath::new(env!("CARGO_MANIFEST_DIR")).join("../../site/mirror")
}

/// The committed index and shards (what Pages serves) pass this reader's
/// validation: every shard hashes to its descriptor, and every entry puts
/// the bucket first with a sha256.
#[tokio::test]
async fn committed_manifest_is_accepted_and_prefers_the_bucket() {
    let _guard = network_test_guard().await;
    let _m = ScopedEnv::unset(MIRRORS_ENV);
    let _f = ScopedEnv::unset(MIRROR_FIRST_ENV);
    let bytes = std::fs::read(site_mirror().join("manifest.json").as_path()).unwrap();
    let m = MirrorManifest::parse(&bytes).expect("site/mirror/manifest.json must validate");
    let doc: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    let tools = doc["tools"].as_object().expect("an Index");
    assert!(tools.contains_key("platformio"));
    let mut checked = 0;
    for owner in tools.keys() {
        let shard_ref = m.shard_ref(owner).unwrap();
        let shard_bytes = std::fs::read(site_mirror().join(&shard_ref.url).as_path()).unwrap();
        assert_eq!(sha_hex(&shard_bytes), shard_ref.sha256, "{owner}");
        assert_eq!(shard_bytes.len() as u64, shard_ref.size_bytes, "{owner}");
        let shard_doc: serde_json::Value = serde_json::from_slice(&shard_bytes).unwrap();
        let shard = MirrorManifest::parse(&shard_bytes).unwrap();
        for component in shard_doc["components"].as_array().unwrap() {
            let urls: Vec<&str> = component["asset"]["urls"]
                .as_array()
                .unwrap()
                .iter()
                .map(|u| u.as_str().unwrap())
                .collect();
            assert!(
                crate::downloader::manifest::extract_bucket_key_from_url(urls[0]).is_some(),
                "urls[0] must point at an allowlisted artifact bucket: {}",
                urls[0]
            );
            // Registry shards pair the bucket copy with the PlatformIO vendor
            // URL. The prebuilt ESP libs shard pairs it with the upstream
            // GitHub release instead, and carries additive per-chip slices.
            if urls
                .iter()
                .any(|u| u.contains("dl.registry.platformio.org"))
            {
                assert!(urls[1].starts_with("https://dl.registry.platformio.org/download/"));
            }
            let c = resolve_with(urls[1], shard.lookup(urls[1]));
            assert_eq!(c.urls[c.order[0]], urls[0]);
            assert!(c.mirror_sha256.is_some());
            checked += 1;
        }
    }
    assert!(checked > 1000, "only {checked} entries");
}

/// Live: the published index is reachable and its platformio shard verifies.
#[tokio::test]
#[ignore = "network: fetches https://fastled.github.io/fbuild/mirror/manifest.json"]
async fn published_manifest_resolves_live() {
    let vendor = "https://dl.registry.platformio.org/download/platformio/tool/framework-arduino-avr/5.4.0/framework-arduino-avr-5.4.0.tar.gz";
    for source in crate::downloader::manifest::manifest_urls() {
        let m = load_with(
            &test_client(),
            std::slice::from_ref(&source),
            None,
            CACHE_TTL,
        )
        .await
        .unwrap_or_else(|| panic!("{source} did not serve a valid manifest"));
        let entry = found(&m, vendor, Some("platformio")).await;
        assert!(
            crate::downloader::manifest::extract_bucket_key_from_url(&entry.urls[0]).is_some(),
            "urls[0] must point at an allowlisted artifact bucket: {}",
            entry.urls[0]
        );
        assert!(entry.sha256.is_some());
    }
}

// ------------------------------------------------- #1825 item 4: shardless

/// An owner the Index lists but whose shard cannot be loaded is told apart
/// from an owner it does not list at all, so the download path can prefer the
/// vendor over unverified bucket bytes (FastLED/fbuild#1825).
#[tokio::test]
async fn entry_lookup_tells_an_unavailable_shard_from_an_unlisted_owner() {
    let _guard = network_test_guard().await;
    let shard = doc(&component(
        &[BUCKET, VENDOR],
        &format!(r#","sha256":"{HELLO_SHA}""#),
    ));
    let (sources, _) = sharded("o", &shard, vec![http_ok(&shard)]).await;
    let m = load_with(&test_client(), &sources, None, CACHE_TTL)
        .await
        .unwrap();
    assert!(
        matches!(
            m.entry_lookup(VENDOR, Some("o")).await,
            EntryLookup::Found(_)
        ),
        "the shard lists the URL"
    );
    // Listed owner, URL absent from its shard; and owners the Index omits.
    assert!(matches!(
        m.entry_lookup(OTHER, Some("o")).await,
        EntryLookup::NotListed
    ));
    assert!(matches!(
        m.entry_lookup(VENDOR, Some("other")).await,
        EntryLookup::NotListed
    ));
    assert!(matches!(
        m.entry_lookup(VENDOR, None).await,
        EntryLookup::NotListed
    ));

    // A shard the Index lists but nobody serves is Unavailable, not NotListed.
    for served in [DOWN, http_ok("<html>")] {
        let (sources, _) = sharded("o", &shard, vec![served]).await;
        let m = load_with(&test_client(), &sources, None, CACHE_TTL)
            .await
            .unwrap();
        assert!(
            matches!(
                m.entry_lookup(VENDOR, Some("o")).await,
                EntryLookup::Unavailable
            ),
            "a served {served:?} shard must report the owner as unavailable"
        );
        assert!(!listed(&m, VENDOR, Some("o")).await);
    }
}

// ------------------------------------------------- #2239: backend-agnostic mirrors & freshness

#[test]
fn index_mirrors_allowlists_r2_and_drops_bad_entries_without_rejecting_manifest() {
    let raw = serde_json::json!({
        "kind": "Index",
        "schema_version": 1,
        "serial": 42,
        "mirrors": [
            {"id": "r2", "base_url": "https://pub-7c5c27ede6434441a4ba3cd065938e8c.r2.dev/", "weight": 100},
            {"id": "bad-scheme", "base_url": "http://evil.example", "weight": 90},
            {"id": "bad-host", "base_url": "https://evil.example", "weight": 80},
            {"id": "bad-query", "base_url": "https://pub-abc.r2.dev?x=1", "weight": 70},
            "not-an-object",
            {"id": "do-sfo3", "base_url": "https://fbuild.sfo3.digitaloceanspaces.com", "weight": 50},
            {"id": "drained", "base_url": "https://pub-drained.r2.dev", "weight": 0},
            {"id": "vanity", "base_url": "https://ARTIFACTS.FBUILD.DEV", "weight": 200}
        ],
        "tools": {}
    });
    let m = MirrorManifest::parse(&serde_json::to_vec(&raw).unwrap())
        .expect("bad mirror entries must be dropped, not reject the whole index");
    assert_eq!(m.serial(), Some(42));
    let bases: Vec<&str> = m.mirrors().iter().map(|b| b.base_url.as_str()).collect();
    let artifacts = format!(
        "https://{}",
        crate::downloader::manifest::fbuild_artifacts_host()
    );
    assert_eq!(
        bases,
        vec![
            artifacts.as_str(),
            "https://pub-7c5c27ede6434441a4ba3cd065938e8c.r2.dev",
            "https://fbuild.sfo3.digitaloceanspaces.com",
        ]
    );
}

#[tokio::test]
async fn artifact_mirrors_env_overrides_index_mirrors_and_filters_disallowed_hosts() {
    let _guard = network_test_guard().await;
    let raw = serde_json::json!({
        "kind": "Index",
        "schema_version": 1,
        "mirrors": [
            {"id": "do-sfo3", "base_url": "https://fbuild.sfo3.digitaloceanspaces.com", "weight": 50}
        ],
        "tools": {}
    });
    let m = MirrorManifest::parse(&serde_json::to_vec(&raw).unwrap()).unwrap();
    {
        let _unset = ScopedEnv::unset(crate::downloader::manifest::ARTIFACT_MIRRORS_ENV);
        assert_eq!(
            m.effective_mirrors(),
            vec!["https://fbuild.sfo3.digitaloceanspaces.com".to_string()]
        );
    }
    {
        let _set = ScopedEnv::set(
            crate::downloader::manifest::ARTIFACT_MIRRORS_ENV,
            "https://pub-override.r2.dev/, https://evil.example, https://f003.backblazeb2.com/file/fbuild",
        );
        assert_eq!(
            m.effective_mirrors(),
            vec![
                "https://pub-override.r2.dev".to_string(),
                "https://f003.backblazeb2.com/file/fbuild".to_string(),
            ]
        );
    }
    {
        let _empty = ScopedEnv::set(crate::downloader::manifest::ARTIFACT_MIRRORS_ENV, "");
        assert!(m.effective_mirrors().is_empty());
    }
}

#[tokio::test]
async fn conditional_get_sends_if_none_match_and_keeps_cache_on_304() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let _guard = network_test_guard().await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let body = serde_json::json!({
        "kind": "Index",
        "schema_version": 1,
        "serial": 3,
        "mirrors": [{"id": "r2", "base_url": "https://pub-abc.r2.dev", "weight": 100}],
        "tools": {}
    })
    .to_string();
    let body_clone = body.clone();
    let server = tokio::spawn(async move {
        // Request 1: 200 OK with ETag
        let (mut s1, _) = listener.accept().await.unwrap();
        let mut buf = [0u8; 2048];
        let _ = s1.read(&mut buf).await.unwrap();
        let resp1 = format!(
            "HTTP/1.1 200 OK\r\nETag: \"v3\"\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body_clone.len(),
            body_clone
        );
        s1.write_all(resp1.as_bytes()).await.unwrap();

        // Request 2: must carry If-None-Match: "v3", reply 304 Not Modified
        let (mut s2, _) = listener.accept().await.unwrap();
        let n = s2.read(&mut buf).await.unwrap();
        let req2 = String::from_utf8_lossy(&buf[..n]).into_owned();
        s2.write_all(b"HTTP/1.1 304 Not Modified\r\nETag: \"v3\"\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
        req2
    });

    let tmp = tempfile::tempdir().unwrap();
    let cache = tmp.path().join("manifest.json");
    let sources = vec![format!("http://{addr}/manifest.json")];
    let first = load_with(&test_client(), &sources, Some(&cache), CACHE_TTL)
        .await
        .expect("first fetch");
    assert_eq!(first.serial(), Some(3));

    // Expire cache so next load revalidates conditionally. Backdating lets
    // the mtime prove the 304 was accepted, not a stale-cache fallback.
    crate::downloader::manifest::backdate_cache_for_test(&cache, Duration::from_secs(3600));
    let backdated = std::fs::metadata(&cache).unwrap().modified().unwrap();
    let second = load_with(&test_client(), &sources, Some(&cache), Duration::ZERO)
        .await
        .expect("304 should retain cached manifest");
    assert_eq!(second.serial(), Some(3));
    let renewed = std::fs::metadata(&cache).unwrap().modified().unwrap();
    assert!(
        renewed > backdated,
        "the accepted 304 must renew the cache mtime"
    );
    let req2 = server.await.unwrap();
    assert!(
        req2.to_ascii_lowercase().contains("if-none-match: \"v3\""),
        "expected If-None-Match header, got:\n{req2}"
    );
}

#[tokio::test]
async fn serial_rollback_is_rejected_and_cached_manifest_retained() {
    let _guard = network_test_guard().await;
    let body_v5 = serde_json::json!({
        "kind": "Index",
        "schema_version": 1,
        "serial": 5,
        "tools": {}
    })
    .to_string();
    let body_v4 = serde_json::json!({
        "kind": "Index",
        "schema_version": 1,
        "serial": 4,
        "tools": {}
    })
    .to_string();
    let body_v6 = serde_json::json!({
        "kind": "Index",
        "schema_version": 1,
        "serial": 6,
        "tools": {}
    })
    .to_string();
    let (url, _) = server(vec![
        http_ok(&body_v5),
        http_ok(&body_v4),
        http_ok(&body_v6),
    ])
    .await;
    let tmp = tempfile::tempdir().unwrap();
    let cache = tmp.path().join("manifest.json");
    let sources = vec![url];

    let m5 = load_with(&test_client(), &sources, Some(&cache), CACHE_TTL)
        .await
        .unwrap();
    assert_eq!(m5.serial(), Some(5));

    // Lagging mirror serves serial 4 -> rejected, cached serial 5 retained.
    let kept = load_with(&test_client(), &sources, Some(&cache), Duration::ZERO)
        .await
        .unwrap();
    assert_eq!(kept.serial(), Some(5));

    // Newer serial 6 -> accepted.
    let m6 = load_with(&test_client(), &sources, Some(&cache), Duration::ZERO)
        .await
        .unwrap();
    assert_eq!(m6.serial(), Some(6));
}

#[tokio::test]
async fn miss_triggered_revalidation_refetches_stale_cached_manifest_once() {
    let _guard = network_test_guard().await;
    let old_doc = doc(&component(
        &[BUCKET, OTHER],
        &format!(r#","sha256":"{HELLO_SHA}""#),
    ));
    let new_doc = doc(&component(
        &[BUCKET, VENDOR],
        &format!(r#","sha256":"{HELLO_SHA}""#),
    ));
    let (url, hits) = server(vec![http_ok(&old_doc), http_ok(&new_doc)]).await;
    let tmp = tempfile::tempdir().unwrap();
    let cache = tmp.path().join("manifest.json");
    let sources = vec![url];

    let manifest = crate::downloader::manifest::load_with_options(
        &test_client(),
        &sources,
        Some(&cache),
        CACHE_TTL,
        Duration::from_secs(60),
    )
    .await
    .unwrap();
    assert_eq!(hits.load(Ordering::SeqCst), 1);

    // Backdate the cached file past the 60 s revalidation floor; looking up a
    // missing URL forces one conditional refetch and immediately resolves it.
    crate::downloader::manifest::backdate_cache_for_test(&cache, Duration::from_secs(120));
    assert!(matches!(
        manifest.entry_lookup(VENDOR, Some("o")).await,
        EntryLookup::Found(_)
    ));
    assert_eq!(hits.load(Ordering::SeqCst), 2);
}
