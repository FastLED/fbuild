//! Resolves `lib_deps` libraries from fbuild's registry index
//! (FastLED/fbuild#1829); PlatformIO's registry API is never queried.
//!
//! Supports semver version constraints (e.g. "^1.1.1", ">=3.4.0", "~2.0").

use fbuild_core::platformio_package::{PackageKind, RegistryMetadata};
use fbuild_core::{FbuildError, Result};
use fbuild_packages_fetch::platformio_registry::{INDEX_MISS_HINT, RegistryClient, RegistryError};

/// Resolved library version with download URL.
#[derive(Debug, Clone)]
pub struct ResolvedLibrary {
    pub owner: String,
    pub name: String,
    pub version: String,
    pub download_url: String,
}

fn index_error(error: RegistryError) -> FbuildError {
    FbuildError::PackageError(error.to_string())
}

/// Resolve a library with version constraint support. An empty `owner` is
/// looked up by name; see [`select_owner`]. With no constraint the highest
/// indexed version wins.
pub async fn resolve_library(
    owner: &str,
    name: &str,
    version_spec: Option<&str>,
) -> Result<ResolvedLibrary> {
    resolve_library_with(&RegistryClient::default(), owner, name, version_spec).await
}

async fn resolve_library_with(
    client: &RegistryClient,
    owner: &str,
    name: &str,
    version_spec: Option<&str>,
) -> Result<ResolvedLibrary> {
    tracing::info!("resolving library: {}...", name);
    let version_req = match version_spec {
        Some(spec) => parse_version_req(spec)?,
        None => None,
    };
    let metadata = if owner.is_empty() {
        select_owner(client, name).await?
    } else {
        client
            .package_metadata(owner, PackageKind::Library, name)
            .await
            .map_err(index_error)?
    };
    let resolved = select_version(&metadata, version_spec, version_req.as_ref())?;
    tracing::info!(
        "resolved {}/{}@{}",
        resolved.owner,
        resolved.name,
        resolved.version
    );
    Ok(resolved)
}

/// The library an owner-less spec names. PlatformIO's search ranked owners
/// by popularity; the index has no such signal, so the owner publishing the
/// most indexed versions wins, and a tie is an error asking for
/// `owner/name`.
async fn select_owner(client: &RegistryClient, name: &str) -> Result<RegistryMetadata> {
    let owners = client
        .owners(PackageKind::Library, name)
        .await
        .map_err(index_error)?;
    let mut candidates = Vec::with_capacity(owners.len());
    for owner in &owners {
        candidates.push(
            client
                .package_metadata(owner, PackageKind::Library, name)
                .await
                .map_err(index_error)?,
        );
    }
    candidates.sort_by_key(|m| std::cmp::Reverse(m.versions.len()));
    match candidates.as_slice() {
        [] => Err(FbuildError::PackageError(format!(
            "library '{name}' is not in fbuild's registry index; {INDEX_MISS_HINT}"
        ))),
        [first, second, ..] if first.versions.len() == second.versions.len() => {
            Err(FbuildError::PackageError(format!(
                "library '{name}' is published by several owners ({}); write it as owner/{name}",
                owners.join(", ")
            )))
        }
        [first, ..] => Ok(first.clone()),
    }
}

/// The highest version of `metadata` satisfying `version_req`.
fn select_version(
    metadata: &RegistryMetadata,
    version_spec: Option<&str>,
    version_req: Option<&semver::VersionReq>,
) -> Result<ResolvedLibrary> {
    let best = metadata
        .versions
        .iter()
        .filter_map(|version| Some((lenient_parse_version(&version.name)?, version)))
        .filter(|(parsed, _)| version_req.is_none_or(|req| req.matches(parsed)))
        .max_by(|(a, _), (b, _)| a.cmp(b));
    let Some((_, version)) = best else {
        return Err(no_matching_version(metadata, version_spec));
    };
    let file = version.files.first().ok_or_else(|| {
        FbuildError::PackageError(format!(
            "no download URL for {}/{}@{}",
            metadata.owner, metadata.name, version.name
        ))
    })?;
    Ok(ResolvedLibrary {
        owner: metadata.owner.clone(),
        name: metadata.name.clone(),
        version: version.name.clone(),
        download_url: file.download_url.clone(),
    })
}

