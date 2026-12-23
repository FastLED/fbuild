//! Bounded blocking HTTP GET with retry and backoff for FastLED/boards USB
//! registry artifacts (`_meta.json`, `usb-profiles.json`,
//! `usb-vids.proto.zstd`, `usb-ids.json`).
//!
//! GitHub Pages intermittently drops or truncates responses during high
//! concurrency CI bursts (`error decoding response body`, 5xx, connection
//! resets; FastLED/fbuild#2567). Retrying transient transport, body-decode,
//! and status failures with short exponential backoff and a strict wall-clock
//! cap recovers cleanly without stalling offline or unreachable hosts.

use std::sync::{Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant};

/// Bounded retry budget for fetching small FastLED/boards registry files.
#[derive(Clone, Copy, Debug)]
pub(crate) struct RetryPolicy {
    /// Total attempts including the initial request.
    pub(crate) max_attempts: usize,
    /// Backoff delays after failed attempts `1..max_attempts`.
    /// Attempts beyond the end repeat the last entry.
    pub(crate) backoffs: &'static [Duration],
    /// Per-attempt total HTTP timeout passed to `crate::http::blocking_client`.
    pub(crate) per_attempt_timeout: Duration,
    /// Hard wall-clock ceiling across all attempts and backoff sleeps.
    pub(crate) max_total_duration: Duration,
}

impl RetryPolicy {
    pub(crate) fn backoff_for_attempt(&self, attempt: usize) -> Duration {
        if self.backoffs.is_empty() {
            return Duration::ZERO;
        }
        let idx = attempt.saturating_sub(1).min(self.backoffs.len() - 1);
        self.backoffs[idx]
    }
}

/// Production retry policy for FastLED/boards USB metadata and profile fetches.
///
/// Up to 4 attempts (1 initial + 3 retries) with 250 ms / 500 ms / 1000 ms
/// backoff (1.75 s total sleep), a 10 s per-attempt timeout, and a 20 s
/// overall wall-clock cap so offline or blackholed hosts fail cleanly without
/// stalling daemon startup.
pub(crate) const USB_FETCH_RETRY_POLICY: RetryPolicy = RetryPolicy {
    max_attempts: 4,
    backoffs: &[
        Duration::from_millis(250),
        Duration::from_millis(500),
        Duration::from_millis(1_000),
    ],
    per_attempt_timeout: Duration::from_secs(10),
    max_total_duration: Duration::from_secs(20),
};

enum AttemptError {
    Retryable(String),
    Permanent(String),
}

pub(crate) fn fetch_bytes_with_policy(
    client: &reqwest::blocking::Client,
    url: &str,
    policy: RetryPolicy,
) -> Result<Vec<u8>, String> {
    let max_attempts = policy.max_attempts.max(1);
    let started = Instant::now();

    for attempt in 1..=max_attempts {
        match fetch_bytes_once(client, url) {
            Ok(bytes) => return Ok(bytes),
            Err(AttemptError::Permanent(error)) => return Err(error),
            Err(AttemptError::Retryable(error)) => {
                if attempt >= max_attempts {
                    return Err(error);
                }
                let elapsed = started.elapsed();
                if elapsed >= policy.max_total_duration {
                    return Err(error);
                }
                let remaining = policy.max_total_duration.saturating_sub(elapsed);
                let delay = policy.backoff_for_attempt(attempt);
                if delay >= remaining {
                    return Err(error);
                }
                tracing::debug!(
                    url,
                    attempt,
                    max_attempts,
                    delay_ms = delay.as_millis() as u64,
                    error = %error,
                    "transient USB registry fetch error; retrying"
                );
                wait_backoff(delay);
            }
        }
    }

    Err(format!("GET {url}: retry budget exhausted"))
}

fn fetch_bytes_once(
    client: &reqwest::blocking::Client,
    url: &str,
) -> Result<Vec<u8>, AttemptError> {
    let response = client
        .get(url)
        .send()
        .map_err(|error| classify_reqwest_error(format!("GET {url}: {error}"), &error))?;
    let status = response.status();
    if !status.is_success() {
        let message = format!("GET {url}: HTTP {status}");
        return Err(if is_retryable_status(status) {
            AttemptError::Retryable(message)
        } else {
            AttemptError::Permanent(message)
        });
    }
    response
        .bytes()
        .map(|bytes| bytes.to_vec())
        .map_err(|error| classify_reqwest_error(format!("read {url}: {error}"), &error))
}

