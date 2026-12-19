//! Mirror base-URL canonicalization, host allowlist and bucket-key
//! extraction for the published manifest (FastLED/fbuild#2239, Decision 5).

use super::*;

/// Exact hosts allowed as `mirrors[]` / `FBUILD_ARTIFACT_MIRRORS` origins.
pub(super) const ALLOWED_MIRROR_EXACT_HOSTS: &[&str] = &[
    "fastled.github.io",
    "fbuild.zachvorhies.com",
    "github.com",
    "objects.githubusercontent.com",
    "raw.githubusercontent.com",
];

/// DNS labels of fbuild's own artifact CDN host (also allowlisted as a mirror
/// origin). Kept as labels rather than one dotted literal: it is a hostname,
/// not a `.fbuild` directory path, so it must not trip `ban_raw_fbuild_path`.
pub(super) const FBUILD_ARTIFACTS_HOST_LABELS: [&str; 3] = ["artifacts", "fbuild", "dev"];

/// fbuild's own artifact CDN host, `artifacts` + `fbuild` + `dev` joined by dots.
#[cfg(test)]
pub(crate) fn fbuild_artifacts_host() -> String {
    FBUILD_ARTIFACTS_HOST_LABELS.join(".")
}

/// True when `host` (already lowercased) is fbuild's own artifact CDN host.
pub(super) fn is_fbuild_artifacts_host(host: &str) -> bool {
    host.split('.').eq(FBUILD_ARTIFACTS_HOST_LABELS)
}

/// Domain suffixes allowed as `mirrors[]` / `FBUILD_ARTIFACT_MIRRORS` origins
/// (must have a non-empty subdomain label before the leading dot).
pub(super) const ALLOWED_MIRROR_HOST_SUFFIXES: &[&str] = &[
    ".r2.dev",
    ".r2.cloudflarestorage.com",
    ".digitaloceanspaces.com",
    ".backblazeb2.com",
    ".s3.amazonaws.com",
];

/// True when `host` (lowercased, brackets stripped) is a loopback host.
pub(super) fn is_loopback_host(host: &str) -> bool {
    matches!(host, "127.0.0.1" | "localhost" | "::1" | "[::1]")
}

/// Operator opt-in (`1`/`true`) permitting plain `http://` to the Dell
/// container-bridge mirror proxy host (FastLED/fbuild#2418). Off by default,
/// keeping the #2241 HTTPS-by-default invariant.
pub(crate) const LOCAL_MIRROR_PROXY_ENV: &str = "FBUILD_ALLOW_LOCAL_MIRROR_PROXY";

/// The only non-loopback host the opt-in unlocks: the Docker bridge gateway
/// where forge-pool runners expose the host-local caching proxy.
const LOCAL_MIRROR_PROXY_HOST: &str = "172.17.0.1";

/// True when the operator opted in to the local mirror proxy via env.
pub(crate) fn local_mirror_proxy_enabled() -> bool {
    std::env::var(LOCAL_MIRROR_PROXY_ENV)
        .ok()
        .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true"))
}

/// True when `host` is the opt-in container-bridge proxy host.
fn is_local_mirror_proxy_host(host: &str) -> bool {
    host == LOCAL_MIRROR_PROXY_HOST
}

/// True when `host` is on the compiled-in mirror host allowlist (Decision 5).
pub(super) fn is_allowlisted_mirror_host(host: &str) -> bool {
    if is_fbuild_artifacts_host(host) || ALLOWED_MIRROR_EXACT_HOSTS.contains(&host) {
        return true;
    }
    ALLOWED_MIRROR_HOST_SUFFIXES
        .iter()
        .any(|suffix| host.ends_with(suffix) && host.len() > suffix.len())
}

