//! #2241 adversarial audit regression tests for the `mirrors[]` backend
//! switch (split from `backend_switch_tests.rs`).

use super::*;

// ---------------------------------------------------------------------------
// #2241 adversarial audit regression tests
// ---------------------------------------------------------------------------

#[test]
fn mirror_base_rejects_backslash_bypass_bad_ports_and_traversal() {
    use crate::downloader::manifest::{
        canonicalize_mirror_base, extract_bucket_key_from_url, fbuild_artifacts_host,
        is_safe_relative_path,
    };
    let artifacts = format!("https://{}", fbuild_artifacts_host());

    for bad in [
        "https://attacker.example\\.r2.dev".to_string(),
        format!("{artifacts}:bogus"),
        format!("{artifacts}:8443"),
        "https:///no-host".to_string(),
        "https://user@pub-abc.r2.dev".to_string(),
        "https://pub-abc.r2.dev/../../escape".to_string(),
        "https://pub-abc.r2.dev/%2e%2e/escape".to_string(),
    ] {
        assert_eq!(
            canonicalize_mirror_base(&bad),
            None,
            "{bad:?} must be rejected"
        );
    }
    assert_eq!(
        canonicalize_mirror_base("https://ARTIFACTS.FBUILD.DEV/"),
        Some(artifacts.clone())
    );
    assert_eq!(
        extract_bucket_key_from_url("https://f003.backblazeb2.com/file/fbuild/v1/a/b.tar.zst"),
        Some("v1/a/b.tar.zst".to_string())
    );
    assert_eq!(
        extract_bucket_key_from_url(&format!("{artifacts}///")),
        None
    );
    assert_eq!(
        extract_bucket_key_from_url(&format!("{artifacts}/../../secret")),
        None
    );
    assert!(is_safe_relative_path("v1/foo..bar.tar.zst"));
    assert!(!is_safe_relative_path("v1/%2e%2e/secret"));
    assert!(!is_safe_relative_path("v1/a%2fb"));
}

#[tokio::test]
async fn percent25_and_percent20_real_shards_preserve_exact_wire_encoding_on_r2() {
    let _guard = network_test_guard().await;
    let _m = ScopedEnv::unset(MIRRORS_ENV);
    let _a = ScopedEnv::unset(ARTIFACT_MIRRORS_ENV);
    let _f = ScopedEnv::unset(MIRROR_FIRST_ENV);

    let r2 = "https://pub-7c5c27ede6434441a4ba3cd065938e8c.r2.dev";
    let mirrors = vec![r2.to_string()];

    // Case 1: real `%2520` shard (S3 object key contains literal `%20`).
    let gpstar_vendor = "https://dl.registry.platformio.org/download/gpstartechnologies/library/GPStar%20Audio%20Serial/1.0.0/GPStarAudioSerial-1.0.0.tar.gz";
    let gpstar_spaces = "https://fbuild.sfo3.digitaloceanspaces.com/gpstartechnologies/library/GPStar%2520Audio%2520Serial/1.0.0/GPStarAudioSerial-1.0.0.tar.gz";
    let gpstar_entry = MirrorEntry {
        id: None,
        key: None,
        systems: vec![],
        urls: vec![gpstar_spaces.to_string(), gpstar_vendor.to_string()],
        sha256: Some("a".repeat(64)),
        yanked: false,
        slices: None,
    };
    let c = resolve_with_mirrors(gpstar_vendor, Some(&gpstar_entry), &mirrors);
    assert_eq!(
        c.urls[c.order[0]],
        format!(
            "{r2}/gpstartechnologies/library/GPStar%2520Audio%2520Serial/1.0.0/GPStarAudioSerial-1.0.0.tar.gz"
        )
    );

    // Case 2: real `%20` shard (S3 object key contains literal space).
    let embui_vendor = "https://dl.registry.platformio.org/download/dmytro%20korniienko/library/EmbUI/2.7.0/EmbUI-2.7.0.tar.gz";
    let embui_spaces = "https://fbuild.sfo3.digitaloceanspaces.com/dmytro%20korniienko/library/EmbUI/2.7.0/EmbUI-2.7.0.tar.gz";
    let embui_entry = MirrorEntry {
        id: None,
        key: None,
        systems: vec![],
        urls: vec![embui_spaces.to_string(), embui_vendor.to_string()],
        sha256: Some("b".repeat(64)),
        yanked: false,
        slices: None,
    };
    let c2 = resolve_with_mirrors(embui_vendor, Some(&embui_entry), &mirrors);
    assert_eq!(
        c2.urls[c2.order[0]],
        format!("{r2}/dmytro%20korniienko/library/EmbUI/2.7.0/EmbUI-2.7.0.tar.gz")
    );
}

