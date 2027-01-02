//! A read-through cache on this machine, tried before every other source
//! (forge-ci/gh-runner#1957).
//!
//! The mirror settings cannot put such a cache in front of a GitHub download:
//! a mirror template knows only the file name there, and names like
//! `2.2.0.tar.gz` are not unique. The host cache gets the whole address,
//! `<cache>/<host>/<path>`, and stands before whatever would be tried first.
//! All other candidates, their order and every checksum test stay as they are.

use super::*;

/// Base URL of the host cache. Unset or empty: off. It must pass the same test
/// as a mirror base, so plain HTTP needs loopback or the local proxy opt-in.
pub(super) const HOST_CACHE_ENV: &str = "FBUILD_HOST_CACHE";

/// The configured cache base, or `None` when off or not allowed.
fn base() -> Option<String> {
    let value = std::env::var(HOST_CACHE_ENV).ok()?;
    let value = value.trim();
    if value.is_empty() {
        return None;
    }
    let base = manifest::canonicalize_mirror_base(value);
    if base.is_none() {
        // Never log the value: it may carry a token.
        tracing::warn!("ignoring {HOST_CACHE_ENV}: not an allowed mirror base");
    }
    base
}

/// `url` as the cache at `base` serves it. `None` for anything but plain
/// `https://<host>/<path>`: a query can carry a signature that must not reach
/// a shared cache, and a local address needs no cache.
fn cache_url(base: &str, url: &str) -> Option<String> {
    let parsed = reqwest::Url::parse(url).ok()?;
    if parsed.scheme() != "https"
        || parsed.port().is_some()
        || parsed.query().is_some()
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || manifest::is_loopback_url(url)
        || url.starts_with(&format!("{base}/"))
    {
        return None;
    }
    let host = parsed.host_str()?;
    let path = parsed.path();
    (path.len() > 1).then(|| format!("{base}/{host}{path}"))
}

fn valid_digest(digest: &str) -> bool {
    digest.len() == 64 && digest.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Only add the cache when its reply can be verified before accepting it.
pub(super) fn prepend(candidates: &mut mirrors::Candidates, expected: Option<&str>) {
    let Some(digest) = expected.or(candidates.mirror_sha256.as_deref()) else {
        return;
    };
    if !valid_digest(digest)
        || candidates
            .mirror_sha256
            .as_deref()
            .is_some_and(|pin| !pin.eq_ignore_ascii_case(digest))
    {
        return;
    }
    let Some(base) = base() else { return };
    let first = candidates.order.first().map(|&i| &candidates.urls[i]);
    if let Some(cached) = first.and_then(|url| cache_url(&base, url)) {
        let index = candidates
            .urls
            .iter()
            .position(|url| *url == cached)
            .unwrap_or_else(|| {
                candidates.urls.push(cached.clone());
                candidates.urls.len() - 1
            });
        if index == 0 {
            return;
        }
        candidates.mirror_sha256 = Some(digest.to_ascii_lowercase());
        candidates.order.retain(|&i| candidates.urls[i] != cached);
        candidates.order.insert(0, index);
        candidates.host_cache = Some(index);
    }
}

/// Pre-resolved downloads verify each candidate against the same digest.
pub(super) fn prepend_urls(urls: &[String], expected: Option<&str>) -> (Vec<String>, bool) {
    let cached = expected
        .filter(|digest| valid_digest(digest))
        .and_then(|_| base())
        .and_then(|base| cache_url(&base, urls.first()?));
    let Some(cached) = cached else {
        return (urls.to_vec(), false);
    };
    let mut ordered = vec![cached];
    for url in urls {
        if url != &ordered[0] {
            ordered.push(url.clone());
        }
    }
    (ordered, true)
}

/// The regular buffered client has only a whole-request deadline. Give the
/// cache one attempt with a separate idle budget for headers and each chunk.
pub(super) async fn get_bytes(
    client: &reqwest::Client,
    url: &str,
    timing: RetryTiming,
) -> Result<Vec<u8>> {
    let stalled = || FbuildError::PackageError("host cache stopped sending data".into());
    let mut response = tokio::time::timeout(
        timing.chunk_read_timeout,
        open_attempt_from(client, url, 0, timing.transfer_limit),
    )
    .await
    .map_err(|_| stalled())?
    .map_err(|error| error.into_fbuild_error(url))?
    .response;
    let mut bytes = Vec::new();
    while let Some(chunk) = tokio::time::timeout(timing.chunk_read_timeout, response.chunk())
        .await
        .map_err(|_| stalled())?
        .map_err(|e| DownloadAttemptError::Body(e).into_fbuild_error(url))?
    {
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

/// The cache gets one attempt, because the real source
/// stands behind it. It keeps the long transfer limit: on the first request
/// the cache itself is still downloading, at the speed of the source.
pub(super) fn timing_for(is_cache: bool, usual: RetryTiming, long: RetryTiming) -> RetryTiming {
    if !is_cache {
        return usual;
    }
    RetryTiming {
        host_cache: true,
        max_attempts: 1,
        transfer_limit: long.transfer_limit,
        ..usual
    }
}

#[cfg(test)]
#[path = "downloader_host_cache_tests.rs"]
mod tests;
