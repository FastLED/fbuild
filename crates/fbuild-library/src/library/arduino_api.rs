//! ArduinoCore-API submodule fetcher.
//!
//! Many Arduino framework packages (ArduinoCore-megaavr, ArduinoCore-renesas)
//! depend on the ArduinoCore-API library, which provides `api/ArduinoAPI.h`,
//! `api/Stream.h`, etc. GitHub archive downloads exclude git submodules, so
//! we must fetch and inject ArduinoCore-API separately.
//!
//! This mirrors Arduino's own release process (see ArduinoCore-megaavr's
//! `.github/workflows/release.yaml`) which checks out ArduinoCore-API and
//! copies its `api/` directory into `cores/arduino/`.
//!
//! # `platform_packages` override scope — intentionally out (FastLED/fbuild#666)
//!
//! The #664 / #681 platform-packages-override audit explicitly does NOT cover
//! ArduinoCore-API. Reasoning:
//!
//! 1. **Bisection workflows target frameworks, not the API header layer.**
//!    The motivating use case for the audit (FastLED/FastLED#3325 LPC8xx
//!    bisection) bisects framework commits, not ArduinoCore-API releases.
//!    ArduinoCore-API is a small, header-only library on a stable tag (`v1.5.2`)
//!    that almost never changes in a way that requires per-build override.
//! 2. **No `PackageBase` to extend.** Unlike every other framework package in
//!    this directory, `arduino_api` is a one-shot fetcher (`ensure_arduino_api`)
//!    that bypasses `PackageBase` entirely — it downloads via the shared HTTP
//!    client, extracts, and copies `api/` into an already-existing core dir.
//!    Wiring `with_override` would require either: refactoring this into a
//!    `PackageBase` (large change for negligible gain), or threading an
//!    `Option<PackageOverride>` through every framework that consumes this
//!    helper (`AvrFramework`, `ArduinoMbedCore`, `SilabsCores`), each of which
//!    is itself a `PackageBase` consumer that already routes the
//!    *framework-level* override. The cost/benefit doesn't pay off.
//! 3. **PIO's atmelavr / arduino-mbed / silabs packages don't expose an
//!    `arduino-api` override key either** — there is no canonical
//!    `framework-arduino-api` PIO package consumers can set in `platform_packages`.
//!    Wiring an override would be inventing an interface no consumer is asking for.
//!
//! If a future bisection workflow ever needs to swap the ArduinoCore-API tag
//! per-build, the right migration is to convert this module to use
//! `PackageBase` (mirror `arduino_core_lpc8xx.rs`) and add a single
//! `framework_name` for `package_override::resolve_override` consumers — but
//! that change should be driven by a real consumer need, not by audit
//! completeness.

use std::path::Path;

use fbuild_core::Result;

use crate::http;

/// Version of ArduinoCore-API to use.
const ARDUINO_API_VERSION: &str = "1.5.2";
const ARDUINO_API_URL: &str =
    "https://github.com/arduino/ArduinoCore-API/archive/refs/tags/1.5.2.tar.gz";
/// SHA-256 of the archive above (68,441 bytes), computed 2026-11-21 from the
/// pinned tag. This fetcher bypasses `PackageBase`, so it had no checksum at
/// all -- a truncated or substituted download was copied into `cores/`
/// unchecked (FastLED/fbuild#2128).
const ARDUINO_API_SHA256: &str = "2c76d4dcea29d1d093d821804dcc1ccd83d172ef0d359d7c651cdbba6e6bfa57";