#[tokio::test]
async fn circuit_breaker_ignores_404_recovers_after_cooldown_and_never_bricks_slices() {
    use crate::downloader::mirrors::{download_verified_candidates_with, is_host_failure};

    let _guard = network_test_guard().await;
    assert!(!is_host_failure(&fbuild_core::FbuildError::PackageError(
        "download failed for https://x/y: HTTP 404 Not Found".into()
    )));
    assert!(!is_host_failure(&fbuild_core::FbuildError::PackageError(
        "failed to write partial download at /tmp/a.part: No space left on device".into()
    )));
    assert!(is_host_failure(&fbuild_core::FbuildError::PackageError(
        "download failed for https://x/y: HTTP 503 Service Unavailable".into()
    )));

    // Cooldown expiry transitions host to half-open.
    let breaker = MirrorCircuitBreaker::with_cooldown(Duration::from_millis(30));
    let url = "https://pub-test.r2.dev/a.bin";
    for _ in 0..3 {
        breaker.record_failure(url);
    }
    assert!(breaker.is_tripped(url));
    tokio::time::sleep(Duration::from_millis(45)).await;
    assert!(
        !breaker.is_tripped(url),
        "cooldown must allow half-open probe"
    );

    // Even when every mirror is tripped, verified candidate download still probes!
    let payload = b"slice-ok".to_vec();
    let sha = sha256_hex(&payload);
    let backend = start_backend(HashMap::from([("s.tar.zst".to_string(), payload.clone())])).await;
    let tripped = MirrorCircuitBreaker::with_cooldown(Duration::from_secs(600));
    let slice_url = format!("{}/s.tar.zst", backend.base_url);
    for _ in 0..3 {
        tripped.record_failure(&slice_url);
    }
    assert!(tripped.is_tripped(&slice_url));
    let tmp = tempfile::tempdir().unwrap();
    let got = download_verified_candidates_with(
        &test_client(),
        &[slice_url],
        "s.tar.zst",
        tmp.path(),
        payload.len() as u64,
        &sha,
        RetryTiming {
            max_attempts: 1,
            ..FAST_RETRY_TIMING
        },
        &tripped,
    )
    .await
    .expect("all-tripped mirrors must still be probed");
    assert_eq!(std::fs::read(got.as_path()).unwrap(), payload);
}

