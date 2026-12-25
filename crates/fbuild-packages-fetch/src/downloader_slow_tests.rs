//! Slow and stalled transfers (FastLED/fbuild#2551).
//!
//! The shared HTTP client limits a whole request to 300 s. A 477 MB archive at
//! 1 MB/s was therefore cut every five minutes, and its server ignores `Range`,
//! so each attempt began again from zero and the download never finished.

use super::tests::{FAST_RETRY_TIMING, network_test_guard, test_client};
use super::*;
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

const BODY: &[u8] = &[b's'; 40_000];
const HALF: usize = BODY.len() / 2;

/// How the server treats the first request, which it never completes in the
/// stalling cases.
#[derive(Clone, Copy)]
enum First {
    /// The whole body in small steady pieces, with no length and no `Range`
    /// support, like a GitHub source archive.
    Steady { pieces: usize, pause: Duration },
    /// Half the body, then nothing while the connection stays open.
    Silent,
    /// Half the body, then single bytes that never add up to a download.
    Trickle,
}

/// Start the server; the returned list collects each request's `Range` value.
async fn serve(first: First) -> (String, Arc<Mutex<Vec<Option<String>>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/file", listener.local_addr().unwrap());
    let ranges = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&ranges);
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let seen = Arc::clone(&seen);
            tokio::spawn(async move {
                let range = read_range(&mut stream).await;
                let is_first = {
                    let mut seen = seen.lock().unwrap();
                    seen.push(range.clone());
                    seen.len() == 1
                };
                // The client hanging up mid-body is what several cases expect.
                let _ = answer(&mut stream, first, is_first, range).await;
            });
        }
    });
    (url, ranges)
}

async fn read_range(stream: &mut TcpStream) -> Option<String> {
    let mut request = Vec::new();
    let mut buffer = [0u8; 1024];
    while !request.windows(4).any(|end| end == b"\r\n\r\n") {
        match stream.read(&mut buffer).await {
            Ok(read) if read > 0 => request.extend_from_slice(&buffer[..read]),
            _ => break,
        }
    }
    String::from_utf8_lossy(&request).lines().find_map(|line| {
        line.to_lowercase()
            .strip_prefix("range: ")
            .map(String::from)
    })
}

