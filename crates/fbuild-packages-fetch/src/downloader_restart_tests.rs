//! Resume-ignored restarts must not read as progress.
//!
//! FastLED/fbuild#2551: a 477 MB archive on a slow self-hosted slot lost its
//! connection and the ranged retry was answered with a whole body from zero.
//! The partial bytes had to be discarded — they were the wrong prefix — and the
//! retry loop counted the re-arriving bytes as forward progress, so the
//! no-progress budget never fired and the body could be re-fetched up to
//! `MAX_TOTAL_ATTEMPTS` times.

use super::tests::{FAST_RETRY_TIMING, network_test_guard, test_client};
use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};

/// Body for these tests: long enough to span several growing prefixes.
const RESTART_BODY: &[u8] = &[b'r'; 2000];

/// A server that never honors `Range` and reaches `grow_by` bytes further on
/// every request, so the byte count on disk keeps rising.
///
/// Each request announces the whole body and hangs up after
/// `first_len + grow_by * (request - 1)` bytes. Rising progress is exactly what
/// used to license another attempt however much was discarded.
async fn run_restarting_server(
    body: &'static [u8],
    first_len: usize,
    grow_by: usize,
    request_count: std::sync::Arc<AtomicUsize>,
) -> u16 {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();

    tokio::spawn(async move {
        let _ = ready_tx.send(());
        loop {
            let (mut stream, _) = match listener.accept().await {
                Ok(pair) => pair,
                Err(_) => break,
            };
            let request = request_count.fetch_add(1, Ordering::SeqCst) + 1;
            let mut buf = [0u8; 2048];
            let _ = stream.read(&mut buf).await;

            // Announced as complete, delivered short: a dropped connection.
            let announced = body.len();
            let delivered = (first_len + grow_by * (request - 1)).min(announced);
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nAccept-Ranges: bytes\r\n\r\n",
                announced
            );
            let _ = stream.write_all(head.as_bytes()).await;
            let _ = stream.write_all(&body[..delivered]).await;
            let _ = stream.shutdown().await;
        }
    });
    ready_rx.await.expect("restarting test server should start");
    port
}

/// A restart that keeps "progressing" must still be bounded by the no-progress
/// budget.
///
/// Every attempt lands further than the last, so a byte count alone reads as
/// progress — while the transfer restarted from zero each time and threw away
/// everything it had. Without the restart accounting this ran to
/// `MAX_TOTAL_ATTEMPTS` (40) requests.
#[tokio::test]
async fn a_resume_ignored_restart_is_not_progress() {
    let _guard = network_test_guard().await;
    let request_count = std::sync::Arc::new(AtomicUsize::new(0));
    let port = run_restarting_server(RESTART_BODY, 100, 100, request_count.clone()).await;
    let url = format!("http://127.0.0.1:{port}/file");
    let temp = tempfile::TempDir::new().unwrap();
    let mut progress = |_p: &DownloadProgress| {};

    let error = download_file_with_progress_timed(
        &test_client(),
        &url,
        temp.path(),
        &mut progress,
        FAST_RETRY_TIMING,
    )
    .await
    .expect_err("a server that never honors Range must fail, not re-fetch forever");

    let message = error.to_string();
    assert!(
        message.contains("ignored the Range request"),
        "the failure must name the ignored range so the origin is actionable: {message}"
    );
    // One attempt makes real progress (0 -> 100), then every later attempt
    // discards what is on disk and re-downloads from zero. The stall budget is
    // spent by those restarts instead of being refilled by the rising bytes.
    assert_eq!(
        request_count.load(Ordering::SeqCst),
        6,
        "a restart must count as a no-progress attempt, not as progress"
    );
    assert!(
        !temp.path().join("file").exists(),
        "no truncated archive may be left at the destination"
    );
    assert!(
        !temp.path().join("file.part").exists(),
        "the part file must be cleaned up on hard failure"
    );
}

/// The first restart is legal and must still finish: a server that ignores
/// `Range` once, then delivers the whole body, is a normal download.
#[tokio::test]
async fn a_restart_that_completes_still_finishes_the_file() {
    let _guard = network_test_guard().await;
    let request_count = std::sync::Arc::new(AtomicUsize::new(0));
    // 400 bytes, starting at 100 and growing by 100: the fourth request
    // announces and delivers the whole body.
    let body = &RESTART_BODY[..400];
    let port = run_restarting_server(body, 100, 100, request_count.clone()).await;
    let url = format!("http://127.0.0.1:{port}/file");
    let temp = tempfile::TempDir::new().unwrap();
    let mut progress = |_p: &DownloadProgress| {};

    download_file_with_progress_timed(
        &test_client(),
        &url,
        temp.path(),
        &mut progress,
        FAST_RETRY_TIMING,
    )
    .await
    .expect("a restart that ends in a complete body should succeed");

    assert_eq!(
        std::fs::read(temp.path().join("file")).unwrap(),
        body,
        "the finished file must be byte-identical to the source"
    );
    assert_eq!(
        request_count.load(Ordering::SeqCst),
        4,
        "three short attempts plus the one that delivered the body"
    );
    assert!(
        !temp.path().join("file.part").exists(),
        "the part file must be renamed away, not left behind"
    );
}
