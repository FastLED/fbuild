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

/// Put the cache's copy of the first choice before it.
pub(super) fn prepend(candidates: &mut mirrors::Candidates) {
    if let Some(base) = base() {
        prepend_with(&base, candidates);
    }
}

fn prepend_with(base: &str, candidates: &mut mirrors::Candidates) {
    let first = candidates.order.first().map(|&i| &candidates.urls[i]);
    if let Some(cached) = first.and_then(|url| cache_url(base, url)) {
        candidates.order.insert(0, candidates.urls.len());
        candidates.urls.push(cached);
    }
}

/// [`prepend`] for a list of URLs that is already in the order to try them.
pub(super) fn prepend_urls(urls: &[String]) -> Vec<String> {
    let cached = base().and_then(|base| cache_url(&base, urls.first()?));
    cached.into_iter().chain(urls.iter().cloned()).collect()
}

/// The budget for `url`. The cache gets one attempt, because the real source
/// stands behind it. It keeps the long transfer limit: on the first request
/// the cache itself is still downloading, at the speed of the source.
pub(super) fn timing_for(url: &str, usual: RetryTiming, long: RetryTiming) -> RetryTiming {
    match base() {
        Some(base) if url.starts_with(&format!("{base}/")) => RetryTiming {
            max_attempts: 1,
            transfer_limit: long.transfer_limit,
            ..usual
        },
        _ => usual,
    }
}

#[cfg(test)]
#[path = "downloader_host_cache_tests.rs"]
mod tests;