/// A constraint no indexed version satisfies. The index lists only what the
/// mirror bucket holds, so a release newer than the last mirror pass is
/// missing; name the newest mirrored version so that lag is visible
/// (FastLED/fbuild#2019).
fn no_matching_version(metadata: &RegistryMetadata, version_spec: Option<&str>) -> FbuildError {
    let newest = metadata
        .versions
        .iter()
        .filter_map(|version| Some((lenient_parse_version(&version.name)?, &version.name)))
        .max_by(|(a, _), (b, _)| a.cmp(b))
        .map_or_else(
            || "none is mirrored".to_string(),
            |(_, name)| format!("newest mirrored version is {name}"),
        );
    FbuildError::PackageError(format!(
        "no version of {}/{} matches constraint '{}'; {newest} \
         (fbuild's registry index can lag new releases); {INDEX_MISS_HINT}",
        metadata.owner,
        metadata.name,
        version_spec.unwrap_or("*")
    ))
}

/// Leniently parse a version string, padding with `.0` if needed.
///
/// Handles non-standard versions like "2.72" → "2.72.0".
fn lenient_parse_version(s: &str) -> Option<semver::Version> {
    if let Ok(v) = semver::Version::parse(s) {
        return Some(v);
    }
    // Try padding: "2.72" → "2.72.0"
    let padded = format!("{}.0", s);
    semver::Version::parse(&padded).ok()
}

/// Parse a PlatformIO version constraint into a `semver::VersionReq`.
///
/// Handles formats like: `"^1.1.1"`, `">=3.4.0"`, `"~2.0"`, `"1.5.6"` (exact),
/// `"==1.5.6"` (exact), `">=7.0.0 <8.0.0"` (space-separated range), `"@^6.3.0"`.
/// Empty specs and `"*"` mean "no constraint" (`Ok(None)`). Malformed
/// constraints fail fast with [`FbuildError::PackageError`].
fn parse_version_req(spec: &str) -> Result<Option<semver::VersionReq>> {
    let trimmed = spec.trim();
    let trimmed = trimmed.strip_prefix('@').map_or(trimmed, str::trim);
    if trimmed.is_empty() || trimmed == "*" {
        return Ok(None);
    }

    let comparators = normalize_comparators(trimmed, spec)?;
    let normalized = comparators.join(", ");
    let req = semver::VersionReq::parse(&normalized).map_err(|err| {
        FbuildError::PackageError(format!("invalid version constraint '{spec}': {err}"))
    })?;
    Ok(Some(req))
}

fn normalize_comparators(trimmed: &str, original: &str) -> Result<Vec<String>> {
    let mut comparators = Vec::new();
    for segment in trimmed.split(',') {
        let segment = segment.trim();
        if segment.is_empty() {
            return Err(FbuildError::PackageError(format!(
                "invalid version constraint '{original}': empty comparator clause"
            )));
        }
        let mut tokens = segment.split_whitespace();
        while let Some(token) = tokens.next() {
            let raw = if is_standalone_operator(token) {
                let Some(version) = tokens.next() else {
                    return Err(FbuildError::PackageError(format!(
                        "invalid version constraint '{original}': dangling operator '{token}'"
                    )));
                };
                format!("{token}{version}")
            } else {
                token.to_string()
            };
            comparators.push(normalize_comparator(&raw));
        }
    }
    Ok(comparators)
}

fn is_standalone_operator(token: &str) -> bool {
    matches!(token, "==" | ">=" | "<=" | ">" | "<" | "=" | "^" | "~")
}

fn normalize_comparator(raw: &str) -> String {
    if let Some(rest) = raw.strip_prefix("==") {
        return format!("={rest}");
    }
    if raw.starts_with(['^', '~', '>', '<', '=']) {
        return raw.to_string();
    }
    let core = raw.split(['-', '+']).next().unwrap_or(raw);
    if core.split('.').any(|part| matches!(part, "*" | "x" | "X")) {
        return raw.to_string();
    }
    format!("={raw}")
}

#[cfg(test)]
mod tests {
    use super::*;

    use fbuild_packages_fetch::platformio_registry_fixture::{IndexFile, documents, serve};