#[tokio::test]
async fn manifest_rejects_omitted_serial_and_isolates_cross_source_etags() {
    let _guard = network_test_guard().await;
    let s1_body = Arc::new(Mutex::new(
        serde_json::to_vec(&serde_json::json!({
            "kind": "Index",
            "schema_version": 1,
            "serial": 5,
            "tools": {}
        }))
        .unwrap(),
    ));
    let s1_fail = Arc::new(AtomicBool::new(false));
    let s2_saw_if_none_match = Arc::new(AtomicBool::new(false));

    let s1_b = s1_body.clone();
    let s1_f = s1_fail.clone();
    let app1 = Router::new().route(
        "/manifest.json",
        get(move || {
            let b = s1_b.clone();
            let f = s1_f.clone();
            async move {
                if f.load(Ordering::SeqCst) {
                    return StatusCode::SERVICE_UNAVAILABLE.into_response();
                }
                (
                    StatusCode::OK,
                    [(axum::http::header::ETAG, "\"etag-s1\"")],
                    b.lock().unwrap().clone(),
                )
                    .into_response()
            }
        }),
    );
    let l1 = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let u1 = format!("http://{}/manifest.json", l1.local_addr().unwrap());
    let t1 = tokio::spawn(async move {
        let _ = axum::serve(l1, app1).await;
    });

    let saw = s2_saw_if_none_match.clone();
    let app2 = Router::new().route(
        "/manifest.json",
        get(move |headers: axum::http::HeaderMap| {
            let saw = saw.clone();
            async move {
                if headers.contains_key(axum::http::header::IF_NONE_MATCH) {
                    saw.store(true, Ordering::SeqCst);
                }
                let doc = serde_json::to_vec(&serde_json::json!({
                    "kind": "Index",
                    "schema_version": 1,
                    "serial": 6,
                    "tools": {}
                }))
                .unwrap();
                (StatusCode::OK, doc).into_response()
            }
        }),
    );
    let l2 = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let u2 = format!("http://{}/manifest.json", l2.local_addr().unwrap());
    let t2 = tokio::spawn(async move {
        let _ = axum::serve(l2, app2).await;
    });

    let tmp = tempfile::tempdir().unwrap();
    let cache = tmp.path().join("manifest.json");
    let m1 = load_with(
        &test_client(),
        std::slice::from_ref(&u1),
        Some(&cache),
        CACHE_TTL,
    )
    .await
    .unwrap();
    assert_eq!(m1.serial(), Some(5));

    // Omitting `serial` must be rejected; cached serial 5 must survive.
    *s1_body.lock().unwrap() = serde_json::to_vec(&serde_json::json!({
        "kind": "Index",
        "schema_version": 1,
        "tools": {}
    }))
    .unwrap();
    let m2 = load_with(
        &test_client(),
        std::slice::from_ref(&u1),
        Some(&cache),
        Duration::ZERO,
    )
    .await
    .unwrap();
    assert_eq!(m2.serial(), Some(5));

    // Fail over to Source #2: must NOT leak Source #1's ETag!
    s1_fail.store(true, Ordering::SeqCst);
    let m3 = load_with(&test_client(), &[u1, u2], Some(&cache), Duration::ZERO)
        .await
        .unwrap();
    assert_eq!(m3.serial(), Some(6));
    assert!(
        !s2_saw_if_none_match.load(Ordering::SeqCst),
        "Source #1 ETag must never be sent to Source #2"
    );
    t1.abort();
    t2.abort();
}

#[tokio::test]
async fn daemon_process_cache_refreshes_after_ttl_and_recovers_from_outage() {
    use crate::downloader::manifest::ProcessManifestCache;

    let _guard = network_test_guard().await;
    let down = Arc::new(AtomicBool::new(true));
    let serial = Arc::new(AtomicUsize::new(1));
    let d = down.clone();
    let s = serial.clone();
    let app = Router::new().route(
        "/manifest.json",
        get(move || {
            let d = d.clone();
            let s = s.clone();
            async move {
                if d.load(Ordering::SeqCst) {
                    return StatusCode::SERVICE_UNAVAILABLE.into_response();
                }
                let n = s.load(Ordering::SeqCst);
                let doc = serde_json::to_vec(&serde_json::json!({
                    "kind": "Index",
                    "schema_version": 1,
                    "serial": n,
                    "tools": {}
                }))
                .unwrap();
                (StatusCode::OK, doc).into_response()
            }
        }),
    );
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/manifest.json", l.local_addr().unwrap());
    let task = tokio::spawn(async move {
        let _ = axum::serve(l, app).await;
    });

    let cache = ProcessManifestCache::new();
    let ttl = Duration::from_millis(40);
    // Outage -> None, then recovers after cooldown!
    assert!(
        cache
            .get_or_refresh(&test_client(), std::slice::from_ref(&url), None, ttl, ttl)
            .await
            .is_none()
    );
    down.store(false, Ordering::SeqCst);
    tokio::time::sleep(Duration::from_millis(55)).await;
    let m1 = cache
        .get_or_refresh(&test_client(), std::slice::from_ref(&url), None, ttl, ttl)
        .await
        .expect("daemon cache must recover from initial outage");
    assert_eq!(m1.serial(), Some(1));

    // Publish serial 2 -> daemon picks it up after TTL expires!
    serial.store(2, Ordering::SeqCst);
    tokio::time::sleep(Duration::from_millis(55)).await;
    let m2 = cache
        .get_or_refresh(&test_client(), std::slice::from_ref(&url), None, ttl, ttl)
        .await
        .unwrap();
    assert_eq!(m2.serial(), Some(2));
    task.abort();
}