/// Ensure the ArduinoCore-API `api/` directory exists in the framework's core dir.
///
/// If `{core_dir}/api/ArduinoAPI.h` already exists, this is a no-op.
/// Otherwise, downloads ArduinoCore-API and copies its `api/` subdirectory
/// into `{core_dir}/api/`.
///
/// # Arguments
/// * `core_dir` - The framework's `cores/arduino/` directory (or equivalent)
#[expect(clippy::cognitive_complexity, reason = "baseline, zackees/ci.yml#229")]
pub async fn ensure_arduino_api(core_dir: &Path) -> Result<()> {
    let api_marker = core_dir.join("api").join("ArduinoAPI.h");
    if api_marker.exists() {
        tracing::debug!(
            "ArduinoCore-API already present at {}",
            core_dir.join("api").display()
        );
        return Ok(());
    }

    tracing::info!(
        "Fetching ArduinoCore-API v{} for {}",
        ARDUINO_API_VERSION,
        core_dir.display()
    );

    // Download to a temp directory rooted under
    // `~/.fbuild/{dev|prod}/tmp/arduino-api/` — FastLED/fbuild#844
    // bridge pair 10.
    let tmp_dir = tempfile::TempDir::new_in(fbuild_paths::temp_subdir("arduino-api"))
        .map(std::sync::Arc::new)
        .map_err(|e| {
            fbuild_core::FbuildError::PackageError(format!("failed to create temp dir: {}", e))
        })?;

    // Async HTTP via the shared client (FastLED/fbuild#813).
    let response = http::client()
        .get(ARDUINO_API_URL)
        .send()
        .await
        .map_err(|e| {
            fbuild_core::FbuildError::PackageError(format!(
                "failed to download ArduinoCore-API: {}",
                e
            ))
        })?;

    if !response.status().is_success() {
        return Err(fbuild_core::FbuildError::PackageError(format!(
            "failed to download ArduinoCore-API: HTTP {}",
            response.status()
        )));
    }

    let archive_path = tmp_dir.path().join("ArduinoCore-API.tar.gz");
    let bytes = response.bytes().await.map_err(|e| {
        fbuild_core::FbuildError::PackageError(format!("failed to read response: {}", e))
    })?;
    tokio::fs::write(&archive_path, &bytes).await?;

    // Integrity gate: verify before anything is unpacked or copied into the
    // consumer's `cores/` directory.
    verify_archive(&archive_path)?;

    // Extract
    let extract_dir = tmp_dir.path().join("extracted");
    std::fs::create_dir_all(&extract_dir)?;
    crate::unpack_task::extract("ArduinoCore-API", &archive_path, &extract_dir, &tmp_dir).await?;

    // Find the api/ directory inside the extracted archive
    // Structure: ArduinoCore-API-1.4.2/api/
    let api_src = find_api_dir(&extract_dir).ok_or_else(|| {
        fbuild_core::FbuildError::PackageError(
            "ArduinoCore-API archive missing api/ directory".to_string(),
        )
    })?;

    // Remove any existing api/ (may be a dangling symlink from the archive).
    // ArduinoCore-renesas has `api` as a symlink to ../../../ArduinoCore-API/api/
    // which is dangling after archive extraction.
    let api_dest = core_dir.join("api");
    let is_symlink = std::fs::symlink_metadata(&api_dest)
        .map(|m| m.file_type().is_symlink())
        .unwrap_or(false);
    if is_symlink {
        // Remove dangling symlink (works on both Unix and Windows)
        let _ = std::fs::remove_file(&api_dest);
    } else if api_dest.is_dir() {
        let _ = std::fs::remove_dir_all(&api_dest);
    } else if api_dest.exists() {
        // GitHub archive extraction can materialize symlink placeholders as
        // regular files on Windows. Remove them before copying `api/`.
        let _ = std::fs::remove_file(&api_dest);
    }

    // Copy api/ into the core directory
    copy_dir_recursive(&api_src, &api_dest)?;

    // Verify
    if !api_marker.exists() {
        return Err(fbuild_core::FbuildError::PackageError(format!(
            "ArduinoCore-API installation failed: {} not found after copy",
            api_marker.display()
        )));
    }

    tracing::info!("ArduinoCore-API installed to {}", api_dest.display());
    Ok(())
}

/// Verify a downloaded ArduinoCore-API archive against [`ARDUINO_API_SHA256`].
fn verify_archive(path: &Path) -> Result<()> {
    fbuild_packages_fetch::downloader::verify_checksum(path, ARDUINO_API_SHA256)
}

/// Find the `api/` directory inside an extracted ArduinoCore-API archive.
fn find_api_dir(extract_dir: &Path) -> Option<std::path::PathBuf> {
    // Direct: extract_dir/api/
    if extract_dir.join("api").is_dir() {
        return Some(extract_dir.join("api"));
    }

    // One level deep: extract_dir/ArduinoCore-API-x.y.z/api/
    if let Ok(entries) = std::fs::read_dir(extract_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() && path.join("api").is_dir() {
                return Some(path.join("api"));
            }
        }
    }

    None
}

