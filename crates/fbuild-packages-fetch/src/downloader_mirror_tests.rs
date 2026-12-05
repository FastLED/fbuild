//! Tests for retry tuning, jitter and mirror fallback (FastLED/fbuild#1463).
//! Shares the local-server helpers of [`super::tests`].

use super::mirrors::{
    CIRCUIT_BREAKER_THRESHOLD, Candidates, DEFAULT_MIRROR, DEFAULT_MIRRORS, DO_SPACES_MIRROR,
    MIRROR_FIRST_ENV, MIRRORS_ENV, MirrorCircuitBreaker, R2_DEV_MIRROR, R2_MIRROR, attempt_order,
    candidate_urls, download_from_candidates_with_breaker, download_verified_candidates_with,
    get_from_candidates_with_breaker, mirror_first_requested, mirror_path, registry_owner,
    resolve_unverified, resolve_with, resolve_with_mirrors, tripped_last,
};
use super::tests::{
    FAST_RETRY_TIMING, complete_response, network_test_guard, run_flaky_server, test_client,
};
use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};

#[test]
fn env_overrides_change_attempts_and_wait_and_ignore_garbage() {
    let base = RetryTiming::PRODUCTION;
    let t = base.with_overrides(Some("8"), Some("20"));
    assert_eq!(t.max_attempts, 8);
    assert_eq!(t.max_wait, Duration::from_secs(20));
    // Waits are capped, and attempts past the schedule repeat its last entry.
    assert_eq!(t.backoff(4), Duration::from_secs(20));
    assert_eq!(t.backoff(7), Duration::from_secs(20));
    assert_eq!(t.backoff(1), Duration::from_secs(5));
    // Out-of-range clamps; unparsable keeps the default.
    assert_eq!(base.with_overrides(Some("0"), None).max_attempts, 1);
    assert_eq!(base.with_overrides(Some("999"), None).max_attempts, 20);
    let kept = base.with_overrides(Some("many"), Some("soon"));
    assert_eq!(kept.max_attempts, MAX_ATTEMPTS);
    assert_eq!(kept.max_wait, DEFAULT_MAX_WAIT);
}

#[test]
fn jitter_stays_within_half_to_full_delay() {
    let delay = Duration::from_secs(30);
    let mut seen = std::collections::BTreeSet::new();
    for _ in 0..200 {
        let j = jittered(delay);
        assert!(j >= delay / 2 && j <= delay, "{j:?}");
        seen.insert(j.as_nanos());
    }
    assert!(seen.len() > 1, "jitter produced a constant");
}

#[test]
fn candidate_urls_put_the_primary_first_and_keep_the_file_name() {
    let mirrors = vec![
        "https://mirror.example/pinned/".to_string(),
        "https://cdn.example/{filename}?raw=1".to_string(),
    ];
    assert_eq!(
        candidate_urls("https://vendor.example/files/ClearCore-1.7.4.zip", &mirrors),
        vec![
            "https://vendor.example/files/ClearCore-1.7.4.zip".to_string(),
            "https://mirror.example/pinned/ClearCore-1.7.4.zip".to_string(),
            "https://cdn.example/ClearCore-1.7.4.zip?raw=1".to_string(),
        ]
    );
    assert_eq!(
        candidate_urls("https://a/b.zip", &[]),
        vec!["https://a/b.zip"]
    );
}

/// A server that answers every request with `response`, counting requests.
async fn run_constant_server(response: &'static str, count: std::sync::Arc<AtomicUsize>) -> u16 {
    let responses = std::sync::Arc::new(std::sync::Mutex::new(vec![response; 64]));
    run_flaky_server(responses, count).await
}

/// Primary host down for its whole budget, then the mirror serves the pinned
/// archive and its SHA-256 verifies (FastLED/fbuild#1463).
#[tokio::test]
async fn buffered_download_falls_back_to_a_mirror_when_the_primary_is_down() {
    let _guard = network_test_guard().await;
    let down = "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
    let primary_hits = std::sync::Arc::new(AtomicUsize::new(0));
    let primary = run_constant_server(down, primary_hits.clone()).await;
    let mirror_hits = std::sync::Arc::new(AtomicUsize::new(0));
    let mirror = run_constant_server(complete_response(), mirror_hits.clone()).await;

    let urls = candidate_urls(
        &format!("http://127.0.0.1:{primary}/files/pkg.zip"),
        &[format!("http://127.0.0.1:{mirror}/pinned")],
    );
    let bytes = get_from_candidates(
        &test_client(),
        &Candidates::new(urls, mirror_first_requested()),
        FAST_RETRY_TIMING,
    )
    .await
    .expect("the mirror should serve the file");

    assert_eq!(bytes, b"hello");
    assert_eq!(
        primary_hits.load(Ordering::SeqCst),
        5,
        "primary budget spent first"
    );
    assert_eq!(mirror_hits.load(Ordering::SeqCst), 1);
    let dir = tempfile::TempDir::new().unwrap();
    let path = dir.path().join("pkg.zip");
    std::fs::write(&path, &bytes).unwrap();
    // sha256("hello")
    verify_checksum(
        &path,
        "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824",
    )
    .expect("mirror bytes match the pinned SHA-256");
}