fn classify_reqwest_error(message: String, error: &reqwest::Error) -> AttemptError {
    if is_transient_reqwest_error(error) {
        AttemptError::Retryable(message)
    } else {
        AttemptError::Permanent(message)
    }
}

/// 5xx is transient by definition; 429 and 408 explicitly ask for a retry.
/// Undefined >=500 CDN statuses also retry; deterministic 4xx fail fast.
pub(crate) fn is_retryable_status(status: reqwest::StatusCode) -> bool {
    status.as_u16() >= 500
        || status == reqwest::StatusCode::TOO_MANY_REQUESTS
        || status == reqwest::StatusCode::REQUEST_TIMEOUT
}

fn is_transient_reqwest_error(error: &reqwest::Error) -> bool {
    if error.is_builder() || error.is_redirect() {
        return false;
    }
    if let Some(status) = error.status() {
        return is_retryable_status(status);
    }
    true
}

/// Bounded blocking wait on an OS thread without touching `std::thread::sleep`
/// (which is banned workspace-wide by `ban_std_thread_sleep`) or the calling
/// thread's park token.
fn wait_backoff(duration: Duration) {
    if duration.is_zero() {
        return;
    }
    let lock = Mutex::new(());
    let cvar = Condvar::new();
    let deadline = Instant::now() + duration;
    let mut guard = lock.lock().unwrap_or_else(PoisonError::into_inner);
    while let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
        let (next_guard, result) = cvar
            .wait_timeout(guard, remaining)
            .unwrap_or_else(PoisonError::into_inner);
        guard = next_guard;
        if result.timed_out() {
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    const FAST_POLICY: RetryPolicy = RetryPolicy {
        max_attempts: 3,
        backoffs: &[Duration::from_millis(10), Duration::from_millis(20)],
        per_attempt_timeout: Duration::from_secs(2),
        max_total_duration: Duration::from_secs(5),
    };

    enum ScriptedResponse {
        Ok(&'static [u8]),
        TruncatedBody,
        DropImmediately,
        Status(u16, &'static str),
    }

    fn spawn_scripted_server(
        responses: Vec<ScriptedResponse>,
    ) -> (std::net::SocketAddr, std::thread::JoinHandle<usize>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = std::thread::spawn(move || {
            let mut served = 0;
            for step in responses {
                let (mut stream, _) = listener.accept().unwrap();
                let mut req = [0_u8; 1024];
                let _ = stream.read(&mut req);
                served += 1;
                match step {
                    ScriptedResponse::Ok(body) => {
                        let head = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = stream.write_all(head.as_bytes());
                        let _ = stream.write_all(body);
                        let _ = stream.flush();
                    }
                    ScriptedResponse::TruncatedBody => {
                        // Announce 256 bytes and close after 12 so reqwest
                        // returns `error decoding response body`.
                        let _ = stream.write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Length: 256\r\nConnection: close\r\n\r\n{\"partial\":1",
                        );
                        let _ = stream.flush();
                    }
                    ScriptedResponse::DropImmediately => {
                        // Drop socket without sending any response bytes.
                    }
                    ScriptedResponse::Status(code, reason) => {
                        let head = format!(
                            "HTTP/1.1 {code} {reason}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        );
                        let _ = stream.write_all(head.as_bytes());
                        let _ = stream.flush();
                    }
                }
            }
            served
        });
        (addr, handle)
    }

    #[test]
    fn production_policy_is_bounded_for_startup() {
        const {
            assert!(USB_FETCH_RETRY_POLICY.max_attempts >= 3);
            assert!(USB_FETCH_RETRY_POLICY.max_total_duration.as_secs() <= 30);
        }
        let total_sleep: Duration = (1..USB_FETCH_RETRY_POLICY.max_attempts)
            .map(|attempt| USB_FETCH_RETRY_POLICY.backoff_for_attempt(attempt))
            .sum();
        assert!(
            total_sleep <= Duration::from_secs(5),
            "total backoff sleep should stay short for offline startup: {total_sleep:?}"
        );
    }

    #[test]
    fn retries_truncated_body_decode_error_and_succeeds() {
        let (addr, server) = spawn_scripted_server(vec![
            ScriptedResponse::TruncatedBody,
            ScriptedResponse::Ok(b"verified-payload"),
        ]);
        let client = crate::http::blocking_client(FAST_POLICY.per_attempt_timeout);
        let bytes =
            fetch_bytes_with_policy(&client, &format!("http://{addr}/artifact"), FAST_POLICY)
                .unwrap();
        assert_eq!(bytes, b"verified-payload");
        assert_eq!(server.join().unwrap(), 2);
    }

    #[test]
    fn retries_transient_503_and_connection_drop_and_succeeds() {
        let (addr, server) = spawn_scripted_server(vec![
            ScriptedResponse::DropImmediately,
            ScriptedResponse::Status(503, "Service Unavailable"),
            ScriptedResponse::Ok(b"recovered"),
        ]);
        let client = crate::http::blocking_client(FAST_POLICY.per_attempt_timeout);
        let bytes =
            fetch_bytes_with_policy(&client, &format!("http://{addr}/artifact"), FAST_POLICY)
                .unwrap();
        assert_eq!(bytes, b"recovered");
        assert_eq!(server.join().unwrap(), 3);
    }

    #[test]
    fn permanent_404_fails_fast_without_retrying() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut req = [0_u8; 1024];
            let _ = stream.read(&mut req);
            stream
                .write_all(
                    b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                )
                .unwrap();
            stream.flush().unwrap();
            listener.set_nonblocking(true).unwrap();
            let deadline = Instant::now() + Duration::from_millis(120);
            let mut extra = 0;
            while Instant::now() < deadline {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        extra += 1;
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        wait_backoff(Duration::from_millis(10));
                    }
                    Err(error) => panic!("accept failed: {error}"),
                }
            }
            extra
        });

        let client = crate::http::blocking_client(FAST_POLICY.per_attempt_timeout);
        let err = fetch_bytes_with_policy(&client, &format!("http://{addr}/missing"), FAST_POLICY)
            .unwrap_err();
        assert!(err.contains("404"), "unexpected error: {err}");
        assert_eq!(server.join().unwrap(), 0, "404 must not trigger retries");
    }

    #[test]
    fn persistent_truncated_body_exhausts_retry_budget_cleanly() {
        let (addr, server) = spawn_scripted_server(vec![
            ScriptedResponse::TruncatedBody,
            ScriptedResponse::TruncatedBody,
            ScriptedResponse::TruncatedBody,
        ]);
        let client = crate::http::blocking_client(FAST_POLICY.per_attempt_timeout);
        let err = fetch_bytes_with_policy(&client, &format!("http://{addr}/broken"), FAST_POLICY)
            .unwrap_err();
        assert!(
            err.contains("error decoding response body"),
            "expected reqwest body-decode error, got: {err}"
        );
        assert_eq!(server.join().unwrap(), FAST_POLICY.max_attempts);
    }

    #[test]
    fn total_duration_budget_stops_retries_before_max_attempts() {
        const TIGHT_POLICY: RetryPolicy = RetryPolicy {
            max_attempts: 5,
            backoffs: &[Duration::from_millis(200)],
            per_attempt_timeout: Duration::from_secs(2),
            max_total_duration: Duration::from_millis(50),
        };
        let (addr, server) = spawn_scripted_server(vec![ScriptedResponse::TruncatedBody]);
        let client = crate::http::blocking_client(TIGHT_POLICY.per_attempt_timeout);
        let err = fetch_bytes_with_policy(&client, &format!("http://{addr}/tight"), TIGHT_POLICY)
            .unwrap_err();
        assert!(err.contains("error decoding response body"), "{err}");
        assert_eq!(
            server.join().unwrap(),
            1,
            "must stop when backoff exceeds remaining total budget"
        );
    }
}