#[tokio::test]
async fn artifact_mirrors_empty_opt_out_and_empty_base_absolute_slice_url() {
    let _guard = network_test_guard().await;
    let _m = ScopedEnv::unset(MIRRORS_ENV);
    let _a = ScopedEnv::set(ARTIFACT_MIRRORS_ENV, "");
    let _f = ScopedEnv::unset(MIRROR_FIRST_ENV);

    let sha = "c".repeat(64);
    let slice_url = "https://fbuild.sfo3.digitaloceanspaces.com/v1/espressif/esp32-arduino-libs/release/3.3.12/esp32s3/s.tar.zst";
    let mut slices = HashMap::new();
    slices.insert(
        "esp32s3".to_string(),
        crate::downloader::manifest::SliceEntry {
            key: Some("v1/espressif/esp32-arduino-libs/release/3.3.12/esp32s3/s.tar.zst".into()),
            url: slice_url.to_string(),
            sha256: sha.clone(),
            size: 100,
            format: "tar.zst".to_string(),
        },
    );
    let entry = MirrorEntry {
        id: None,
        key: None,
        systems: vec![],
        urls: vec![
            "https://fbuild.sfo3.digitaloceanspaces.com/v1/whole.tar.xz".into(),
            "https://github.com/espressif/arduino-esp32/releases/download/3.3.12/whole.tar.xz"
                .into(),
        ],
        sha256: Some(sha),
        yanked: false,
        slices: Some(slices),
    };
    let req = FetchRequest {
        name: "framework-arduinoespressif32-libs",
        version: "3.3.12",
        url: "https://github.com/espressif/arduino-esp32/releases/download/3.3.12/whole.tar.xz",
        variant: Some("esp32s3"),
        prebuilt_libs: PrebuiltLibsPolicy::Slices,
    };
    // Empty `base` works for absolute slice URL, AND empty `FBUILD_ARTIFACT_MIRRORS`
    // does NOT inject R2 ahead of the published slice URL.
    let sel = select_with_mirrors(&req, Some(&entry), "", &[]).unwrap();
    assert_eq!(sel.url, slice_url);
    assert!(sel.fallback_urls.is_empty());
}

#[test]
fn prebuilt_operator_urls_deduplicates_and_treats_commas_as_opt_out() {
    let asset = crate::prebuilt::Asset {
        filename: "prebuilt.tar.zst".into(),
        size_bytes: 123,
        sha256: "d".repeat(64),
        urls: vec![
            "https://f003.backblazeb2.com/file/fbuild/v1/espressif/prebuilt/fp-1234567890abcdef/prebuilt.tar.zst".into(),
        ],
        provides: vec![],
        parts: vec![],
    };
    let query = Query {
        framework: "arduino-esp32".into(),
        version: "3.3.12".into(),
        arch: "esp32s3".into(),
        abi: "default".into(),
        fp: "1234567890abcdef".repeat(4),
    };
    assert!(crate::prebuilt::operator_urls(&asset, &query, Some(" , , "), true).is_empty());
    let urls = crate::prebuilt::operator_urls(
        &asset,
        &query,
        Some("https://pub-x.r2.dev/{path}, https://pub-x.r2.dev/{path}"),
        true,
    );
    assert_eq!(
        urls,
        vec![
            "https://pub-x.r2.dev/v1/espressif/prebuilt/fp-1234567890abcdef/prebuilt.tar.zst",
            "https://f003.backblazeb2.com/file/fbuild/v1/espressif/prebuilt/fp-1234567890abcdef/prebuilt.tar.zst",
        ]
    );
}

