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
    let metadata = if owner.is_empty() {
        select_owner(client, name).await?
    } else {
        client
            .package_metadata(owner, PackageKind::Library, name)
            .await
            .map_err(index_error)?
    };
    let resolved = select_version(&metadata, version_spec)?;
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

/// The highest version of `metadata` satisfying `version_spec`.
fn select_version(
    metadata: &RegistryMetadata,
    version_spec: Option<&str>,
) -> Result<ResolvedLibrary> {
    let version_req = version_spec.map(parse_version_req).transpose()?.flatten();
    let best = metadata
        .versions
        .iter()
        .filter_map(|version| Some((lenient_parse_version(&version.name)?, version)))
        .filter(|(parsed, _)| version_req.as_ref().is_none_or(|req| req.matches(parsed)))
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

/// Parse a PlatformIO version constraint into a semver::VersionReq.
///
/// Handles formats like: "^1.1.1", ">=3.4.0", "~2.0", "1.5.6", "@^6.3.0".
/// `None` means "any version" (an empty or `*` spec); a constraint that cannot
/// be parsed is an error, never a silent fallback to the newest release.
fn parse_version_req(spec: &str) -> Result<Option<semver::VersionReq>> {
    let spec = spec.trim().trim_start_matches('@').trim();
    if spec.is_empty() || spec == "*" {
        return Ok(None);
    }
    let normalized = normalize_constraint(spec);
    semver::VersionReq::parse(&normalized)
        .map(Some)
        .map_err(|error| {
            FbuildError::PackageError(format!(
                "malformed library version constraint '{spec}': {error}"
            ))
        })
}

/// Rewrite a PlatformIO constraint into the syntax `semver::VersionReq` reads.
///
/// PlatformIO pins an exact release with a bare version (`7.4.2`) or `==`, and
/// allows space-separated comparator lists (`>=7.0.0 <8.0.0`). semver reads a
/// bare version as a caret requirement and wants `,` between clauses, so both
/// spellings are translated before parsing (FastLED/fbuild#2309).
fn normalize_constraint(spec: &str) -> String {
    let mut clauses: Vec<String> = Vec::new();
    let mut pending_operator: Option<&str> = None;
    for token in spec.split_whitespace() {
        let clause = match pending_operator.take() {
            Some(operator) => normalize_clause(&format!("{operator}{token}")),
            None if is_bare_operator(token) => {
                pending_operator = Some(token);
                continue;
            }
            None => normalize_clause(token),
        };
        clauses.push(clause);
    }
    if let Some(operator) = pending_operator {
        // A dangling operator cannot satisfy any version; keep it so the
        // semver parse reports the original spec as malformed.
        clauses.push(operator.to_string());
    }
    clauses.join(", ")
}

/// True for a token that is nothing but a comparator, split off its version
/// by whitespace (e.g. the `==` in `== 7.4.2`).
fn is_bare_operator(token: &str) -> bool {
    matches!(token, "==" | "=" | ">=" | "<=" | ">" | "<" | "~" | "^")
}

/// Translate one comparator clause: `==X` -> `=X`, and a bare version -> `=X`.
fn normalize_clause(clause: &str) -> String {
    if let Some(rest) = clause.strip_prefix("==") {
        return format!("={rest}");
    }
    if clause.starts_with(|c: char| c.is_ascii_digit()) {
        return format!("={clause}");
    }
    clause.to_string()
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

    #[test]
    fn test_parse_version_req_exact() {
        let req = parse_version_req("1.5.6").unwrap().unwrap();
        assert!(req.matches(&semver::Version::new(1, 5, 6)));
        // A bare PlatformIO version is an exact pin, not a caret range.
        assert!(!req.matches(&semver::Version::new(1, 5, 7)));
        assert!(!req.matches(&semver::Version::new(1, 6, 0)));
    }

    #[test]
    fn test_parse_version_req_platformio_spellings() {
        let exact = parse_version_req("==1.5.6").unwrap().unwrap();
        assert!(exact.matches(&semver::Version::new(1, 5, 6)));
        assert!(!exact.matches(&semver::Version::new(1, 5, 7)));
        let spaced = parse_version_req("== 1.5.6").unwrap().unwrap();
        assert!(spaced.matches(&semver::Version::new(1, 5, 6)));
        assert!(!spaced.matches(&semver::Version::new(1, 5, 7)));
        let range = parse_version_req(">=7.0.0 <8.0.0").unwrap().unwrap();
        assert!(range.matches(&semver::Version::new(7, 4, 3)));
        assert!(!range.matches(&semver::Version::new(8, 0, 0)));
        assert!(!range.matches(&semver::Version::new(6, 21, 5)));
    }

    #[test]
    fn test_parse_version_req_malformed_is_an_error() {
        let error = parse_version_req("not-a-version").unwrap_err();
        assert!(matches!(error, FbuildError::PackageError(_)), "{error}");
        assert!(error.to_string().contains("not-a-version"), "{error}");
        assert!(parse_version_req(">=").is_err());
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

    // FastLED/fbuild#2309: PlatformIO spells an exact pin as a bare version
    // (`7.4.2`) or `==`, allows space-separated comparator lists, and refuses
    // to install the latest version when the constraint cannot be parsed.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn platformio_version_pins_are_exact_and_malformed_specs_fail() {
        let client = client(&[
            lib("bblanchon", "ArduinoJson", "7.4.2"),
            lib("bblanchon", "ArduinoJson", "7.4.3"),
            lib("bblanchon", "ArduinoJson", "8.0.0"),
        ])
        .await;
        for (spec, expected) in [
            ("7.4.2", "7.4.2"),
            ("==7.4.2", "7.4.2"),
            (">=7.0.0 <8.0.0", "7.4.3"),
            ("^7.4.2", "7.4.3"),
        ] {
            let resolved = resolve_library_with(&client, "bblanchon", "ArduinoJson", Some(spec))
                .await
                .unwrap_or_else(|error| panic!("constraint {spec} should resolve: {error}"));
            assert_eq!(resolved.version, expected, "constraint {spec}");
        }
        let malformed =
            resolve_library_with(&client, "bblanchon", "ArduinoJson", Some("not-a-version"))
                .await
                .expect_err("an unparseable constraint must not fall back to the latest version");
        assert!(
            matches!(malformed, FbuildError::PackageError(_)),
            "{malformed}"
        );
        assert!(
            malformed.to_string().contains("not-a-version"),
            "{malformed}"
        );
    }
}
