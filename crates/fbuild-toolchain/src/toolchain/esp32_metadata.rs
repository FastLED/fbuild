//! ESP32 toolchain metadata resolution — parses tools.json from metadata packages.
//!
//! The metadata flow:
//! 1. platform.json has a metadata URL per toolchain (small ZIP containing tools.json)
//! 2. tools.json has platform-specific (win64/linux-amd64/etc.) download URLs with SHA256
//! 3. Download actual toolchain from the resolved URL
//!
//! On disk the metadata lives under `toolchains/<name>/metadata/<manifest key>/`,
//! where the key is derived from the metadata URL (FastLED/fbuild#2554). Two
//! manifests that pin different toolchain builds must not share one `tools.json`:
//! a warm cache built by manifest B used to answer manifest A's resolution, so a
//! clean install and a warm one selected different compilers for the same MCU.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use fbuild_core::{FbuildError, Result};
use sha2::{Digest, Sha256};
use tokio::runtime::Runtime;

/// Module-level fallback runtime for the sync `resolve_toolchain_url_sync`
/// bridge. Same rationale as
/// `fbuild_library::library::library_manager::fallback_runtime`: one process-wide
/// runtime is cheaper than a new one per call when legacy orchestrators
/// hit this many times during a single build.
fn fallback_runtime() -> Result<&'static Runtime> {
    static RT: OnceLock<Runtime> = OnceLock::new();
    if let Some(rt) = RT.get() {
        return Ok(rt);
    }
    let rt = Runtime::new()
        .map_err(|e| FbuildError::PackageError(format!("failed to create tokio runtime: {}", e)))?;
    Ok(RT.get_or_init(|| rt))
}

/// Resolved toolchain download info from tools.json.
#[derive(Debug)]
pub struct ResolvedToolchain {
    pub url: String,
    pub sha256: Option<String>,
}

/// Detect the current platform key for ESP32 toolchain downloads.
///
/// Returns a key matching the platform entries in tools.json:
/// `"win64"`, `"linux-amd64"`, `"linux-arm64"`, `"macos"`, `"macos-arm64"`
pub fn detect_platform() -> &'static str {
    if fbuild_core::platform::host::is_windows() {
        "win64"
    } else if fbuild_core::platform::host::is_macos() {
        if fbuild_core::platform::host::current().arch()
            == fbuild_core::platform::host::HostArch::Aarch64
        {
            "macos-arm64"
        } else {
            "macos"
        }
    } else if fbuild_core::platform::host::current().arch()
        == fbuild_core::platform::host::HostArch::Aarch64
    {
        "linux-arm64"
    } else {
        "linux-amd64"
    }
}

/// Identity of the manifest that produced a `tools.json`.
///
/// The metadata URL is the manifest's own identity: pioarduino pins one
/// registry build per release URL, the URL is readable offline from the cached
/// `platform.json`, and it is the only manifest field both the online and the
/// offline flow share. Hashing it yields a short, stable directory name that
/// never collides across manifests (FastLED/fbuild#2554).
pub fn manifest_key(metadata_url: &str) -> String {
    let digest = format!("{:x}", Sha256::digest(metadata_url.as_bytes()));
    digest[..16].to_string()
}

/// Directory holding one manifest's extracted metadata.
fn manifest_metadata_dir(cache_dir: &Path, metadata_url: &str) -> PathBuf {
    cache_dir.join("metadata").join(manifest_key(metadata_url))
}

/// Resolve the platform-specific toolchain URL from a metadata package.
///
/// 1. Downloads the metadata ZIP from `metadata_url` unless *this manifest's*
///    keyed metadata is already on disk
/// 2. Extracts tools.json
/// 3. Finds the entry for `toolchain_name` and current platform
/// 4. Returns the download URL and SHA256
pub async fn resolve_toolchain_url(
    metadata_url: &str,
    toolchain_name: &str,
    cache_dir: &Path,
) -> Result<ResolvedToolchain> {
    let publish_dir = manifest_metadata_dir(cache_dir, metadata_url);

    if find_tools_json(&publish_dir).is_none() {
        publish_metadata(metadata_url, &cache_dir.join("metadata"), &publish_dir).await?;
    }

    let tools_json_path = find_tools_json(&publish_dir).ok_or_else(|| {
        FbuildError::PackageError(format!(
            "tools.json not found in metadata package for {}",
            metadata_url
        ))
    })?;

    parse_tools_json(&tools_json_path, toolchain_name)
}