/// #2263: a stale meta left by an interrupted write must neither lower the
/// rollback floor below the cached body's serial nor replay validators that
/// describe a different body.
#[tokio::test]
async fn manifest_cache_floor_is_max_serial_and_validators_bind_to_body() {
    let _guard = network_test_guard().await;
    let serial = Arc::new(AtomicUsize::new(7));
    let saw_inm = Arc::new(AtomicUsize::new(0));
    let (s, saw) = (serial.clone(), saw_inm.clone());
    let app = Router::new().route(
        "/manifest.json",
        get(move |headers: axum::http::HeaderMap| {
            let (s, saw) = (s.clone(), saw.clone());
            async move {
                if headers.contains_key(axum::http::header::IF_NONE_MATCH) {
                    saw.fetch_add(1, Ordering::SeqCst);
                    return StatusCode::NOT_MODIFIED.into_response();
                }
                let doc = serde_json::to_vec(&serde_json::json!({
                    "kind": "Index",
                    "schema_version": 1,
                    "serial": s.load(Ordering::SeqCst),
                    "tools": {}
                }))
                .unwrap();
                (StatusCode::OK, [(axum::http::header::ETAG, "\"e\"")], doc).into_response()
            }
        }),
    );
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/manifest.json", l.local_addr().unwrap());
    let task = tokio::spawn(async move {
        let _ = axum::serve(l, app).await;
    });
    let tmp = tempfile::tempdir().unwrap();
    let cache = tmp.path().join("manifest.json");
    let sources = std::slice::from_ref(&url);
    let m = load_with(&test_client(), sources, Some(&cache), CACHE_TTL)
        .await
        .unwrap();
    assert_eq!(m.serial(), Some(7));

    // Simulate body 7 written but meta left at an older revision.
    let meta = serde_json::json!({
        "etag": "\"e\"", "serial": 5, "source_url": url, "body_sha256": "00"
    });
    std::fs::write(tmp.path().join("manifest.meta.json"), meta.to_string()).unwrap();
    serial.store(6, Ordering::SeqCst);
    let m = load_with(&test_client(), sources, Some(&cache), Duration::ZERO)
        .await
        .unwrap();
    assert_eq!(m.serial(), Some(7), "serial 6 must not roll back cached 7");
    assert_eq!(
        saw_inm.load(Ordering::SeqCst),
        0,
        "validators for a different body must not be sent"
    );

    // A complete write of 7 still accepts 8, and matching validators are sent.
    serial.store(8, Ordering::SeqCst);
    std::fs::remove_file(tmp.path().join("manifest.meta.json")).unwrap();
    let m = load_with(&test_client(), sources, Some(&cache), Duration::ZERO)
        .await
        .unwrap();
    assert_eq!(m.serial(), Some(8));
    let m = load_with(&test_client(), sources, Some(&cache), Duration::ZERO)
        .await
        .unwrap();
    assert_eq!(m.serial(), Some(8));
    assert_eq!(
        saw_inm.load(Ordering::SeqCst),
        1,
        "bound validators replayed"
    );
    task.abort();
}

/// #2263: nested mirror bases on one origin extract the key relative to the
/// longest matching base, whatever order they are configured in.
#[test]
fn bucket_key_uses_longest_matching_mirror_base() {
    use crate::downloader::manifest::extract_bucket_key_with_mirrors;
    let url = "http://127.0.0.1:9/store/ns/pkg.tar.zst";
    for mirrors in [
        ["http://127.0.0.1:9/store", "http://127.0.0.1:9/store/ns"],
        ["http://127.0.0.1:9/store/ns", "http://127.0.0.1:9/store"],
    ] {
        let mirrors: Vec<String> = mirrors.iter().map(|m| m.to_string()).collect();
        assert_eq!(
            extract_bucket_key_with_mirrors(url, &mirrors),
            Some("pkg.tar.zst".to_string())
        );
    }
}
