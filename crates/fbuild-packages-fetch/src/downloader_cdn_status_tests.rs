//! The undefined-6xx status class (FastLED/fbuild#2230).
//!
//! Split from `downloader_tests.rs`, which is at the workspace's 1000-LOC
//! limit. Measured evidence for the class: the 2026-12-01
//! `Build Comparison Benchmark` nightly (run 46617135727) died after 2 h 22 m
//! because one GitHub release download answered `HTTP 618 <unknown status
//! code>` and the downloader called it "not retryable" after ONE attempt. The
//! same URL answered `200` before and after that run, and PlatformIO's own
//! installer retried five times through the same window and finished. A CDN
//! origin/storage hiccup must therefore get the normal bounded retry budget.

use super::tests::{
    FAST_RETRY_TIMING, complete_response, network_test_guard, run_flaky_server, test_client,
};
use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};

/// Reason phrase GitHub's CDN actually sends (the status text is part of the
/// wire response, and `StatusCode`'s own rendering is "618 <unknown status code>").
const CDN_618: &str =
    "HTTP/1.1 618 <unknown status code>\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";

fn status_of(code: u16) -> reqwest::StatusCode {
    reqwest::StatusCode::from_u16(code).unwrap_or_else(|_| panic!("{code} is a valid status"))
}

#[test]
fn undefined_6xx_statuses_are_retryable_and_4xx_are_not() {
    for code in [600_u16, 618, 999] {
        assert!(
            is_retryable_status(status_of(code)),
            "HTTP {code} is undefined, so it cannot mean the request was wrong"
        );
    }
    // The classes that were retryable before must stay that way.
    for code in [500_u16, 503, 599, 408, 429] {
        assert!(is_retryable_status(status_of(code)), "HTTP {code}");
    }
    // ...and a deterministic 4xx still fails fast.
    for code in [400_u16, 403, 404, 410, 451] {
        assert!(!is_retryable_status(status_of(code)), "HTTP {code}");
    }
}

/// The measurement, end to end: two 618s then the real body.
#[tokio::test]
async fn get_with_retry_survives_a_cdn_618() {
    let _guard = network_test_guard().await;
    let responses = std::sync::Arc::new(std::sync::Mutex::new(vec![
        CDN_618,
        CDN_618,
        complete_response(),
    ]));
    let request_count = std::sync::Arc::new(AtomicUsize::new(0));
    let port = run_flaky_server(responses, request_count.clone()).await;
    let url = format!("http://127.0.0.1:{port}/platform-espressif32.zip");
    let bytes = get_with_retry_timed(&test_client(), &url, FAST_RETRY_TIMING)
        .await
        .expect("618 then 618 then 200 must succeed");
    assert_eq!(bytes, b"hello");
    assert_eq!(request_count.load(Ordering::SeqCst), 3);
}

/// A 618 that never clears still ends in the bounded retry budget, and the
/// error says how many attempts it spent (so CI can tell "retried 5x" from
/// "never retried").
#[tokio::test]
async fn a_persistent_618_reports_the_full_retry_budget() {
    let _guard = network_test_guard().await;
    let responses = std::sync::Arc::new(std::sync::Mutex::new(vec![CDN_618; 5]));
    let request_count = std::sync::Arc::new(AtomicUsize::new(0));
    let port = run_flaky_server(responses, request_count.clone()).await;
    let url = format!("http://127.0.0.1:{port}/x.zip");
    let message = get_with_retry_timed(&test_client(), &url, FAST_RETRY_TIMING)
        .await
        .expect_err("five 618s exhaust the budget")
        .to_string();
    assert!(message.contains("HTTP 618"), "{message}");
    assert!(message.contains("after 5 attempts over"), "{message}");
    assert_eq!(request_count.load(Ordering::SeqCst), 5);
}