    fn lib(owner: &'static str, name: &'static str, version: &'static str) -> IndexFile<'static> {
        IndexFile {
            owner,
            kind: "library",
            name,
            version,
            systems: &[],
            sha256: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        }
    }

    async fn client(files: &[IndexFile<'_>]) -> RegistryClient {
        let (url, _) = serve(documents(files)).await;
        RegistryClient::new(url, reqwest::Client::new())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn owner_and_lenient_versions_resolve_from_the_index() {
        let client = client(&[
            lib("bblanchon", "ArduinoJson", "7.4.2"),
            lib("bblanchon", "ArduinoJson", "7.4.3"),
            lib("bblanchon", "ArduinoJson", "6.21.5"),
            lib("old", "Legacy", "2.72"),
        ])
        .await;
        let latest = resolve_library_with(&client, "bblanchon", "ArduinoJson", Some("^7"))
            .await
            .unwrap();
        assert_eq!(latest.version, "7.4.3");
        assert_eq!(
            latest.download_url,
            "https://dl.registry.platformio.org/download/bblanchon/library/ArduinoJson/7.4.3/ArduinoJson-7.4.3.tar.gz"
        );
        let pinned = resolve_library_with(&client, "", "arduinojson", Some("6.21.5"))
            .await
            .unwrap();
        assert_eq!(
            (pinned.owner.as_str(), pinned.version.as_str()),
            ("bblanchon", "6.21.5")
        );
        let legacy = resolve_library_with(&client, "old", "Legacy", Some("^2.70"))
            .await
            .unwrap();
        assert_eq!(legacy.version, "2.72");
        assert!(
            resolve_library_with(&client, "bblanchon", "ArduinoJson", Some("^9"))
                .await
                .is_err()
        );
        assert!(
            resolve_library_with(&client, "", "Missing", None)
                .await
                .is_err()
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn owner_less_specs_pick_the_owner_with_most_versions_or_fail_on_a_tie() {
        let client = client(&[
            lib("fastled", "FastLED", "3.10.0"),
            lib("fastled", "FastLED", "3.10.1"),
            lib("fork", "FastLED", "1.0.0"),
            lib("a", "OneWire", "1.0.0"),
            lib("b", "OneWire", "1.0.0"),
        ])
        .await;
        let fastled = resolve_library_with(&client, "", "FastLED", None)
            .await
            .unwrap();
        assert_eq!(
            (fastled.owner.as_str(), fastled.version.as_str()),
            ("fastled", "3.10.1")
        );
        let tie = resolve_library_with(&client, "", "OneWire", None)
            .await
            .unwrap_err();
        assert!(tie.to_string().contains("owner/OneWire"), "{tie}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn index_misses_name_the_newest_mirrored_version_and_the_way_out() {
        // FastLED/fbuild#2019: `fastled/FastLED@3.10.9` against an index that
        // stops at 3.10.8, and a library the index does not list at all.
        let client = client(&[
            lib("fastled", "FastLED", "3.10.7"),
            lib("fastled", "FastLED", "3.10.8"),
        ])
        .await;
        let stale = resolve_library_with(&client, "fastled", "FastLED", Some("3.10.9"))
            .await
            .unwrap_err()
            .to_string();
        assert!(stale.contains("'3.10.9'"), "{stale}");
        assert!(
            stale.contains("newest mirrored version is 3.10.8"),
            "{stale}"
        );
        assert!(stale.contains("lag"), "{stale}");
        assert!(stale.contains(INDEX_MISS_HINT), "{stale}");

        for owner in ["", "adafruit"] {
            let missing = resolve_library_with(&client, owner, "Adafruit Zero DMA Library", None)
                .await
                .unwrap_err()
                .to_string();
            assert!(missing.contains("Adafruit Zero DMA Library"), "{missing}");
            assert!(missing.contains(INDEX_MISS_HINT), "{missing}");
        }
    }

    #[test]
    fn test_parse_version_req_caret() {
        let req = parse_version_req("^1.1.1").unwrap().unwrap();
        assert!(req.matches(&semver::Version::new(1, 1, 1)));
        assert!(req.matches(&semver::Version::new(1, 9, 0)));
        assert!(!req.matches(&semver::Version::new(2, 0, 0)));
        assert!(!req.matches(&semver::Version::new(0, 9, 0)));
    }

    #[test]
    fn test_parse_version_req_tilde() {
        let req = parse_version_req("~2.0").unwrap().unwrap();
        assert!(req.matches(&semver::Version::new(2, 0, 0)));
        assert!(req.matches(&semver::Version::new(2, 0, 9)));
        assert!(!req.matches(&semver::Version::new(2, 1, 0)));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn exact_pins_space_ranges_and_malformed_constraints_are_enforced() {
        let client = client(&[
            lib("bblanchon", "ArduinoJson", "7.4.2"),
            lib("bblanchon", "ArduinoJson", "7.4.3"),
            lib("bblanchon", "ArduinoJson", "8.0.0"),
        ])
        .await;

        let exact = resolve_library_with(&client, "bblanchon", "ArduinoJson", Some("7.4.2"))
            .await
            .unwrap();
        assert_eq!(exact.version, "7.4.2");

        let double_eq = resolve_library_with(&client, "bblanchon", "ArduinoJson", Some("==7.4.2"))
            .await
            .unwrap();
        assert_eq!(double_eq.version, "7.4.2");

        let range =
            resolve_library_with(&client, "bblanchon", "ArduinoJson", Some(">=7.0.0 <8.0.0"))
                .await
                .unwrap();
        assert_eq!(range.version, "7.4.3");

        let caret = resolve_library_with(&client, "bblanchon", "ArduinoJson", Some("^7.4.2"))
            .await
            .unwrap();
        assert_eq!(caret.version, "7.4.3");

        let err = resolve_library_with(&client, "bblanchon", "ArduinoJson", Some("not-a-version"))
            .await
            .unwrap_err();
        assert!(
            matches!(err, FbuildError::PackageError(_)),
            "expected PackageError, got: {err:?}"
        );
    }

    #[test]
    fn test_parse_version_req_exact() {
        let req = parse_version_req("1.5.6").unwrap().unwrap();
        assert!(req.matches(&semver::Version::new(1, 5, 6)));
        assert!(!req.matches(&semver::Version::new(1, 5, 7)));
    }

    #[test]
    fn test_parse_version_req_double_equals() {
        for spec in ["==1.5.6", "== 1.5.6", "@==1.5.6"] {
            let req = parse_version_req(spec).unwrap().unwrap();
            assert!(req.matches(&semver::Version::new(1, 5, 6)), "{spec}");
            assert!(!req.matches(&semver::Version::new(1, 5, 7)), "{spec}");
        }
    }

    #[test]
    fn test_parse_version_req_space_separated_ranges() {
        for spec in [
            ">=7.0.0 <8.0.0",
            ">= 7.0.0 < 8.0.0",
            ">=7.0.0, <8.0.0",
            ">= 7.0.0, < 8.0.0",
        ] {
            let req = parse_version_req(spec).unwrap().unwrap();
            assert!(!req.matches(&semver::Version::new(6, 9, 9)), "{spec}");
            assert!(req.matches(&semver::Version::new(7, 0, 0)), "{spec}");
            assert!(req.matches(&semver::Version::new(7, 4, 3)), "{spec}");
            assert!(!req.matches(&semver::Version::new(8, 0, 0)), "{spec}");
        }
    }

    #[test]
    fn test_parse_version_req_wildcard_and_prerelease() {
        let wildcard = parse_version_req("1.2.*").unwrap().unwrap();
        assert!(wildcard.matches(&semver::Version::new(1, 2, 0)));
        assert!(wildcard.matches(&semver::Version::new(1, 2, 9)));
        assert!(!wildcard.matches(&semver::Version::new(1, 3, 0)));

        let pre = parse_version_req("1.5.6-alpha.x").unwrap().unwrap();
        assert!(pre.matches(&semver::Version::parse("1.5.6-alpha.x").unwrap()));
        assert!(!pre.matches(&semver::Version::new(1, 5, 6)));
    }

    #[test]
    fn test_parse_version_req_rejects_malformed() {
        for spec in [
            "not-a-version",
            "@not-a-version",
            "@@1.5.6",
            "===1.5.6",
            ">=7.0.0,",
            ",>=7.0.0",
            ">=7.0.0, , <8.0.0",
            ">=",
            "^",
            "7.4.2 || 8.0.0",
        ] {
            let err = parse_version_req(spec).unwrap_err();
            assert!(
                matches!(err, FbuildError::PackageError(_)),
                "expected PackageError for '{spec}', got: {err:?}"
            );
        }
    }

    #[test]
    fn test_parse_version_req_with_at() {
        let req = parse_version_req("@ ^6.3.0").unwrap().unwrap();
        assert!(req.matches(&semver::Version::new(6, 3, 0)));
        assert!(req.matches(&semver::Version::new(6, 12, 0)));
        assert!(!req.matches(&semver::Version::new(7, 0, 0)));
    }

    #[test]
    fn test_parse_version_req_star() {
        assert!(parse_version_req("*").unwrap().is_none());
    }

    #[test]
    fn test_parse_version_req_empty() {
        assert!(parse_version_req("").unwrap().is_none());
    }
}