#[tokio::test]
async fn streaming_download_falls_back_to_a_mirror_when_the_primary_is_down() {
    let _guard = network_test_guard().await;
    let down = "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
    let primary = run_constant_server(down, std::sync::Arc::new(AtomicUsize::new(0))).await;
    let mirror = run_constant_server(
        complete_response(),
        std::sync::Arc::new(AtomicUsize::new(0)),
    )
    .await;
    let urls = candidate_urls(
        &format!("http://127.0.0.1:{primary}/pkg.bin"),
        &[format!("http://127.0.0.1:{mirror}")],
    );
    let temp = tempfile::TempDir::new().unwrap();
    let mut progress = |_p: &DownloadProgress| {};

    download_from_candidates(
        &test_client(),
        &Candidates::new(urls, mirror_first_requested()),
        temp.path(),
        &mut progress,
        FAST_RETRY_TIMING,
    )
    .await
    .expect("the mirror should serve the file");

    assert_eq!(
        std::fs::read(temp.path().join("pkg.bin")).unwrap(),
        b"hello"
    );
}

/// A mirror template with a query string must not leak into the file name:
/// the archive has to land under the primary's name, where the caller looks.
#[tokio::test]
async fn streaming_mirror_with_a_query_string_keeps_the_primary_file_name() {
    let _guard = network_test_guard().await;
    let down = "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
    let primary = run_constant_server(down, std::sync::Arc::new(AtomicUsize::new(0))).await;
    let mirror = run_constant_server(
        complete_response(),
        std::sync::Arc::new(AtomicUsize::new(0)),
    )
    .await;
    let urls = candidate_urls(
        &format!("http://127.0.0.1:{primary}/pkg.bin"),
        &[format!("http://127.0.0.1:{mirror}/{{filename}}?raw=1")],
    );
    assert!(urls[1].ends_with("/pkg.bin?raw=1"), "{urls:?}");
    let temp = tempfile::TempDir::new().unwrap();
    let mut progress = |_p: &DownloadProgress| {};

    download_from_candidates(
        &test_client(),
        &Candidates::new(urls, mirror_first_requested()),
        temp.path(),
        &mut progress,
        FAST_RETRY_TIMING,
    )
    .await
    .expect("the mirror should serve the file");

    assert_eq!(
        std::fs::read(temp.path().join("pkg.bin")).unwrap(),
        b"hello"
    );
    assert!(!temp.path().join("pkg.bin?raw=1").exists());
}

/// The primary being fine must never touch a mirror, and when everything is
/// down the error is the primary's, with the mirrors named.
#[tokio::test]
async fn mirrors_are_only_used_after_the_primary_fails() {
    let _guard = network_test_guard().await;
    let mirror_hits = std::sync::Arc::new(AtomicUsize::new(0));
    let mirror = run_constant_server(complete_response(), mirror_hits.clone()).await;
    let primary = run_constant_server(
        complete_response(),
        std::sync::Arc::new(AtomicUsize::new(0)),
    )
    .await;
    let urls = candidate_urls(
        &format!("http://127.0.0.1:{primary}/f.bin"),
        &[format!("http://127.0.0.1:{mirror}")],
    );
    get_from_candidates(
        &test_client(),
        &Candidates::new(urls, mirror_first_requested()),
        FAST_RETRY_TIMING,
    )
    .await
    .unwrap();
    assert_eq!(mirror_hits.load(Ordering::SeqCst), 0);

    let down = "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
    let a = run_constant_server(down, std::sync::Arc::new(AtomicUsize::new(0))).await;
    let b = run_constant_server(down, std::sync::Arc::new(AtomicUsize::new(0))).await;
    let urls = candidate_urls(
        &format!("http://127.0.0.1:{a}/f.bin"),
        &[format!("http://127.0.0.1:{b}")],
    );
    let err = get_from_candidates(
        &test_client(),
        &Candidates::new(urls, mirror_first_requested()),
        FAST_RETRY_TIMING,
    )
    .await
    .expect_err("everything is down")
    .to_string();
    assert!(err.contains(&format!("127.0.0.1:{a}")), "{err}");
    assert!(
        err.contains("also tried 1 mirror(s)") && err.contains(&format!("127.0.0.1:{b}")),
        "{err}"
    );
}

/// `{path}` must reproduce the registry's own layout under the mirror, so a
/// bucket that mirrors `…/download/<owner>/<type>/<pkg>/<ver>/<file>` is hit
/// at exactly that key.
#[test]
fn candidate_urls_expand_path_for_a_registry_download_url() {
    let primary = "https://dl.registry.platformio.org/download/platformio/tool/framework-arduino-avr/5.4.0/framework-arduino-avr-5.4.0.tar.gz";
    assert_eq!(
        candidate_urls(
            primary,
            &["https://fbuild.sfo3.digitaloceanspaces.com/{path}".to_string()]
        ),
        vec![
            primary.to_string(),
            "https://fbuild.sfo3.digitaloceanspaces.com/platformio/tool/framework-arduino-avr/5.4.0/framework-arduino-avr-5.4.0.tar.gz".to_string(),
        ]
    );
}

