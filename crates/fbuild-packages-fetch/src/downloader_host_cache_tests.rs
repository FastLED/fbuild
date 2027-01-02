use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use super::super::mirror_tests::ScopedEnv;
use super::super::mirrors::{
    Candidates, MIRRORS_ENV, MirrorCircuitBreaker, download_streaming_candidates_with,
    get_from_candidates_with_breaker,
};
use super::super::tests::{
    FAST_RETRY_TIMING, complete_response, network_test_guard, run_flaky_server, test_client,
};
use super::*;

const BASE: &str = "http://172.17.0.1:7879/fbuild";
const GITHUB: &str =
    "https://github.com/espressif/crosstool-NG/releases/download/esp-15/gcc.tar.xz";
const HELLO_SHA256: &str = "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824";
const DOWN: &str =
    "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
const WRONG: &str = "HTTP/1.1 200 OK\r\nContent-Length: 5\r\nConnection: close\r\n\r\nwrong";

/// A server that always answers `response`, its port and its request count.
async fn server(response: &'static str) -> (u16, Arc<AtomicUsize>) {
    let hits = Arc::new(AtomicUsize::new(0));
    let responses = Arc::new(std::sync::Mutex::new(vec![response; 16]));
    (run_flaky_server(responses, hits.clone()).await, hits)
}

#[test]
fn the_cache_gets_host_and_path() {
    assert_eq!(
        cache_url(BASE, GITHUB).unwrap(),
        format!("{BASE}/github.com/espressif/crosstool-NG/releases/download/esp-15/gcc.tar.xz")
    );
    assert_eq!(
        cache_url(BASE, "https://vendor.example/a%20b/c%2B1.zip").unwrap(),
        format!("{BASE}/vendor.example/a%20b/c%2B1.zip"),
        "the path keeps its encoding"
    );
    for refused in [
        "https://vendor.example/a.zip?signature=secret",
        "https://user:secret@vendor.example/a.zip",
        "https://vendor.example:8443/a.zip",
        "http://vendor.example/a.zip",
        "http://127.0.0.1:9/a.zip",
        "https://vendor.example/",
    ] {
        assert_eq!(cache_url(BASE, refused), None, "{refused}");
    }
}

#[tokio::test]
async fn the_cache_stands_before_todays_first_choice() {
    let _guard = network_test_guard().await;
    let _opt_in = ScopedEnv::set(manifest::LOCAL_MIRROR_PROXY_ENV, "1");
    let _cache = ScopedEnv::set(HOST_CACHE_ENV, BASE);
    let mirror = "https://bucket.example/pkg.zip";
    for (mirror_first, first) in [(false, "vendor.example"), (true, "bucket.example")] {
        let urls = vec!["https://vendor.example/pkg.zip".into(), mirror.to_string()];
        let mut candidates = Candidates::new(urls, mirror_first);
        let usual = candidates.order.clone();
        candidates.mirror_sha256 = Some(HELLO_SHA256.into());
        prepend(&mut candidates, None);
        assert_eq!(
            candidates.urls[candidates.order[0]],
            format!("{BASE}/{first}/pkg.zip")
        );
        assert_eq!(candidates.order[1..], usual, "the rest is unchanged");
        assert_eq!(candidates.urls[0], "https://vendor.example/pkg.zip");
    }
}

#[tokio::test]
async fn off_by_default_and_only_for_an_allowed_base() {
    let _guard = network_test_guard().await;
    let _mirrors = ScopedEnv::set(MIRRORS_ENV, "");
    let _opt_in = ScopedEnv::unset(manifest::LOCAL_MIRROR_PROXY_ENV);
    let urls = [GITHUB.to_string()];
    {
        let _cache = ScopedEnv::unset(HOST_CACHE_ENV);
        assert_eq!(mirrors::resolve_candidates(GITHUB).await.order, [0]);
        assert_eq!(prepend_urls(&urls, Some(HELLO_SHA256)).0, urls);
    }
    for refused in ["", BASE, "http://192.168.1.5:80/c", "https://evil.example"] {
        let _cache = ScopedEnv::set(HOST_CACHE_ENV, refused);
        assert_eq!(mirrors::resolve_candidates(GITHUB).await.order, [0]);
        assert_eq!(prepend_urls(&urls, Some(HELLO_SHA256)).0, urls, "{refused}");
    }
    let _opt_in = ScopedEnv::set(manifest::LOCAL_MIRROR_PROXY_ENV, "1");
    let _cache = ScopedEnv::set(HOST_CACHE_ENV, BASE);
    let candidates = mirrors::resolve_pinned_candidates(GITHUB, Some(HELLO_SHA256)).await;
    assert_eq!(candidates.mirror_sha256.as_deref(), Some(HELLO_SHA256));
    assert_eq!(candidates.order, [1, 0]);
    assert_eq!(candidates.urls[1], cache_url(BASE, GITHUB).unwrap());
    assert_eq!(
        prepend_urls(&urls, Some(HELLO_SHA256)).0,
        [candidates.urls[1].clone(), GITHUB.into()]
    );
}