/// Validate and canonicalize a `mirrors[]` / `FBUILD_ARTIFACT_MIRRORS` base URL
/// via `reqwest::Url` (WHATWG parser). Rejects backslashes (preventing
/// `https://attacker.example\.r2.dev` allowlist bypass), credentials, query,
/// fragment, whitespace/control chars, non-default ports on non-loopback hosts,
/// and `..` path segments. Returns the canonicalized URL with trailing `/`
/// stripped (scheme and host lowercased).
pub(crate) fn canonicalize_mirror_base(base_url: &str) -> Option<String> {
    canonicalize_mirror_base_with(base_url, local_mirror_proxy_enabled())
}

/// [`canonicalize_mirror_base`] with the local-proxy opt-in passed explicitly.
pub(crate) fn canonicalize_mirror_base_with(
    base_url: &str,
    allow_local_proxy: bool,
) -> Option<String> {
    if base_url.contains('\\')
        || base_url
            .chars()
            .any(|c| c.is_whitespace() || c.is_control())
    {
        return None;
    }
    let rest = base_url
        .strip_prefix("https://")
        .or_else(|| base_url.strip_prefix("http://"))?;
    if rest.is_empty() || rest.starts_with('/') {
        return None;
    }
    if let Some((_, raw_path)) = rest.split_once('/') {
        let trimmed_raw = raw_path.trim_end_matches('/');
        if !trimmed_raw.is_empty() && !is_safe_relative_path(trimmed_raw) {
            return None;
        }
    }
    let parsed = reqwest::Url::parse(base_url).ok()?;
    if !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return None;
    }
    let host = parsed.host_str()?.to_ascii_lowercase();
    let loopback = is_loopback_host(&host);
    match parsed.scheme() {
        "https" => {
            if !loopback {
                if !is_allowlisted_mirror_host(&host) {
                    return None;
                }
                if parsed.port().is_some_and(|p| p != 443) {
                    return None;
                }
            }
        }
        "http" if loopback => {}
        "http" if allow_local_proxy && is_local_mirror_proxy_host(&host) => {}
        _ => return None,
    }
    let raw_path = parsed.path().trim_matches('/');
    if !raw_path.is_empty() && !is_safe_relative_path(raw_path) {
        return None;
    }
    Some(parsed.as_str().trim_end_matches('/').to_string())
}