/// Off the hosts the bucket mirrors there is no mirror path, so `{path}`
/// degrades to the file name, the same value `{filename}` produces.
#[test]
fn candidate_urls_path_falls_back_to_the_file_name_off_registry() {
    let mirrors = vec!["https://mirror.example/{path}".to_string()];
    assert_eq!(
        candidate_urls("https://vendor.example/files/ClearCore-1.7.4.zip", &mirrors)[1],
        "https://mirror.example/ClearCore-1.7.4.zip"
    );
    // A `/download/` segment on some other host is not a registry path.
    assert_eq!(
        candidate_urls(
            "https://downloads.example/download/v1.2.3/pkg.tar.gz",
            &mirrors
        )[1],
        "https://mirror.example/pkg.tar.gz"
    );
}

/// ARM's toolchain host is mirrored under `vendor/<host>/<path>`: its own path
/// is kept untouched, so publishing an ARM tarball needs no second rule
/// (FastLED/fbuild#2029).
const ARM_TARBALL: &str = "https://developer.arm.com/-/media/Files/downloads/gnu/15.2.rel1/binrel/arm-gnu-toolchain-15.2.rel1-x86_64-arm-none-eabi.tar.xz";
const ARM_BUCKET_KEY: &str = "vendor/developer.arm.com/-/media/Files/downloads/gnu/15.2.rel1/binrel/arm-gnu-toolchain-15.2.rel1-x86_64-arm-none-eabi.tar.xz";

#[test]
fn candidate_urls_map_a_vendor_host_under_the_vendor_root() {
    let mirrors = vec!["https://mirror.example/{path}".to_string()];
    assert_eq!(mirror_path(ARM_TARBALL).as_deref(), Some(ARM_BUCKET_KEY));
    assert_eq!(
        candidate_urls(ARM_TARBALL, &mirrors),
        vec![
            ARM_TARBALL.to_string(),
            format!("https://mirror.example/{ARM_BUCKET_KEY}"),
        ]
    );
}

/// A vendor host is a HOST, not a registry owner: `registry_owner` stays
/// `None`, so no manifest shard is ever looked up for it and the
/// `vendor/` root cannot be mistaken for a package owner.
#[test]
fn registry_owner_is_none_for_a_mirrored_vendor_host() {
    assert_eq!(registry_owner(ARM_TARBALL), None);
    assert_eq!(registry_owner("https://vendor.example/files/pkg.zip"), None);
    assert_eq!(
        registry_owner(
            "https://dl.registry.platformio.org/download/platformio/tool/framework-arduino-avr/5.4.0/framework-arduino-avr-5.4.0.tar.gz"
        )
        .as_deref(),
        Some("platformio")
    );
}

/// With no mirror configured, the ARM tarball goes to fbuild's own bucket
/// first and falls back to `developer.arm.com`, which answers 503 for hours
/// at a time and takes every nRF52 build with it (FastLED/fbuild#2029).
#[tokio::test]
async fn unset_env_prefers_the_built_in_bucket_for_a_mirrored_vendor_host() {
    let _guard = network_test_guard().await;
    let _mirrors = ScopedEnv::unset(MIRRORS_ENV);
    let _first = ScopedEnv::unset(MIRROR_FIRST_ENV);
    let r2 = R2_MIRROR.trim_end_matches("{path}");
    let r2_dev = R2_DEV_MIRROR.trim_end_matches("{path}");
    let spaces = DO_SPACES_MIRROR.trim_end_matches("{path}");
    assert_eq!(
        resolve_with(ARM_TARBALL, None),
        Candidates::new(
            vec![
                ARM_TARBALL.to_string(),
                format!("{r2}{ARM_BUCKET_KEY}"),
                format!("{r2_dev}{ARM_BUCKET_KEY}"),
                format!("{spaces}{ARM_BUCKET_KEY}"),
            ],
            true
        )
    );
    // The vendor outranks the buckets when the operator says so.
    {
        let _vendor_first = ScopedEnv::set(MIRROR_FIRST_ENV, "0");
        assert_eq!(resolve_with(ARM_TARBALL, None).order, vec![0, 1, 2, 3]);
    }
    // An explicitly empty mirror list opts out of the bucket entirely.
    {
        let _opt_out = ScopedEnv::set(MIRRORS_ENV, "");
        assert_eq!(
            resolve_with(ARM_TARBALL, None),
            Candidates::new(vec![ARM_TARBALL.to_string()], false)
        );
    }
}