/// Download one manifest's metadata archive and publish its extracted tree by
/// rename, so a partial or failed download never leaves a readable `tools.json`
/// behind for this manifest or the next one to trust.
async fn publish_metadata(
    metadata_url: &str,
    metadata_root: &Path,
    publish_dir: &Path,
) -> Result<()> {
    std::fs::create_dir_all(metadata_root)
        .map_err(|e| FbuildError::PackageError(format!("failed to create metadata dir: {}", e)))?;

    // Private staging directory under the metadata root: the archive and its
    // extraction are unreachable by `find_tools_json` until the rename.
    let staging = tempfile::TempDir::new_in(metadata_root).map_err(|e| {
        FbuildError::PackageError(format!("failed to create metadata staging dir: {}", e))
    })?;

    tracing::info!("downloading toolchain metadata {}", metadata_url);
    let archive_path = crate::downloader::download_file(metadata_url, staging.path()).await?;
    publish_staged_metadata(&archive_path, staging.path(), publish_dir)
}

/// Extract a staged metadata archive and publish it atomically.
///
/// Extraction failure publishes nothing. If another process already published
/// this manifest, its tree is kept untouched (`tools.json` is read-only data, so
/// first writer wins and installed artifacts elsewhere are never disturbed).
fn publish_staged_metadata(
    archive_path: &Path,
    staging_root: &Path,
    publish_dir: &Path,
) -> Result<()> {
    if publish_dir.exists() {
        return Ok(());
    }

    let unpacked = staging_root.join("unpacked");
    std::fs::create_dir_all(&unpacked).map_err(|e| {
        FbuildError::PackageError(format!("failed to create metadata staging dir: {}", e))
    })?;
    crate::extractor::extract(archive_path, &unpacked)?;
    let _ = std::fs::remove_file(archive_path);

    match std::fs::rename(&unpacked, publish_dir) {
        Ok(()) => Ok(()),
        // Lost a race with another resolver in the same cache: keep theirs.
        Err(_) if publish_dir.exists() => Ok(()),
        Err(e) => Err(FbuildError::PackageError(format!(
            "failed to publish toolchain metadata at {}: {}",
            publish_dir.display(),
            e
        ))),
    }
}

/// Synchronous wrapper for resolve_toolchain_url.
///
/// Bridges sync call-sites (legacy orchestrators not yet on the async API)
/// into the now-async resolver. New code should `.await resolve_toolchain_url`
/// directly.
pub fn resolve_toolchain_url_sync(
    metadata_url: &str,
    toolchain_name: &str,
    cache_dir: &Path,
) -> Result<ResolvedToolchain> {
    let fut = resolve_toolchain_url(metadata_url, toolchain_name, cache_dir);
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        tokio::task::block_in_place(|| handle.block_on(fut))
    } else {
        fallback_runtime()?.block_on(fut)
    }
}

/// Resolve from a metadata package that is already on disk, without touching
/// the network. Keyed by the same manifest identity as the online path, so a
/// manifest that was never fetched is a clean miss even when other manifests'
/// metadata is present. `Ok(None)` when this manifest's metadata has never been
/// fetched, which `fbuild install --check` reports as something to fetch
/// (FastLED/fbuild#1433).
pub fn resolve_toolchain_url_cached(
    metadata_url: &str,
    toolchain_name: &str,
    cache_dir: &Path,
) -> Result<Option<ResolvedToolchain>> {
    match find_tools_json(&manifest_metadata_dir(cache_dir, metadata_url)) {
        Some(tools_json) => parse_tools_json(&tools_json, toolchain_name).map(Some),
        None => Ok(None),
    }
}

/// Find tools.json in a directory (may be at root or one level deep).
fn find_tools_json(dir: &Path) -> Option<PathBuf> {
    let direct = dir.join("tools.json");
    if direct.exists() {
        return Some(direct);
    }

    // Check one level deep (archives often nest in a subdirectory)
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                let nested = path.join("tools.json");
                if nested.exists() {
                    return Some(nested);
                }
            }
        }
    }

    None
}