/// Candidates with a live cache in front of a live source.
fn in_front(cache: u16, source: u16) -> Candidates {
    let mut candidates = Candidates::new(vec![format!("http://127.0.0.1:{source}/pkg.zip")], false);
    candidates
        .urls
        .push(format!("http://127.0.0.1:{cache}/c/vendor.example/pkg.zip"));
    candidates.order = vec![1, 0];
    candidates.host_cache = Some(1);
    candidates
}

#[tokio::test]
async fn an_existing_cache_candidate_is_tried_only_once() {
    let _guard = network_test_guard().await;
    let _cache = ScopedEnv::set(HOST_CACHE_ENV, "http://127.0.0.1:8080/cache");
    let cached = cache_url("http://127.0.0.1:8080/cache", GITHUB).unwrap();
    let mut candidates = Candidates::new(vec![GITHUB.into(), cached.clone()], false);
    prepend(&mut candidates, Some(HELLO_SHA256));
    assert_eq!(candidates.order, [1, 0]);
    let urls = [GITHUB.to_string(), cached.clone()];
    assert_eq!(
        prepend_urls(&urls, Some(HELLO_SHA256)).0,
        [cached, GITHUB.into()]
    );
}

#[tokio::test]
async fn no_digest_skips_the_cache_even_when_enabled() {
    let _guard = network_test_guard().await;
    let _mirrors = ScopedEnv::set(MIRRORS_ENV, "");
    let _cache = ScopedEnv::set(HOST_CACHE_ENV, "http://127.0.0.1:8080/cache");
    let candidates = mirrors::resolve_candidates(GITHUB).await;
    assert_eq!(candidates.urls, [GITHUB]);
    assert_eq!(candidates.order, [0]);
    let urls = [GITHUB.into()];
    assert_eq!(prepend_urls(&urls, None).0, urls);
    assert_eq!(prepend_urls(&urls, Some("")).0, urls);
}