/// The bucket mirrors only the registry layout: a GitHub URL has no mirror
/// path, so `{path}` degrades to the file name (FastLED/fbuild#1815).
#[test]
fn candidate_urls_path_does_not_map_github() {
    let mirrors = vec!["https://mirror.example/{path}".to_string()];
    assert_eq!(
        candidate_urls(
            "https://github.com/arduino/ArduinoCore-avr/archive/refs/tags/1.8.6.tar.gz",
            &mirrors
        )[1],
        "https://mirror.example/1.8.6.tar.gz"
    );
}

/// With no mirror configured, mirrored hosts go to fbuild's own bucket first
/// and fall back to the vendor; other hosts are left alone
/// (FastLED/fbuild#1806).
#[tokio::test]
async fn unset_env_prefers_the_built_in_bucket_for_mirrored_hosts() {
    let _guard = network_test_guard().await;
    let _mirrors = ScopedEnv::unset(MIRRORS_ENV);
    let _first = ScopedEnv::unset(MIRROR_FIRST_ENV);
    let r2 = R2_MIRROR.trim_end_matches("{path}");
    let r2_dev = R2_DEV_MIRROR.trim_end_matches("{path}");
    let spaces = DO_SPACES_MIRROR.trim_end_matches("{path}");

    let registry = "https://dl.registry.platformio.org/download/platformio/platform/espressif32/6.5.0/espressif32-6.5.0.tar.gz";
    assert_eq!(
        resolve_with(registry, None),
        Candidates::new(
            vec![
                registry.to_string(),
                format!("{r2}platformio/platform/espressif32/6.5.0/espressif32-6.5.0.tar.gz"),
                format!("{r2_dev}platformio/platform/espressif32/6.5.0/espressif32-6.5.0.tar.gz"),
                format!("{spaces}platformio/platform/espressif32/6.5.0/espressif32-6.5.0.tar.gz"),
            ],
            true
        )
    );

    for other in [
        "https://github.com/o/r/archive/refs/tags/1.0.tar.gz",
        "https://vendor.example/files/pkg.zip",
    ] {
        assert_eq!(
            resolve_with(other, None),
            Candidates::new(vec![other.to_string()], false),
            "{other} is not mirrored"
        );
    }
}

/// `FBUILD_DOWNLOAD_MIRROR_FIRST=0` keeps the built-in bucket but puts the
/// vendor first; an explicitly empty `FBUILD_DOWNLOAD_MIRRORS` opts out.
#[tokio::test]
async fn env_overrides_the_built_in_bucket() {
    let _guard = network_test_guard().await;
    let registry = "https://dl.registry.platformio.org/download/o/tool/t/1.0/t-1.0.tar.gz";
    {
        let _mirrors = ScopedEnv::unset(MIRRORS_ENV);
        let _first = ScopedEnv::set(MIRROR_FIRST_ENV, "0");
        let candidates = resolve_with(registry, None);
        assert_eq!(candidates.order, vec![0, 1, 2, 3], "{candidates:?}");
        assert_eq!(DEFAULT_MIRRORS.len(), 3);
        assert_eq!(DEFAULT_MIRROR, R2_MIRROR);
    }
    let _mirrors = ScopedEnv::set(MIRRORS_ENV, "");
    let _first = ScopedEnv::unset(MIRROR_FIRST_ENV);
    assert_eq!(
        resolve_with(registry, None),
        Candidates::new(vec![registry.to_string()], false)
    );
}

/// When the manifest lists the URL's owner but its shard could not be loaded
/// (FastLED/fbuild#1825 item 4), nothing verifies the bucket's bytes for that
/// object, so the vendor is tried first and the bucket only as a last resort.
#[tokio::test]
async fn an_unavailable_owner_shard_prefers_the_vendor_over_unverified_bucket_bytes() {
    let _guard = network_test_guard().await;
    let _mirrors = ScopedEnv::unset(MIRRORS_ENV);
    let _first = ScopedEnv::unset(MIRROR_FIRST_ENV);
    let r2 = R2_MIRROR.trim_end_matches("{path}");
    let r2_dev = R2_DEV_MIRROR.trim_end_matches("{path}");
    let spaces = DO_SPACES_MIRROR.trim_end_matches("{path}");
    let registry = "https://dl.registry.platformio.org/download/o/tool/t/1.0/t-1.0.tar.gz";

    let declined = resolve_unverified(registry);
    assert_eq!(
        declined,
        Candidates::new(
            vec![
                registry.to_string(),
                format!("{r2}o/tool/t/1.0/t-1.0.tar.gz"),
                format!("{r2_dev}o/tool/t/1.0/t-1.0.tar.gz"),
                format!("{spaces}o/tool/t/1.0/t-1.0.tar.gz"),
            ],
            false
        ),
        "vendor first, buckets last"
    );
    assert_eq!(declined.order, vec![0, 1, 2, 3]);
    assert_eq!(
        declined.mirror_sha256, None,
        "no shard means nothing verified the bucket bytes"
    );

    // A host the built-in bucket does not mirror is unchanged.
    let other = "https://github.com/o/r/archive/refs/tags/1.0.tar.gz";
    assert_eq!(
        resolve_unverified(other),
        Candidates::new(vec![other.to_string()], false)
    );

    // An operator who asked for mirror-first keeps that order.
    let _first = ScopedEnv::set(MIRROR_FIRST_ENV, "1");
    assert_eq!(resolve_unverified(registry).order, vec![1, 2, 3, 0]);
}