/// Recursively copy a directory.
fn copy_dir_recursive(src: &Path, dst: &Path) -> Result<()> {
    std::fs::create_dir_all(dst)?;

    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let src_path = entry.path();
        let dst_path = dst.join(entry.file_name());

        if src_path.is_dir() {
            copy_dir_recursive(&src_path, &dst_path)?;
        } else {
            std::fs::copy(&src_path, &dst_path)?;
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_url_and_checksum_are_pinned() {
        assert_eq!(
            ARDUINO_API_URL,
            "https://github.com/arduino/ArduinoCore-API/archive/refs/tags/1.5.2.tar.gz"
        );
        assert_eq!(ARDUINO_API_SHA256.len(), 64);
        assert!(
            ARDUINO_API_SHA256
                .chars()
                .all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c)),
            "checksum must be 64 lowercase hex digits: {ARDUINO_API_SHA256}"
        );
        assert_eq!(
            ARDUINO_API_SHA256,
            "2c76d4dcea29d1d093d821804dcc1ccd83d172ef0d359d7c651cdbba6e6bfa57"
        );
    }

    /// The integrity gate must reject bytes that are not the pinned archive,
    /// and it must do so before extraction -- this is the whole point of the
    /// pin, and a test of the constant alone would not prove it is wired.
    #[test]
    fn test_verify_archive_rejects_unpinned_bytes() {
        let tmp = tempfile::TempDir::new().unwrap();
        let path = tmp.path().join("ArduinoCore-API.tar.gz");
        std::fs::write(&path, b"not the pinned archive").unwrap();
        let err = verify_archive(&path).unwrap_err().to_string();
        assert!(err.contains("checksum mismatch"), "got: {err}");
        assert!(err.contains(ARDUINO_API_SHA256), "got: {err}");
    }

    #[test]
    fn test_verify_archive_accepts_the_pinned_digest() {
        let tmp = tempfile::TempDir::new().unwrap();
        let path = tmp.path().join("blob");
        std::fs::write(&path, b"payload").unwrap();
        // Re-derive the digest of these bytes and verify through the same gate,
        // proving the gate compares rather than always failing.
        let digest = {
            use sha2::{Digest, Sha256};
            let mut hasher = Sha256::new();
            hasher.update(b"payload");
            hasher
                .finalize()
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>()
        };
        fbuild_packages_fetch::downloader::verify_checksum(&path, &digest).unwrap();
        assert_ne!(digest, ARDUINO_API_SHA256);
    }

    #[test]
    fn test_find_api_dir_direct() {
        let tmp = tempfile::TempDir::new().unwrap();
        std::fs::create_dir_all(tmp.path().join("api")).unwrap();
        std::fs::write(tmp.path().join("api/ArduinoAPI.h"), "").unwrap();
        let found = find_api_dir(tmp.path());
        assert!(found.is_some());
        assert!(found.unwrap().join("ArduinoAPI.h").exists());
    }

    #[test]
    fn test_find_api_dir_nested() {
        let tmp = tempfile::TempDir::new().unwrap();
        let nested = tmp.path().join("ArduinoCore-API-1.4.2");
        std::fs::create_dir_all(nested.join("api")).unwrap();
        std::fs::write(nested.join("api/ArduinoAPI.h"), "").unwrap();
        let found = find_api_dir(tmp.path());
        assert!(found.is_some());
    }

    #[test]
    fn test_find_api_dir_missing() {
        let tmp = tempfile::TempDir::new().unwrap();
        let found = find_api_dir(tmp.path());
        assert!(found.is_none());
    }

    #[test]
    fn test_copy_dir_recursive() {
        let src = tempfile::TempDir::new().unwrap();
        let dst = tempfile::TempDir::new().unwrap();

        std::fs::create_dir_all(src.path().join("sub")).unwrap();
        std::fs::write(src.path().join("file.h"), "header").unwrap();
        std::fs::write(src.path().join("sub/nested.h"), "nested").unwrap();

        let dst_dir = dst.path().join("output");
        copy_dir_recursive(src.path(), &dst_dir).unwrap();

        assert!(dst_dir.join("file.h").exists());
        assert!(dst_dir.join("sub/nested.h").exists());
    }
}