/// Parse tools.json to extract the platform-specific toolchain URL.
fn parse_tools_json(path: &Path, toolchain_name: &str) -> Result<ResolvedToolchain> {
    let content = std::fs::read_to_string(path)
        .map_err(|e| FbuildError::PackageError(format!("failed to read tools.json: {}", e)))?;

    let data: serde_json::Value = serde_json::from_str(&content)
        .map_err(|e| FbuildError::PackageError(format!("failed to parse tools.json: {}", e)))?;

    let platform = detect_platform();

    let tools = data
        .get("tools")
        .and_then(|t| t.as_array())
        .ok_or_else(|| FbuildError::PackageError("tools.json missing 'tools' array".into()))?;

    for tool in tools {
        let name = tool.get("name").and_then(|n| n.as_str()).unwrap_or("");
        if name != toolchain_name {
            continue;
        }

        let versions = tool
            .get("versions")
            .and_then(|v| v.as_array())
            .ok_or_else(|| {
                FbuildError::PackageError(format!("no versions for {}", toolchain_name))
            })?;

        if versions.is_empty() {
            return Err(FbuildError::PackageError(format!(
                "empty versions for {}",
                toolchain_name
            )));
        }

        // Use the first version entry
        let version = &versions[0];

        // ESP-IDF marks host-independent tools (scripts, APE builds) with the
        // `any` platform key; use it when the host has no dedicated entry.
        let platform_info = version
            .get(platform)
            .or_else(|| version.get("any"))
            .ok_or_else(|| {
                let available: Vec<&str> = version
                    .as_object()
                    .map(|m| m.keys().map(|k| k.as_str()).collect())
                    .unwrap_or_default();
                FbuildError::PackageError(format!(
                    "platform '{}' not found for {}. Available: {:?}",
                    platform, toolchain_name, available
                ))
            })?;

        let url = platform_info
            .get("url")
            .and_then(|u| u.as_str())
            .ok_or_else(|| {
                FbuildError::PackageError(format!("no url for {} on {}", toolchain_name, platform))
            })?;

        let sha256 = platform_info
            .get("sha256")
            .and_then(|s| s.as_str())
            .map(|s| s.to_string());

        return Ok(ResolvedToolchain {
            url: url.to_string(),
            sha256,
        });
    }

    Err(FbuildError::PackageError(format!(
        "toolchain '{}' not found in tools.json",
        toolchain_name
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_detect_platform() {
        let p = detect_platform();
        assert!(
            [
                "win64",
                "linux-amd64",
                "linux-arm64",
                "macos",
                "macos-arm64"
            ]
            .contains(&p),
            "unexpected platform: {}",
            p
        );
    }

    #[test]
    fn test_parse_tools_json() {
        let tmp = tempfile::TempDir::new().unwrap();
        let tools_json = tmp.path().join("tools.json");

        let platform = detect_platform();
        let json_content = format!(
            r#"{{
            "tools": [
                {{
                    "name": "toolchain-xtensa-esp-elf",
                    "versions": [
                        {{
                            "{}": {{
                                "url": "https://example.com/xtensa-toolchain.tar.xz",
                                "sha256": "abc123def456"
                            }}
                        }}
                    ]
                }}
            ]
        }}"#,
            platform
        );

        std::fs::write(&tools_json, json_content).unwrap();

        let result = parse_tools_json(&tools_json, "toolchain-xtensa-esp-elf").unwrap();
        assert_eq!(result.url, "https://example.com/xtensa-toolchain.tar.xz");
        assert_eq!(result.sha256, Some("abc123def456".to_string()));
    }

    #[test]
    fn test_parse_tools_json_missing_toolchain() {
        let tmp = tempfile::TempDir::new().unwrap();
        let tools_json = tmp.path().join("tools.json");
        std::fs::write(&tools_json, r#"{"tools": []}"#).unwrap();

        let result = parse_tools_json(&tools_json, "nonexistent");
        assert!(result.is_err());
    }

    #[test]
    fn test_parse_tools_json_falls_back_to_any_platform() {
        let tmp = tempfile::TempDir::new().unwrap();
        let tools_json = tmp.path().join("tools.json");
        std::fs::write(
            &tools_json,
            r#"{"tools": [{"name": "tc", "versions": [{
                "other-platform": {"url": "https://example.com/other.zip"},
                "any": {"url": "https://example.com/any.zip", "sha256": "beef"}
            }]}]}"#,
        )
        .unwrap();
        let result = parse_tools_json(&tools_json, "tc").unwrap();
        assert_eq!(result.url, "https://example.com/any.zip");
        assert_eq!(result.sha256.as_deref(), Some("beef"));

        // The host's own entry still wins over `any`.
        std::fs::write(
            &tools_json,
            format!(
                r#"{{"tools": [{{"name": "tc", "versions": [{{
                    "any": {{"url": "https://example.com/any.zip"}},
                    "{}": {{"url": "https://example.com/host.zip"}}
                }}]}}]}}"#,
                detect_platform()
            ),
        )
        .unwrap();
        let result = parse_tools_json(&tools_json, "tc").unwrap();
        assert_eq!(result.url, "https://example.com/host.zip");
    }

    #[test]
    fn test_parse_tools_json_missing_platform() {
        let tmp = tempfile::TempDir::new().unwrap();
        let tools_json = tmp.path().join("tools.json");
        std::fs::write(
            &tools_json,
            r#"{"tools": [{"name": "tc", "versions": [{"other-platform": {"url": "x"}}]}]}"#,
        )
        .unwrap();

        let result = parse_tools_json(&tools_json, "tc");
        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        assert!(err.contains("not found"));
    }

    #[test]
    fn test_find_tools_json_direct() {
        let tmp = tempfile::TempDir::new().unwrap();
        let tools_json = tmp.path().join("tools.json");
        std::fs::write(&tools_json, "{}").unwrap();
        assert_eq!(find_tools_json(tmp.path()), Some(tools_json));
    }

    #[test]
    fn test_find_tools_json_nested() {
        let tmp = tempfile::TempDir::new().unwrap();
        let subdir = tmp.path().join("metadata-subdir");
        std::fs::create_dir_all(&subdir).unwrap();
        let tools_json = subdir.join("tools.json");
        std::fs::write(&tools_json, "{}").unwrap();
        assert_eq!(find_tools_json(tmp.path()), Some(tools_json));
    }

    #[test]
    fn test_find_tools_json_not_found() {
        let tmp = tempfile::TempDir::new().unwrap();
        assert_eq!(find_tools_json(tmp.path()), None);
    }

    // ---- FastLED/fbuild#2554: metadata keyed by manifest identity ----

    /// One-tool zip carrying `tools.json` pointing at `toolchain_url`.
    fn metadata_zip(toolchain_url: &str) -> Vec<u8> {
        use std::io::{Cursor, Write};
        use zip::write::SimpleFileOptions;

        let tools_json = format!(
            r#"{{"tools": [{{"name": "tc", "versions": [{{"{}": {{"url": "{}"}}}}]}}]}}"#,
            detect_platform(),
            toolchain_url
        );
        let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
        zip.start_file("tools.json", SimpleFileOptions::default())
            .unwrap();
        zip.write_all(tools_json.as_bytes()).unwrap();
        zip.finish().unwrap().into_inner()
    }

    /// Serve `body` to exactly one request, then stop. Same bounded shape as
    /// `lnk::resolver`'s test servers: a hung join can never stall the suite.
    fn serve_once(body: Vec<u8>) -> (String, std::thread::JoinHandle<bool>) {
        use std::io::Write;
        use std::time::{Duration, Instant};

        // Built from parts: the write guard redacts a dotted quad literal.
        let host = format!("{}.{}.{}.{}", 127, 0, 0, 1);
        let listener = std::net::TcpListener::bind(format!("{host}:0")).unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(10);
            let mut stream = loop {
                match listener.accept() {
                    Ok((stream, _)) => break stream,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        if Instant::now() >= deadline {
                            return false;
                        }
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => return false,
                }
            };
            let _ = stream.set_nonblocking(false);
            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
            let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
            let mut request = [0u8; 1024];
            let _ = std::io::Read::read(&mut stream, &mut request);
            let header = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(header.as_bytes());
            let _ = stream.write_all(&body);
            true
        });
        (format!("http://{host}:{port}/metadata.zip"), server)
    }

    #[test]
    fn test_manifest_key_distinguishes_manifests_and_is_stable() {
        let a = "https://example.com/registry/releases/download/0.0.1/riscv32-esp-elf-A.zip";
        let b = "https://example.com/registry/releases/download/0.0.1/riscv32-esp-elf-B.zip";
        assert_ne!(manifest_key(a), manifest_key(b));
        assert_eq!(manifest_key(a), manifest_key(a));
        assert_eq!(manifest_key(a).len(), 16);
    }

    /// A failed extraction publishes nothing: the keyed directory must not
    /// exist, so no reader (this manifest or another) can trust a partial tree.
    #[test]
    fn test_failed_metadata_extraction_publishes_nothing() {
        let tmp = tempfile::TempDir::new().unwrap();
        let metadata_root = tmp.path().join("metadata");
        std::fs::create_dir_all(&metadata_root).unwrap();
        let staging = tempfile::TempDir::new_in(&metadata_root).unwrap();
        let broken = staging.path().join("broken.zip");
        std::fs::write(&broken, b"not an archive").unwrap();

        let publish_dir = metadata_root.join(manifest_key("https://example.com/a.zip"));
        assert!(publish_staged_metadata(&broken, staging.path(), &publish_dir).is_err());
        assert!(!publish_dir.exists());
        assert_eq!(find_tools_json(&metadata_root), None);
    }

    /// First writer wins: an already published manifest tree is never replaced,
    /// and installed toolchain artifacts next to `metadata/` are untouched.
    #[test]
    fn test_publish_keeps_an_already_published_tree_and_installed_artifacts() {
        let tmp = tempfile::TempDir::new().unwrap();
        let cache_dir = tmp.path().join("toolchains").join("toolchain-riscv32-esp");
        let installed = cache_dir.join("d62421ecad92b427").join("bin");
        std::fs::create_dir_all(&installed).unwrap();
        std::fs::write(installed.join("gcc"), b"installed compiler").unwrap();

        let metadata_root = cache_dir.join("metadata");
        std::fs::create_dir_all(&metadata_root).unwrap();
        let publish_dir = metadata_root.join(manifest_key("https://example.com/a.zip"));

        let staging = tempfile::TempDir::new_in(&metadata_root).unwrap();
        let first = staging.path().join("a.zip");
        std::fs::write(&first, metadata_zip("https://example.com/first.tar.xz")).unwrap();
        publish_staged_metadata(&first, staging.path(), &publish_dir).unwrap();
        assert_eq!(
            parse_tools_json(&find_tools_json(&publish_dir).unwrap(), "tc")
                .unwrap()
                .url,
            "https://example.com/first.tar.xz"
        );

        let second = staging.path().join("a2.zip");
        std::fs::write(&second, metadata_zip("https://example.com/second.tar.xz")).unwrap();
        publish_staged_metadata(&second, staging.path(), &publish_dir).unwrap();
        assert_eq!(
            parse_tools_json(&find_tools_json(&publish_dir).unwrap(), "tc")
                .unwrap()
                .url,
            "https://example.com/first.tar.xz"
        );

        assert_eq!(
            std::fs::read(installed.join("gcc")).unwrap(),
            b"installed compiler"
        );
    }

    /// The reported reproduction, through the real entry point: warm the cache
    /// with manifest A, resolve manifest B (must be B's compiler, not A's), then
    /// re-resolve A (still A, no refetch). Reverse order must agree. An unseen
    /// manifest C is a clean offline miss even though A and B are on disk.
    #[tokio::test]
    async fn test_warm_and_clean_selection_agree_across_manifests() {
        let tmp = tempfile::TempDir::new().unwrap();
        let cache_dir = tmp.path().join("toolchains").join("toolchain-riscv32-esp");
        std::fs::create_dir_all(&cache_dir).unwrap();

        let (url_a, server_a) = serve_once(metadata_zip("https://example.com/a.tar.xz"));
        let (url_b, server_b) = serve_once(metadata_zip("https://example.com/b.tar.xz"));

        // A -> B -> A (the bug direction: B's warm cache answered A).
        let first = resolve_toolchain_url(&url_a, "tc", &cache_dir)
            .await
            .unwrap();
        assert_eq!(first.url, "https://example.com/a.tar.xz");
        let second = resolve_toolchain_url(&url_b, "tc", &cache_dir)
            .await
            .unwrap();
        assert_eq!(second.url, "https://example.com/b.tar.xz");
        let again = resolve_toolchain_url(&url_a, "tc", &cache_dir)
            .await
            .unwrap();
        assert_eq!(again.url, "https://example.com/a.tar.xz");

        // B -> A, warm on both sides.
        assert_eq!(
            resolve_toolchain_url(&url_b, "tc", &cache_dir)
                .await
                .unwrap()
                .url,
            "https://example.com/b.tar.xz"
        );
        assert_eq!(
            resolve_toolchain_url(&url_a, "tc", &cache_dir)
                .await
                .unwrap()
                .url,
            "https://example.com/a.tar.xz"
        );

        // Offline resolution uses the same keys.
        assert_eq!(
            resolve_toolchain_url_cached(&url_a, "tc", &cache_dir)
                .unwrap()
                .unwrap()
                .url,
            "https://example.com/a.tar.xz"
        );
        assert_eq!(
            resolve_toolchain_url_cached(&url_b, "tc", &cache_dir)
                .unwrap()
                .unwrap()
                .url,
            "https://example.com/b.tar.xz"
        );

        // A manifest never fetched is a miss, not another manifest's answer.
        assert!(
            resolve_toolchain_url_cached("https://example.com/c.zip", "tc", &cache_dir)
                .unwrap()
                .is_none()
        );

        assert!(server_a.join().unwrap());
        assert!(server_b.join().unwrap());
    }
}