/// `{filename}`, bare bases and `{path}` coexist, and the mirror order given
/// in the env var is the order tried.
#[test]
fn candidate_urls_keep_every_template_form_in_the_configured_order() {
    let primary = "https://dl.registry.platformio.org/download/platformio/platform/espressif32/6.5.0/espressif32-6.5.0.tar.gz";
    let mirrors = vec![
        "https://a.example/{path}".to_string(),
        "https://b.example/base/".to_string(),
        "https://c.example/{filename}?raw=1".to_string(),
        "https://d.example/{path}?name={filename}".to_string(),
    ];
    assert_eq!(
        candidate_urls(primary, &mirrors),
        vec![
            primary.to_string(),
            "https://a.example/platformio/platform/espressif32/6.5.0/espressif32-6.5.0.tar.gz"
                .to_string(),
            "https://b.example/base/espressif32-6.5.0.tar.gz".to_string(),
            "https://c.example/espressif32-6.5.0.tar.gz?raw=1".to_string(),
            // A template naming both leaves no literal placeholder behind.
            "https://d.example/platformio/platform/espressif32/6.5.0/espressif32-6.5.0.tar.gz?name=espressif32-6.5.0.tar.gz"
                .to_string(),
        ]
    );
}

#[test]
fn attempt_order_tries_the_primary_first_by_default() {
    assert_eq!(attempt_order(3, false), vec![0, 1, 2]);
    assert_eq!(attempt_order(1, false), vec![0]);
}

/// Mirror-first moves every mirror ahead of the primary, which stays the
/// last resort so a stale mirror can never be the only thing tried.
#[test]
fn attempt_order_tries_mirrors_first_when_requested() {
    assert_eq!(attempt_order(3, true), vec![1, 2, 0]);
    assert_eq!(
        attempt_order(1, true),
        vec![0],
        "no mirrors, nothing to swap"
    );
}

#[tokio::test]
async fn mirror_first_env_follows_the_truthy_convention() {
    let _guard = network_test_guard().await;
    for (value, expected) in [
        ("1", true),
        ("true", true),
        ("TRUE", true),
        ("yes", true),
        (" 1 ", true),
        ("on", true),
        (" ON ", true),
        ("0", false),
        ("", false),
        ("false", false),
        ("FALSE", false),
        ("no", false),
        ("off", false),
        ("2", false),
    ] {
        let _env = MirrorFirstEnv::set(value);
        assert_eq!(
            mirror_first_requested(),
            expected,
            "{MIRROR_FIRST_ENV}={value:?}"
        );
    }
    let _unset = MirrorFirstEnv::unset();
    assert!(!mirror_first_requested(), "unset must keep today's order");
}

/// Mirror-first: a healthy mirror serves the file and the primary is never
/// contacted. The unset case is covered by
/// [`mirrors_are_only_used_after_the_primary_fails`].
#[tokio::test]
async fn mirror_first_serves_from_the_mirror_without_touching_the_primary() {
    let _guard = network_test_guard().await;
    let _env = MirrorFirstEnv::set("1");
    let primary_hits = std::sync::Arc::new(AtomicUsize::new(0));
    let primary = run_constant_server(complete_response(), primary_hits.clone()).await;
    let mirror_hits = std::sync::Arc::new(AtomicUsize::new(0));
    let mirror = run_constant_server(complete_response(), mirror_hits.clone()).await;

    let urls = candidate_urls(
        &format!("http://127.0.0.1:{primary}/f.bin"),
        &[format!("http://127.0.0.1:{mirror}")],
    );
    let bytes = get_from_candidates(
        &test_client(),
        &Candidates::new(urls, mirror_first_requested()),
        FAST_RETRY_TIMING,
    )
    .await
    .expect("the mirror should serve the file");

    assert_eq!(bytes, b"hello");
    assert_eq!(mirror_hits.load(Ordering::SeqCst), 1, "mirror goes first");
    assert_eq!(
        primary_hits.load(Ordering::SeqCst),
        0,
        "a healthy mirror must spare the primary"
    );
}