async fn answer(
    stream: &mut TcpStream,
    first: First,
    is_first: bool,
    range: Option<String>,
) -> std::io::Result<()> {
    if let First::Steady { pieces, pause } = first {
        stream
            .write_all(b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n")
            .await?;
        for piece in BODY.chunks(BODY.len().div_ceil(pieces)) {
            stream.write_all(piece).await?;
            tokio::time::sleep(pause).await;
        }
        return stream.shutdown().await;
    }
    if is_first {
        let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", BODY.len());
        stream.write_all(head.as_bytes()).await?;
        stream.write_all(&BODY[..HALF]).await?;
        loop {
            tokio::time::sleep(Duration::from_millis(20)).await;
            if matches!(first, First::Trickle) {
                stream.write_all(b"s").await?;
            }
        }
    }
    let start = range
        .and_then(|value| {
            value
                .strip_prefix("bytes=")?
                .strip_suffix('-')?
                .parse::<usize>()
                .ok()
        })
        .unwrap_or(0);
    let head = format!(
        "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{}/{}\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n",
        BODY.len() - 1,
        BODY.len(),
        BODY.len() - start
    );
    stream.write_all(head.as_bytes()).await?;
    stream.write_all(&BODY[start..]).await?;
    stream.shutdown().await
}

async fn download(client: &reqwest::Client, url: &str, timing: RetryTiming) -> Result<Vec<u8>> {
    let temp = tempfile::TempDir::new().unwrap();
    let mut progress = |_p: &DownloadProgress| {};
    download_file_with_progress_timed(client, url, temp.path(), &mut progress, timing).await?;
    Ok(std::fs::read(temp.path().join("file")).unwrap())
}

/// A transfer that keeps moving is not cut off for taking longer than the
/// client's limit on a whole request.
#[tokio::test]
async fn a_steady_transfer_may_outlast_the_client_timeout() {
    let _guard = network_test_guard().await;
    let (url, ranges) = serve(First::Steady {
        pieces: 10,
        pause: Duration::from_millis(100),
    })
    .await;
    let client = fbuild_core::http::client_with_timeout(Duration::from_millis(300));
    let timing = RetryTiming {
        chunk_read_timeout: Duration::from_secs(30),
        ..FAST_RETRY_TIMING
    };

    let body = download(&client, &url, timing).await.unwrap();

    assert!(body == BODY, "the file must match what the server sent");
    assert_eq!(ranges.lock().unwrap().len(), 1, "one request is enough");
}

async fn assert_resumes_after(first: First) {
    let _guard = network_test_guard().await;
    let (url, ranges) = serve(first).await;
    let timing = RetryTiming {
        chunk_read_timeout: Duration::from_millis(500),
        min_window_bytes: 1_000,
        ..FAST_RETRY_TIMING
    };

    let body = tokio::time::timeout(
        Duration::from_secs(60),
        download(&test_client(), &url, timing),
    )
    .await
    .expect("a stalled transfer must be abandoned, not waited for")
    .unwrap();

    assert!(body == BODY, "the resumed file must match the original");
    let ranges = ranges.lock().unwrap();
    let resumed_from = ranges[1]
        .as_deref()
        .and_then(|range| range.strip_prefix("bytes="))
        .and_then(|range| range.strip_suffix('-'))
        .and_then(|start| start.parse::<usize>().ok())
        .expect("the second request must ask for the rest only");
    assert!(resumed_from >= HALF, "resumed from {resumed_from}");
}

#[tokio::test]
async fn a_silent_connection_is_resumed_from_where_it_stopped() {
    assert_resumes_after(First::Silent).await;
}

#[tokio::test]
async fn a_trickling_connection_is_resumed_from_where_it_stopped() {
    assert_resumes_after(First::Trickle).await;
}

/// Only a mirror with another one behind it keeps the client's own limit.
#[test]
fn a_mirror_with_a_fallback_keeps_the_client_limit() {
    let production = RetryTiming::PRODUCTION;
    assert!(production.transfer_limit > Some(http::DEFAULT_TIMEOUT));
    assert_eq!(production.fast_failover().transfer_limit, None);
}

/// Collects what the downloader logs. The daemon's liveness counter moves on
/// these events and on nothing else, so they decide whether the CLI calls a
/// download hung (FastLED/fbuild#2646).
#[derive(Clone, Default)]
struct Logged(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Logged {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Logged {
    fn capture() -> (Self, tracing::subscriber::DefaultGuard) {
        let logged = Self::default();
        let writer = logged.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .finish();
        (logged, tracing::subscriber::set_default(subscriber))
    }

    fn progress_lines(&self) -> Vec<String> {
        String::from_utf8_lossy(&self.0.lock().unwrap())
            .lines()
            .filter(|line| line.contains("downloading file:"))
            .map(String::from)
            .collect()
    }
}

/// A slow download without a known length, like a GitHub source archive, keeps
/// logging, so the CLI's stall window starts anew while bytes arrive.
#[tokio::test]
async fn a_slow_download_logs_its_progress() {
    let _guard = network_test_guard().await;
    let (logged, _subscriber) = Logged::capture();
    let (url, _) = serve(First::Steady {
        pieces: 10,
        pause: Duration::from_millis(100),
    })
    .await;
    let timing = RetryTiming {
        chunk_read_timeout: Duration::from_secs(30),
        report_interval: Duration::from_millis(150),
        ..FAST_RETRY_TIMING
    };

    download(&test_client(), &url, timing).await.unwrap();

    let lines = logged.progress_lines();
    assert!(lines.len() >= 2, "progress must be logged, got {lines:?}");
}

/// Time passing is not progress: a connection that stands still logs nothing,
/// so a real hang still runs into the stall window.
#[tokio::test]
async fn a_download_that_stands_still_logs_nothing() {
    let _guard = network_test_guard().await;
    let (logged, _subscriber) = Logged::capture();
    let (url, _) = serve(First::Silent).await;
    let timing = RetryTiming {
        chunk_read_timeout: Duration::from_secs(120),
        report_interval: Duration::ZERO,
        ..FAST_RETRY_TIMING
    };
    let client = test_client();
    let standstill = async {
        let half = format!("({HALF} bytes)");
        while !logged
            .progress_lines()
            .iter()
            .any(|line| line.contains(&half))
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let before = logged.progress_lines().len();
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert_eq!(logged.progress_lines().len(), before);
    };

    tokio::select! {
        done = download(&client, &url, timing) => panic!("must stand still, got {done:?}"),
        outcome = tokio::time::timeout(Duration::from_secs(30), standstill) => {
            outcome.expect("the first half must be logged");
        }
    }
}
