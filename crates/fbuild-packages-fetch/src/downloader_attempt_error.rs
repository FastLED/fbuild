//! Per-attempt download failure classification: retryable statuses,
//! `Retry-After`, and the PlatformIO registry UA-gate hint.

use super::*;

#[derive(Debug)]
pub(super) enum DownloadAttemptError {
    Request(reqwest::Error),
    /// A non-2xx answer, with the server's `Retry-After` when it sent one and
    /// the lowercased host that actually answered.
    ///
    /// The host is the *responding* one, not the requested one: reqwest
    /// follows redirects by default and the PlatformIO registry 302s to a CDN,
    /// so blaming the requested URL would misattribute a CDN's 403 to the
    /// registry's User-Agent gate.
    HttpStatus(reqwest::StatusCode, Option<Duration>, Option<String>),
    Body(reqwest::Error),
    BodyStalled {
        filename: String,
    },
    /// The server accepted the request but never sent response headers.
    NoResponse,
    /// Bytes kept arriving, but too few to be a working transfer.
    BodyTooSlow {
        got: u64,
        waited: Duration,
    },
    /// The part file on disk could not be opened, written, or flushed.
    PartFile {
        path: String,
        error: String,
    },
    /// The body ended before the announced length — a dropped connection that
    /// happened to land on a chunk boundary (FastLED/fbuild#1370).
    BodyTruncated {
        got: u64,
        expected: u64,
    },
    /// The body exceeded the caller's hard upper bound (`expected_size`).
    BodyTooLarge {
        got: u64,
        limit: u64,
    },
}

/// 5xx is transient by definition; 429 and 408 explicitly ask for a retry.
/// Every other 4xx is deterministic and fails fast.
///
/// The 6xx range is undefined in HTTP (RFC 9110), and GitHub's release CDN
/// answers `618` from it during a transient origin failure (#2230): anything
/// at or above 500 gets the bounded retry budget, only 4xx fails fast.
pub(super) fn is_retryable_status(status: reqwest::StatusCode) -> bool {
    status.as_u16() >= 500
        || status == reqwest::StatusCode::TOO_MANY_REQUESTS
        || status == reqwest::StatusCode::REQUEST_TIMEOUT
}

/// `Retry-After` as a delay. Only the delta-seconds form is understood; an
/// HTTP-date (or garbage) is ignored and the normal backoff applies.
pub(super) fn retry_after(headers: &reqwest::header::HeaderMap) -> Option<Duration> {
    let secs = headers
        .get(reqwest::header::RETRY_AFTER)?
        .to_str()
        .ok()?
        .trim()
        .parse::<u64>()
        .ok()?;
    Some(Duration::from_secs(secs))
}

/// Host that gates downloads on the client's `User-Agent`.
pub(super) const PLATFORMIO_DOWNLOAD_HOST: &str = "dl.registry.platformio.org";

/// Extra sentence appended to a bare `HTTP 403` from the PlatformIO registry.
///
/// The registry answers any request whose UA does not start with
/// `PlatformIO/` with `403 This download method is not supported` — not with
/// anything that reads like a UA problem. A bare "HTTP 403 Forbidden" sent a
/// whole board matrix red with no hint about where to look
/// (FastLED/fbuild#1783), so name the gate in the message itself.
/// The host that answered a request, for [`registry_gate_hint`].
///
/// `response.url()` is the *final* URL after any redirects, which is the one
/// whose 403 we are explaining.
pub(super) fn responding_host(response: &reqwest::Response) -> Option<String> {
    response.url().host_str().map(str::to_string)
}

/// Keyed on the host that answered, compared whole rather than as a substring:
/// a CDN that merely carries the registry's name is a different server and
/// must not collect the hint. Case-insensitively, because DNS hostnames are
/// (RFC 4343) and we would rather not depend on a caller to normalize.
pub(super) fn registry_gate_hint(host: Option<&str>, status: reqwest::StatusCode) -> &'static str {
    let is_registry = host.is_some_and(|host| host.eq_ignore_ascii_case(PLATFORMIO_DOWNLOAD_HOST));
    if status == reqwest::StatusCode::FORBIDDEN && is_registry {
        " — the registry gates downloads on User-Agent and rejects anything \
         not starting with `PlatformIO/`; check fbuild_core::http::registry_user_agent \
         is still applied to the shared client (FastLED/fbuild#1783)"
    } else {
        ""
    }
}