/// Even when the mirrors lead, the reported failure is still the primary
/// URL's own error with the mirrors named.
#[tokio::test]
async fn mirror_first_still_reports_the_primary_error_when_everything_is_down() {
    let _guard = network_test_guard().await;
    let _env = MirrorFirstEnv::set("1");
    let down = "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
    let primary = run_constant_server(down, std::sync::Arc::new(AtomicUsize::new(0))).await;
    let mirror = run_constant_server(down, std::sync::Arc::new(AtomicUsize::new(0))).await;
    let urls = candidate_urls(
        &format!("http://127.0.0.1:{primary}/f.bin"),
        &[format!("http://127.0.0.1:{mirror}")],
    );

    let err = get_from_candidates(
        &test_client(),
        &Candidates::new(urls, mirror_first_requested()),
        FAST_RETRY_TIMING,
    )
    .await
    .expect_err("everything is down")
    .to_string();

    assert!(err.contains(&format!("127.0.0.1:{primary}")), "{err}");
    assert!(
        err.contains("also tried 1 mirror(s)") && err.contains(&format!("127.0.0.1:{mirror}")),
        "{err}"
    );
}

/// Scoped override of any env var, restored on drop. Holders must also hold
/// [`network_test_guard`]: the env is process-global.
pub(super) struct ScopedEnv(&'static str, Option<String>);

impl ScopedEnv {
    pub(super) fn set(name: &'static str, value: &str) -> Self {
        let scoped = Self(name, std::env::var(name).ok());
        std::env::set_var(name, value);
        scoped
    }

    pub(super) fn unset(name: &'static str) -> Self {
        let scoped = Self(name, std::env::var(name).ok());
        std::env::remove_var(name);
        scoped
    }
}

impl Drop for ScopedEnv {
    fn drop(&mut self) {
        match self.1.take() {
            Some(previous) => std::env::set_var(self.0, previous),
            None => std::env::remove_var(self.0),
        }
    }
}

/// Scoped `FBUILD_DOWNLOAD_MIRROR_FIRST` override, restored on drop. Holders
/// must also hold [`network_test_guard`]: the env is process-global.
struct MirrorFirstEnv(Option<String>);

impl MirrorFirstEnv {
    fn set(value: &str) -> Self {
        let scoped = Self(std::env::var(MIRROR_FIRST_ENV).ok());
        std::env::set_var(MIRROR_FIRST_ENV, value);
        scoped
    }

    fn unset() -> Self {
        let scoped = Self(std::env::var(MIRROR_FIRST_ENV).ok());
        std::env::remove_var(MIRROR_FIRST_ENV);
        scoped
    }
}

impl Drop for MirrorFirstEnv {
    fn drop(&mut self) {
        match self.0.take() {
            Some(previous) => std::env::set_var(MIRROR_FIRST_ENV, previous),
            None => std::env::remove_var(MIRROR_FIRST_ENV),
        }
    }
}

#[tokio::test]
async fn variant_manifest_respects_operator_mirror_opt_out() {
    let _guard = network_test_guard().await;
    let vendor = "https://vendor.example/esp32-3.3.5-libs.tar.xz";
    {
        let _mirrors = ScopedEnv::unset(MIRRORS_ENV);
        assert!(super::manifest_enabled(vendor));
        assert!(!super::manifest_enabled("http://127.0.0.1/libs.tar.xz"));
    }
    for configured in ["", "https://operator.example/"] {
        let _mirrors = ScopedEnv::set(MIRRORS_ENV, configured);
        assert!(!super::manifest_enabled(vendor));
    }
}

/// Index `mirrors[]` steer downloads to a new artifact backend (such as R2)
/// ahead of the shard's embedded bucket URL without rewriting 8,000+ shards
/// (FastLED/fbuild#2239, Decision 5).
#[tokio::test]
async fn index_mirrors_prepend_r2_ahead_of_shard_bucket_without_rewriting_shards() {
    let _guard = network_test_guard().await;
    let _mirrors = ScopedEnv::unset(MIRRORS_ENV);
    let _first = ScopedEnv::unset(MIRROR_FIRST_ENV);
    let vendor = "https://dl.registry.platformio.org/download/fastled/library/FastLED/3.10.0/FastLED-3.10.0.tar.gz";
    let spaces = "https://fbuild.sfo3.digitaloceanspaces.com/fastled/library/FastLED/3.10.0/FastLED-3.10.0.tar.gz";
    let r2_base = "https://pub-7c5c27ede6434441a4ba3cd065938e8c.r2.dev";
    let entry = super::manifest::MirrorEntry {
        id: Some("fastled/library/FastLED/3.10.0/FastLED-3.10.0.tar.gz".into()),
        key: None,
        systems: Vec::new(),
        urls: vec![spaces.to_string(), vendor.to_string()],
        sha256: Some("a".repeat(64)),
        yanked: false,
        slices: None,
    };
    let candidates = resolve_with_mirrors(vendor, Some(&entry), &[r2_base.to_string()]);
    assert_eq!(
        candidates.urls[candidates.order[0]],
        format!("{r2_base}/fastled/library/FastLED/3.10.0/FastLED-3.10.0.tar.gz")
    );
    assert_eq!(candidates.urls[candidates.order[1]], spaces);
    assert_eq!(candidates.urls[candidates.order[2]], vendor);
}

/// Three consecutive failures on a mirror host trip its circuit breaker so
/// subsequent downloads in the same process skip it immediately (Decision 5).
#[tokio::test]
async fn circuit_breaker_skips_mirror_after_three_consecutive_failures() {
    let _guard = network_test_guard().await;
    let down =
        "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
    let bad_hits = std::sync::Arc::new(AtomicUsize::new(0));
    let bad = run_constant_server(down, bad_hits.clone()).await;
    let good_hits = std::sync::Arc::new(AtomicUsize::new(0));
    let good = run_constant_server(complete_response(), good_hits.clone()).await;

    let breaker = MirrorCircuitBreaker::new();
    let single_attempt = RetryTiming {
        max_attempts: 1,
        ..FAST_RETRY_TIMING
    };
    let candidates = Candidates {
        urls: vec![
            format!("http://127.0.0.1:{good}/vendor.bin"),
            format!("http://127.0.0.1:{bad}/mirror.bin"),
        ],
        order: vec![1, 0],
        mirror_sha256: None,
    };
    for _ in 0..CIRCUIT_BREAKER_THRESHOLD {
        let bytes =
            get_from_candidates_with_breaker(&test_client(), &candidates, single_attempt, &breaker)
                .await
                .expect("primary succeeds after bad mirror fails");
        assert_eq!(bytes, b"hello");
    }
    assert_eq!(
        bad_hits.load(Ordering::SeqCst),
        CIRCUIT_BREAKER_THRESHOLD as usize
    );
    // Next fetch skips the tripped mirror host completely (0 new hits on bad).
    let bytes =
        get_from_candidates_with_breaker(&test_client(), &candidates, single_attempt, &breaker)
            .await
            .expect("primary serves without probing tripped mirror");
    assert_eq!(bytes, b"hello");
    assert_eq!(
        bad_hits.load(Ordering::SeqCst),
        CIRCUIT_BREAKER_THRESHOLD as usize
    );
    assert_eq!(
        good_hits.load(Ordering::SeqCst),
        (CIRCUIT_BREAKER_THRESHOLD + 1) as usize
    );
}

/// Verified candidate downloads stream to disk, reject a corrupt mirror, and
/// fail over cleanly to the next healthy mirror (FastLED/fbuild#2239).
#[tokio::test]
async fn download_verified_candidates_fails_over_on_corrupt_or_500_mirror() {
    let _guard = network_test_guard().await;
    let corrupt = "HTTP/1.1 200 OK\r\nContent-Length: 5\r\nConnection: close\r\n\r\nwrong";
    let bad_hits = std::sync::Arc::new(AtomicUsize::new(0));
    let bad = run_constant_server(corrupt, bad_hits.clone()).await;
    let good_hits = std::sync::Arc::new(AtomicUsize::new(0));
    let good = run_constant_server(complete_response(), good_hits.clone()).await;

    let dir = tempfile::TempDir::new().unwrap();
    let breaker = MirrorCircuitBreaker::new();
    let single_attempt = RetryTiming {
        max_attempts: 1,
        ..FAST_RETRY_TIMING
    };
    // sha256("hello")
    let hello_sha = "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824";
    let path = download_verified_candidates_with(
        &test_client(),
        &[
            format!("http://127.0.0.1:{bad}/slice.tar.zst"),
            format!("http://127.0.0.1:{good}/slice.tar.zst"),
        ],
        "slice.tar.zst",
        dir.path(),
        5,
        hello_sha,
        single_attempt,
        &breaker,
    )
    .await
    .expect("second mirror should serve verified bytes");
    assert_eq!(std::fs::read(path.as_path()).unwrap(), b"hello");
    assert_eq!(bad_hits.load(Ordering::SeqCst), 1);
    assert_eq!(good_hits.load(Ordering::SeqCst), 1);
}

#[test]
fn tripped_last_keeps_order_within_groups() {
    let order = tripped_last(vec![3, 1, 4, 2, 5], |n| n % 2 == 1);
    assert_eq!(order, vec![4, 2, 3, 1, 5]);
    // All tripped: every candidate is still probed in original order.
    assert_eq!(tripped_last(vec![1, 3], |_| true), vec![1, 3]);
}

fn trip(breaker: &MirrorCircuitBreaker, url: &str) {
    for _ in 0..CIRCUIT_BREAKER_THRESHOLD {
        breaker.record_failure(url);
    }
    assert!(breaker.is_tripped(url));
}

/// #2263: a tripped mirror is retried as a last resort when the vendor and
/// every untripped candidate fail, in both buffered and streaming loops.
#[tokio::test]
async fn tripped_mirror_is_last_resort_when_vendor_fails() {
    let _guard = network_test_guard().await;
    let down = "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
    let vendor = run_constant_server(down, std::sync::Arc::new(AtomicUsize::new(0))).await;
    let mirror_hits = std::sync::Arc::new(AtomicUsize::new(0));
    let mirror = run_constant_server(complete_response(), mirror_hits.clone()).await;
    let candidates = Candidates {
        urls: vec![
            format!("http://127.0.0.1:{vendor}/vendor.bin"),
            format!("http://127.0.0.1:{mirror}/mirror.bin"),
        ],
        order: vec![0, 1],
        mirror_sha256: None,
    };
    let breaker = MirrorCircuitBreaker::with_cooldown(Duration::from_secs(600));
    let timing = RetryTiming {
        max_attempts: 1,
        ..FAST_RETRY_TIMING
    };
    trip(&breaker, &candidates.urls[1]);
    let bytes = get_from_candidates_with_breaker(&test_client(), &candidates, timing, &breaker)
        .await
        .expect("tripped mirror must be probed after the vendor fails");
    assert_eq!(bytes, b"hello");

    trip(&breaker, &candidates.urls[1]);
    let tmp = tempfile::tempdir().unwrap();
    download_from_candidates_with_breaker(
        &test_client(),
        &candidates,
        tmp.path(),
        &mut |_p: &DownloadProgress| {},
        timing,
        &breaker,
    )
    .await
    .expect("streaming loop must also fall back to the tripped mirror");
    assert_eq!(
        std::fs::read(tmp.path().join("vendor.bin")).unwrap(),
        b"hello"
    );
    assert_eq!(mirror_hits.load(Ordering::SeqCst), 2);
}

/// #2263: verified (slice) downloads try untripped candidates first, then
/// fall back to a tripped one instead of failing.
#[tokio::test]
async fn verified_download_falls_back_to_tripped_candidate() {
    use sha2::{Digest, Sha256};
    let _guard = network_test_guard().await;
    let missing = "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
    let bad_hits = std::sync::Arc::new(AtomicUsize::new(0));
    let bad = run_constant_server(missing, bad_hits.clone()).await;
    let good_hits = std::sync::Arc::new(AtomicUsize::new(0));
    let good = run_constant_server(complete_response(), good_hits.clone()).await;
    let good_url = format!("http://127.0.0.1:{good}/s.bin");
    let breaker = MirrorCircuitBreaker::with_cooldown(Duration::from_secs(600));
    trip(&breaker, &good_url);
    let tmp = tempfile::tempdir().unwrap();
    let sha = format!("{:x}", Sha256::digest(b"hello"));
    let path = download_verified_candidates_with(
        &test_client(),
        &[good_url, format!("http://127.0.0.1:{bad}/s.bin")],
        "s.bin",
        tmp.path(),
        5,
        &sha,
        RetryTiming {
            max_attempts: 1,
            ..FAST_RETRY_TIMING
        },
        &breaker,
    )
    .await
    .expect("tripped candidate is the last resort");
    assert_eq!(std::fs::read(path.as_path()).unwrap(), b"hello");
    assert_eq!(bad_hits.load(Ordering::SeqCst), 1, "untripped tried first");
    assert_eq!(good_hits.load(Ordering::SeqCst), 1);
}

/// #2263: whole-bundle downloads honour `FBUILD_DOWNLOAD_MIRRORS` even though
/// it disables manifest lookup, keeping the vendor URL as a candidate.
#[tokio::test]
async fn whole_bundle_urls_apply_operator_mirrors() {
    let _guard = network_test_guard().await;
    let vendor = "https://github.com/espressif/esp32-arduino-libs/releases/download/x/libs.zip";
    let selected = crate::variants::Selection {
        url: vendor.to_string(),
        fallback_urls: Vec::new(),
        slice: None,
        chip: None,
        checksum: None,
    };
    {
        let _unset = ScopedEnv::unset(MIRRORS_ENV);
        assert_eq!(
            crate::variants::whole_download_urls(&selected),
            vec![vendor.to_string()]
        );
    }
    let _mirrors = ScopedEnv::set(MIRRORS_ENV, "https://operator.example/{filename}");
    let _first = ScopedEnv::set(MIRROR_FIRST_ENV, "1");
    let urls = crate::variants::whole_download_urls(&selected);
    assert_eq!(
        urls,
        vec![
            "https://operator.example/libs.zip".to_string(),
            vendor.to_string()
        ]
    );
}

/// #2263: the last untripped candidate keeps the full retry budget when only
/// tripped last-resort candidates follow it.
#[test]
fn last_untripped_candidate_keeps_full_retry_budget() {
    use super::mirrors::uses_fast_failover;
    // [healthy, tripped]: healthy gets full budget, tripped (last) too.
    assert!(!uses_fast_failover(0, 2, 1));
    assert!(!uses_fast_failover(1, 2, 1));
    // [a, b, tripped]: a fails over fast, b keeps full budget.
    assert!(uses_fast_failover(0, 3, 2));
    assert!(!uses_fast_failover(1, 3, 2));
    // All untripped / all tripped: only the final candidate is full.
    assert!(uses_fast_failover(0, 2, 2));
    assert!(uses_fast_failover(0, 2, 0));
    assert!(!uses_fast_failover(1, 2, 0));
}