#[tokio::test]
async fn a_stalled_buffered_cache_falls_back_after_the_idle_budget() {
    let _guard = network_test_guard().await;
    let asked = Arc::new(AtomicUsize::new(0));
    let cache = super::super::tests::run_stalling_server(asked.clone()).await;
    let (source, fetched) = server(complete_response()).await;
    let _cache = ScopedEnv::set(HOST_CACHE_ENV, &format!("http://127.0.0.1:{cache}/c"));
    let mut candidates = in_front(cache, source);
    candidates.mirror_sha256 = Some(HELLO_SHA256.into());
    let bytes = tokio::time::timeout(
        Duration::from_secs(3),
        get_from_candidates_with_breaker(
            &test_client(),
            &candidates,
            FAST_RETRY_TIMING,
            &MirrorCircuitBreaker::new(),
        ),
    )
    .await
    .expect("the cache exhausted the entire fallback budget")
    .unwrap();
    assert_eq!(bytes, b"hello");
    assert_eq!(asked.load(Ordering::SeqCst), 1);
    assert_eq!(fetched.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn a_hit_never_asks_the_source_and_a_broken_cache_costs_one_attempt() {
    let _guard = network_test_guard().await;
    for (response, source_hits) in [(complete_response(), 0), (DOWN, 1)] {
        let (cache, asked) = server(response).await;
        let (source, fetched) = server(complete_response()).await;
        let _cache = ScopedEnv::set(HOST_CACHE_ENV, &format!("http://127.0.0.1:{cache}/c"));
        let bytes = get_from_candidates_with_breaker(
            &test_client(),
            &in_front(cache, source),
            FAST_RETRY_TIMING,
            &MirrorCircuitBreaker::new(),
        )
        .await
        .unwrap();
        assert_eq!(bytes, b"hello");
        assert_eq!(asked.load(Ordering::SeqCst), 1);
        assert_eq!(fetched.load(Ordering::SeqCst), source_hits);
    }
}

#[tokio::test]
async fn package_pin_rejects_wrong_cache_bytes_before_install() {
    let _guard = network_test_guard().await;
    let _mirrors = ScopedEnv::set(MIRRORS_ENV, "");
    let (cache, asked) = server(WRONG).await;
    let _cache = ScopedEnv::set(HOST_CACHE_ENV, &format!("http://127.0.0.1:{cache}/c"));
    let mut candidates = mirrors::resolve_pinned_candidates(GITHUB, Some(HELLO_SHA256)).await;
    assert_eq!(candidates.order, [1, 0]);
    // Redirect only the original source to a local fixture after resolution.
    let (source, fetched) = server(complete_response()).await;
    candidates.urls[0] = format!("http://127.0.0.1:{source}/gcc.tar.xz");
    let dir = tempfile::tempdir().unwrap();
    mirrors::download_from_candidates_with_breaker(
        &test_client(),
        &candidates,
        dir.path(),
        &mut |_| {},
        FAST_RETRY_TIMING,
        &MirrorCircuitBreaker::new(),
    )
    .await
    .unwrap();
    assert_eq!(
        std::fs::read(dir.path().join("gcc.tar.xz")).unwrap(),
        b"hello"
    );
    assert_eq!(asked.load(Ordering::SeqCst), 1);
    assert_eq!(fetched.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn a_partial_cache_reply_never_retries_or_seeds_the_source() {
    let _guard = network_test_guard().await;
    let (cache, asked) =
        server("HTTP/1.1 200 OK\r\nContent-Length: 5\r\nConnection: close\r\n\r\nbad").await;
    let (source, fetched) = server(complete_response()).await;
    let _cache = ScopedEnv::set(HOST_CACHE_ENV, &format!("http://127.0.0.1:{cache}/c"));
    let mut candidates = in_front(cache, source);
    candidates.mirror_sha256 = Some(HELLO_SHA256.into());
    let dir = tempfile::tempdir().unwrap();
    mirrors::download_from_candidates_with_breaker(
        &test_client(),
        &candidates,
        dir.path(),
        &mut |_| {},
        FAST_RETRY_TIMING,
        &MirrorCircuitBreaker::new(),
    )
    .await
    .unwrap();
    assert_eq!(asked.load(Ordering::SeqCst), 1);
    assert_eq!(fetched.load(Ordering::SeqCst), 1);
    assert_eq!(std::fs::read(dir.path().join("pkg.zip")).unwrap(), b"hello");
}

#[tokio::test]
async fn changed_bytes_from_the_cache_are_refused_and_the_source_is_used() {
    let _guard = network_test_guard().await;
    let (cache, asked) = server(WRONG).await;
    let (source, fetched) = server(complete_response()).await;
    let _cache = ScopedEnv::set(HOST_CACHE_ENV, &format!("http://127.0.0.1:{cache}/c"));
    let candidates = in_front(cache, source);
    let urls: Vec<String> = candidates
        .order
        .iter()
        .map(|&i| candidates.urls[i].clone())
        .collect();
    let dir = tempfile::TempDir::new().unwrap();
    let mut progress = |_p: &DownloadProgress| {};
    let path = download_streaming_candidates_with(
        &test_client(),
        &urls,
        mirrors::StreamDownload {
            filename: "pkg.zip",
            dest_dir: dir.path(),
            expected_size: None,
            expected_sha256: Some(HELLO_SHA256),
        },
        &mut progress,
        FAST_RETRY_TIMING,
        &MirrorCircuitBreaker::new(),
    )
    .await
    .unwrap();
    assert_eq!(std::fs::read(path.as_path()).unwrap(), b"hello");
    assert_eq!(asked.load(Ordering::SeqCst), 1);
    assert_eq!(fetched.load(Ordering::SeqCst), 1);
}

/// A 376 MB compiler that the cache is still fetching at 1 MB/s must not be
/// cut at the client's 300 s, which `fast_failover` would bring back.
#[tokio::test]
async fn one_attempt_but_the_long_transfer_limit() {
    let _guard = network_test_guard().await;
    let _cache = ScopedEnv::set(HOST_CACHE_ENV, "http://127.0.0.1:9/c");
    let long = RetryTiming::PRODUCTION;
    let cache = timing_for(true, long.fast_failover(), long);
    assert_eq!(cache.max_attempts, 1);
    assert_eq!(cache.transfer_limit, long.transfer_limit);
    let other = timing_for(false, long, long);
    assert_eq!(other.max_attempts, long.max_attempts);
}