impl DownloadAttemptError {
    pub(super) fn is_retryable(&self) -> bool {
        match self {
            Self::Request(error) | Self::Body(error) => is_transient(error),
            // 5xx, plus the two 4xx answers that mean "try again later".
            Self::HttpStatus(status, ..) => is_retryable_status(*status),
            Self::BodyStalled { .. } | Self::NoResponse | Self::BodyTooSlow { .. } => true,
            // A truncated body is the failure this retry loop exists for.
            Self::BodyTruncated { .. } => true,
            // Local disk trouble will not fix itself by asking the server
            // again, and retrying would just rewrite the same bytes.
            Self::PartFile { .. } => false,
            Self::BodyTooLarge { .. } => false,
        }
    }

    /// The server's own `Retry-After`, when this failure carried one.
    pub(super) fn retry_after(&self) -> Option<Duration> {
        match self {
            Self::HttpStatus(_, after, _) => *after,
            _ => None,
        }
    }

    pub(super) fn into_fbuild_error(self, url: &str) -> FbuildError {
        match self {
            Self::Request(error) => {
                FbuildError::PackageError(format!("failed to download {}: {}", url, error))
            }
            Self::HttpStatus(status, _, host) => FbuildError::PackageError(format!(
                "download failed for {}: HTTP {}{}",
                url,
                status,
                registry_gate_hint(host.as_deref(), status)
            )),
            Self::Body(error) => {
                FbuildError::PackageError(format!("failed to read response body: {}", error))
            }
            Self::BodyStalled { filename } => FbuildError::PackageError(format!(
                "body read stalled > {}s while downloading {}",
                CHUNK_READ_TIMEOUT.as_secs(),
                filename
            )),
            error @ (Self::NoResponse | Self::BodyTooSlow { .. }) => {
                FbuildError::PackageError(format!("failed to download {url}: {error}"))
            }
            Self::PartFile { path, error } => {
                // A full volume is not a download failure, and retrying it
                // writes the same bytes again (FastLED/fbuild#1750 item 4).
                if let Some(signature) = fbuild_core::disk_full::enospc_signature(&error) {
                    return fbuild_core::disk_full::disk_full_error(
                        &format!("downloading to {path}"),
                        signature,
                    );
                }
                FbuildError::PackageError(format!(
                    "failed to write partial download at {}: {}",
                    path, error
                ))
            }
            Self::BodyTruncated { got, expected } => FbuildError::PackageError(format!(
                "download of {} ended early: got {} of {} bytes",
                url, got, expected
            )),
            Self::BodyTooLarge { got, limit } => FbuildError::PackageError(format!(
                "download of {} exceeded size limit: got {} > {} bytes",
                url, got, limit
            )),
        }
    }
}

impl Display for DownloadAttemptError {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Request(error) => write!(f, "request error: {error}"),
            Self::HttpStatus(status, ..) => write!(f, "HTTP {status}"),
            Self::Body(error) => write!(f, "response body error: {error}"),
            Self::BodyStalled { filename } => write!(
                f,
                "body read stalled > {}s while downloading {}",
                CHUNK_READ_TIMEOUT.as_secs(),
                filename
            ),
            Self::NoResponse => write!(
                f,
                "no response headers within {}s",
                http::DEFAULT_TIMEOUT.as_secs()
            ),
            Self::BodyTooSlow { got, waited } => write!(
                f,
                "transfer too slow: {got} bytes in {:.0}s",
                waited.as_secs_f64()
            ),
            Self::PartFile { path, error } => {
                write!(f, "partial-download write error at {path}: {error}")
            }
            Self::BodyTruncated { got, expected } => {
                write!(f, "body ended early: {got} of {expected} bytes")
            }
            Self::BodyTooLarge { got, limit } => {
                write!(f, "body exceeded size limit: {got} > {limit} bytes")
            }
        }
    }
}