/// Parse `mirrors[]` from raw JSON entries. Unlike asset entries, one malformed
/// or disallowed mirror entry is dropped with a warning while the remaining
/// entries stay usable (Decision 5). Entries with `weight == 0` are drained
/// (omitted), and remaining entries are stably sorted by descending `weight`.
pub(crate) fn parse_mirror_entries(raw: &[serde_json::Value]) -> Vec<MirrorBackend> {
    let mut out = Vec::new();
    for (position, entry) in raw.iter().enumerate() {
        let Some(obj) = entry.as_object() else {
            tracing::warn!("dropping non-object mirrors[] entry");
            continue;
        };
        let Some(base_url) = obj.get("base_url").and_then(serde_json::Value::as_str) else {
            tracing::warn!("dropping mirrors[] entry without string base_url");
            continue;
        };
        let Some(canonical) = canonicalize_mirror_base(base_url) else {
            // Never log the URL itself: it may carry a signed token (#2263).
            tracing::warn!("dropping mirrors[{position}]: base_url is not an allowed mirror");
            continue;
        };
        let weight = obj
            .get("weight")
            .and_then(serde_json::Value::as_u64)
            .and_then(|w| u32::try_from(w).ok())
            .unwrap_or(100);
        if weight == 0 {
            continue;
        }
        let id = obj
            .get("id")
            .and_then(serde_json::Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or(&canonical)
            .to_string();
        if out.iter().any(|m: &MirrorBackend| m.base_url == canonical) {
            continue;
        }
        out.push(MirrorBackend {
            id,
            base_url: canonical,
            weight,
        });
    }
    out.sort_by_key(|b| std::cmp::Reverse(b.weight));
    out
}

/// True when `FBUILD_ARTIFACT_MIRRORS` is explicitly set to an empty/whitespace
/// value (opting out of Index-driven and default artifact mirror expansion).
pub(crate) fn artifact_mirrors_env_opt_out() -> bool {
    std::env::var(ARTIFACT_MIRRORS_ENV)
        .ok()
        .is_some_and(|v| parse_artifact_mirrors_env(&v).is_empty())
}

/// Effective artifact mirror base URLs: `FBUILD_ARTIFACT_MIRRORS` when set
/// (comma/whitespace separated, allowlist-filtered; empty disables), else the
/// Index's declared `mirrors[]`.
pub(crate) fn effective_mirrors_for(declared: &[MirrorBackend]) -> Vec<String> {
    if let Ok(override_val) = std::env::var(ARTIFACT_MIRRORS_ENV) {
        return parse_artifact_mirrors_env(&override_val);
    }
    declared.iter().map(|m| m.base_url.clone()).collect()
}

pub(crate) fn parse_artifact_mirrors_env(value: &str) -> Vec<String> {
    let mut out = Vec::new();
    let entries = value
        .split(|c: char| c == ',' || c.is_whitespace())
        .map(str::trim)
        .filter(|entry| !entry.is_empty());
    for (position, trimmed) in entries.enumerate() {
        let Some(canonical) = canonicalize_mirror_base(trimmed) else {
            // Position and reason only: the entry may carry a signed token.
            tracing::warn!(
                "ignoring {ARTIFACT_MIRRORS_ENV} entry #{position}: not an allowed mirror base"
            );
            continue;
        };
        if !out.iter().any(|existing| existing == &canonical) {
            out.push(canonical);
        }
    }
    out
}

/// Percent-encode a raw S3/R2 object key into an HTTP URL path segment sequence,
/// matching Python's `urllib.parse.quote(key, safe="/-_.~")` (notably encoding
/// literal `%` to `%25` and spaces to `%20`).
pub(crate) fn encode_key_for_url(key: &str) -> String {
    let clean = key.trim_start_matches('/');
    clean
        .bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'/' | b'-' | b'_' | b'.' | b'~' => {
                char::from(b).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

/// Extract a provider-agnostic wire-encoded object key from a URL hosted on a
/// known artifact storage mirror (e.g. `https://fbuild.sfo3.digitaloceanspaces.com/<key>`,
/// `https://pub-....r2.dev/<key>`, or Backblaze B2 `https://f003.backblazeb2.com/file/<bucket>/<key>`).
/// Returns `None` for vendor origin URLs or unsafe paths.
pub(crate) fn extract_bucket_key_from_url(url: &str) -> Option<String> {
    extract_bucket_key_with_mirrors(url, &[])
}

/// Like [`extract_bucket_key_from_url`], also stripping any matching prefix from
/// `mirrors` first (handles path-style bucket URLs such as `/file/<bucket>/...`
/// or loopback test mirrors).
pub(crate) fn extract_bucket_key_with_mirrors(url: &str, mirrors: &[String]) -> Option<String> {
    if url.contains('\\') || url.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return None;
    }
    let rest = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))?;
    if rest.is_empty() || rest.starts_with('/') {
        return None;
    }
    let (_, raw_path) = rest.split_once('/')?;
    if raw_path.is_empty() || !is_safe_relative_path(raw_path) {
        return None;
    }
    let parsed = reqwest::Url::parse(url).ok()?;
    if !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return None;
    }
    let canonical_url = parsed.as_str();
    // Longest matching base wins so nested bases on one origin (`/store` and
    // `/store/ns`) yield the key relative to the most specific one (#2263).
    let longest = mirrors
        .iter()
        .map(|base| format!("{}/", base.trim_end_matches('/')))
        .filter(|prefix| canonical_url.starts_with(prefix.as_str()))
        .max_by_key(String::len);
    if let Some(prefix) = longest {
        let trimmed = canonical_url[prefix.len()..].trim_start_matches('/');
        return is_safe_relative_path(trimmed).then(|| trimmed.to_string());
    }
    if parsed.scheme() != "https" {
        return None;
    }
    let host = parsed.host_str()?.to_ascii_lowercase();
    let is_bucket_host = is_fbuild_artifacts_host(&host)
        || ALLOWED_MIRROR_HOST_SUFFIXES
            .iter()
            .any(|suffix| host.ends_with(suffix) && host.len() > suffix.len());
    if !is_bucket_host {
        return None;
    }
    let mut path = parsed.path().trim_start_matches('/');
    if host.ends_with(".backblazeb2.com") {
        if let Some(after_file) = path.strip_prefix("file/") {
            if let Some((_, rest)) = after_file.split_once('/') {
                path = rest.trim_start_matches('/');
            }
        }
    }
    is_safe_relative_path(path).then(|| path.to_string())
}

/// Expand wire-encoded `key` across `mirrors` ahead of `existing`, preserving
/// order and deduplicating identical URLs.
pub(crate) fn expand_mirror_urls(
    mirrors: &[String],
    key: &str,
    existing: &[String],
) -> Vec<String> {
    let clean_key = key.trim_start_matches('/');
    let mut out = Vec::with_capacity(mirrors.len() + existing.len());
    if !clean_key.is_empty() && is_safe_relative_path(clean_key) {
        for base in mirrors {
            let url = format!("{}/{}", base.trim_end_matches('/'), clean_key);
            if !out.contains(&url) {
                out.push(url);
            }
        }
    }
    for url in existing {
        if !out.contains(url) {
            out.push(url.clone());
        }
    }
    out
}

/// Production URLs are HTTPS; plain HTTP is allowed only to the loopback
/// host so tests can serve a manifest locally.
pub(in crate::downloader) fn is_allowed_url(url: &str) -> bool {
    if url.contains('\\') || url.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return false;
    }
    let Some(rest) = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
    else {
        return false;
    };
    if rest.is_empty() || rest.starts_with('/') {
        return false;
    }
    let Ok(parsed) = reqwest::Url::parse(url) else {
        return false;
    };
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return false;
    }
    let Some(host) = parsed.host_str() else {
        return false;
    };
    match parsed.scheme() {
        "https" => true,
        "http" => {
            let host = host.to_ascii_lowercase();
            is_loopback_host(&host)
                || (local_mirror_proxy_enabled() && is_local_mirror_proxy_host(&host))
        }
        _ => false,
    }
}

/// True when `url` points at the loopback host. Such downloads never consult
/// the manifest.
pub(in crate::downloader) fn is_loopback_url(url: &str) -> bool {
    reqwest::Url::parse(url)
        .ok()
        .and_then(|u| {
            u.host_str()
                .map(|h| is_loopback_host(&h.to_ascii_lowercase()))
        })
        .unwrap_or(false)
}

#[cfg(test)]
mod local_proxy_tests {
    use super::*;

    const PROXY: &str = "http://172.17.0.1:7879/mirror";

    #[test]
    fn proxy_rejected_without_opt_in() {
        assert_eq!(canonicalize_mirror_base_with(PROXY, false), None);
    }

    #[test]
    fn proxy_accepted_with_opt_in() {
        assert_eq!(
            canonicalize_mirror_base_with(PROXY, true).as_deref(),
            Some(PROXY)
        );
    }

    #[test]
    fn opt_in_does_not_unlock_other_plain_http() {
        for url in [
            "http://10.0.0.5:7879/m",
            "http://192.168.1.1/m",
            "http://172.17.0.2:7879/m",
            "http://example.com/m",
            "http://fbuild.zachvorhies.com/m",
        ] {
            assert_eq!(canonicalize_mirror_base_with(url, true), None, "{url}");
        }
    }

    #[test]
    fn opt_in_keeps_https_rules() {
        assert_eq!(
            canonicalize_mirror_base_with("https://fbuild.zachvorhies.com/x", true).as_deref(),
            Some("https://fbuild.zachvorhies.com/x")
        );
        assert_eq!(
            canonicalize_mirror_base_with("https://evil.example/x", true),
            None
        );
    }
}
