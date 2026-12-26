//! Library download and extraction.
//!
//! Downloads libraries from GitHub URLs or the PlatformIO registry,
//! extracting them into the build directory's libs/ folder.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use fbuild_core::{FbuildError, Result};

use super::github_source::{GitHubSource, ensure_zip_archive};
use super::library_spec::LibrarySpec;
use super::registry;

/// Whether `spec` is already downloaded into `libs_dir` — the test
/// [`download_library`] uses to skip the network. Offline, so `fbuild install
/// --check` can ask it (FastLED/fbuild#1433).
pub fn is_downloaded(spec: &LibrarySpec, libs_dir: &Path) -> bool {
    let lib_dir = libs_dir.join(spec.install_dir_name());
    lib_dir.join("library.json").exists() && lib_dir.join("src").exists()
}

/// Download a library from its spec, returning the library directory.
///
/// - GitHub URL deps: download GitHub's zip archive of the `#ref` (default
///   branch without one), see [`GitHubSource::archive_url`]
/// - Registry deps: resolve via PlatformIO registry, download `.tar.gz`
///
/// Final layout: `libs_dir/{install_dir_name}/src/` contains library sources.
pub async fn download_library(spec: &LibrarySpec, libs_dir: &Path) -> Result<PathBuf> {
    let lib_name = spec.install_dir_name();
    let lib_dir = libs_dir.join(&lib_name);

    if is_downloaded(spec, libs_dir) {
        tracing::debug!("library {} already downloaded", spec.name);
        return Ok(lib_dir);
    }

    std::fs::create_dir_all(&lib_dir).map_err(|e| {
        FbuildError::PackageError(format!(
            "failed to create library dir {}: {}",
            lib_dir.display(),
            e
        ))
    })?;

    if let Some(ref github) = spec.github {
        download_github_library(github, &spec.name, &lib_dir).await?;
    } else {
        download_registry_library(spec, &lib_dir).await?;
    }

    // Apply compat patches for known framework incompatibilities
    patch_library_sources(&lib_dir);

    Ok(lib_dir)
}

/// Patch library source files for known framework compatibility issues.
///
/// On Xtensa (ESP32), `uint32_t` is `unsigned long` not `unsigned int`,
/// so `IPAddress(0U)` is ambiguous between `uint32_t` and pointer overloads.
/// We rewrite `IPAddress(0U)` → `IPAddress((uint32_t)0)` in source files.
fn patch_library_sources(lib_dir: &Path) {
    let src_dir = lib_dir.join("src");
    if !src_dir.exists() {
        return;
    }

    let patterns: &[(&str, &str)] = &[
        ("IPAddress(0U)", "IPAddress((uint32_t)0)"),
        ("IPAddress(0u)", "IPAddress((uint32_t)0)"),
    ];

    patch_dir_recursive(&src_dir, patterns);
}

fn patch_dir_recursive(dir: &Path, patterns: &[(&str, &str)]) {
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(_) => return,
    };

    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            patch_dir_recursive(&path, patterns);
        } else if matches!(
            path.extension().and_then(|e| e.to_str()),
            Some("cpp" | "c" | "h" | "hpp")
        ) {
            if let Ok(content) = std::fs::read_to_string(&path) {
                let mut patched = content.clone();
                for (from, to) in patterns {
                    patched = patched.replace(from, to);
                }
                if patched != content {
                    let _ = std::fs::write(&path, &patched);
                    tracing::debug!("patched {}", path.display());
                }
            }
        }
    }
}

/// A private directory for one extraction, on the same filesystem as `lib_dir`
/// so that the result can be renamed into place. The unpacking thread shares
/// it, so a cancelled install cannot write into the next one's files.
fn private_extract_dir(lib_dir: &Path) -> Result<Arc<tempfile::TempDir>> {
    Ok(Arc::new(
        tempfile::Builder::new()
            .prefix("_extract")
            .tempdir_in(lib_dir)?,
    ))
}

/// Download a library from GitHub's archive of its ref.
async fn download_github_library(github: &GitHubSource, name: &str, lib_dir: &Path) -> Result<()> {
    let archive_url = github.archive_url();
    tracing::info!("downloading {} from {}", name, archive_url);

    let download_dir = lib_dir.join("_download");
    std::fs::create_dir_all(&download_dir)?;

    let archive_path = crate::downloader::download_file(&archive_url, &download_dir).await?;
    ensure_zip_archive(&archive_path, &archive_url)?;

    // Extract
    let extract_dir = private_extract_dir(lib_dir)?;
    crate::unpack_task::extract(name, &archive_path, extract_dir.path(), &extract_dir).await?;

    // Find the actual source directory (GitHub archives have a top-level dir)
    let src_dir = find_extracted_root(extract_dir.path());

    // Move to final location
    let final_src = lib_dir.join("src");
    if final_src.exists() {
        std::fs::remove_dir_all(&final_src)?;
    }
    fbuild_core::platform::fs::rename_path(&src_dir, &final_src)
        .map_err(|e| FbuildError::PackageError(format!("failed to move library source: {}", e)))?;

    // Clean up
    let _ = std::fs::remove_dir_all(&download_dir);
    drop(extract_dir);

    // Write library.json metadata
    write_library_json(
        lib_dir,
        name,
        &github.owner,
        "github",
        github.reference.as_deref().unwrap_or(""),
    )?;

    Ok(())
}

/// Download a library from the PlatformIO registry.
async fn download_registry_library(spec: &LibrarySpec, lib_dir: &Path) -> Result<()> {
    tracing::info!("resolving {} from fbuild's registry index", spec.name);

    let resolved =
        registry::resolve_library(&spec.owner, &spec.name, spec.version.as_deref()).await?;

    tracing::info!(
        "downloading {}/{}@{}",
        resolved.owner,
        resolved.name,
        resolved.version
    );

    let download_dir = lib_dir.join("_download");
    std::fs::create_dir_all(&download_dir)?;

    let archive_path =
        crate::downloader::download_file(&resolved.download_url, &download_dir).await?;

    // Extract
    let extract_dir = private_extract_dir(lib_dir)?;
    crate::unpack_task::extract(&spec.name, &archive_path, extract_dir.path(), &extract_dir)
        .await?;

    // Find the actual source directory
    let src_dir = find_extracted_root(extract_dir.path());

    // Move to final location
    let final_src = lib_dir.join("src");
    if final_src.exists() {
        std::fs::remove_dir_all(&final_src)?;
    }
    fbuild_core::platform::fs::rename_path(&src_dir, &final_src)
        .map_err(|e| FbuildError::PackageError(format!("failed to move library source: {}", e)))?;

    // Clean up
    let _ = std::fs::remove_dir_all(&download_dir);
    drop(extract_dir);

    // Write library.json metadata
    write_library_json(
        lib_dir,
        &resolved.name,
        &resolved.owner,
        "registry",
        &resolved.version,
    )?;

    Ok(())
}

/// Find the root directory inside an extracted archive.
///
/// Archives often have a single top-level directory (e.g., `FastLED-main/`).
fn find_extracted_root(extract_dir: &Path) -> PathBuf {
    if let Ok(entries) = std::fs::read_dir(extract_dir) {
        let items: Vec<_> = entries.flatten().collect();
        if items.len() == 1 && items[0].path().is_dir() {
            return items[0].path();
        }
    }
    extract_dir.to_path_buf()
}

/// Write library metadata JSON.
fn write_library_json(
    lib_dir: &Path,
    name: &str,
    owner: &str,
    source: &str,
    version: &str,
) -> Result<()> {
    let info = serde_json::json!({
        "name": name,
        "owner": owner,
        "source": source,
        "version": version,
    });

    let path = lib_dir.join("library.json");
    let content = serde_json::to_string_pretty(&info).map_err(|e| {
        FbuildError::PackageError(format!("failed to serialize library info: {}", e))
    })?;

    std::fs::write(&path, content).map_err(|e| {
        FbuildError::PackageError(format!(
            "failed to write library.json to {}: {}",
            path.display(),
            e
        ))
    })?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_find_extracted_root_single_dir() {
        let tmp = tempfile::TempDir::new().unwrap();
        let subdir = tmp.path().join("FastLED-main");
        std::fs::create_dir_all(&subdir).unwrap();
        std::fs::write(subdir.join("library.json"), "{}").unwrap();

        assert_eq!(find_extracted_root(tmp.path()), subdir);
    }

    #[test]
    fn test_find_extracted_root_multiple_items() {
        let tmp = tempfile::TempDir::new().unwrap();
        std::fs::create_dir_all(tmp.path().join("dir1")).unwrap();
        std::fs::create_dir_all(tmp.path().join("dir2")).unwrap();

        // Multiple items → return extract dir itself
        assert_eq!(find_extracted_root(tmp.path()), tmp.path().to_path_buf());
    }

    /// A GitHub dependency without a ref is pinned, as PlatformIO pins it:
    /// once installed it is reused without a network call until the build
    /// directory is cleaned (`fbuild clean` / `--clean`). The repository
    /// does not exist, so any download attempt would fail (#2042).
    #[tokio::test]
    async fn default_branch_install_is_pinned_until_clean() {
        let tmp = tempfile::TempDir::new().unwrap();
        let spec = LibrarySpec::parse("https://github.com/fbuild-no-such-owner-2042/no-such-repo")
            .unwrap();
        assert_eq!(spec.github.as_ref().unwrap().reference, None);
        let lib_dir = tmp.path().join(spec.install_dir_name());
        std::fs::create_dir_all(lib_dir.join("src")).unwrap();
        std::fs::write(lib_dir.join("src").join("pinned.h"), "// first install").unwrap();
        write_library_json(&lib_dir, "no-such-repo", "o", "github", "").unwrap();

        let dir = download_library(&spec, tmp.path()).await.unwrap();
        assert_eq!(dir, lib_dir);
        assert_eq!(
            std::fs::read_to_string(dir.join("src").join("pinned.h")).unwrap(),
            "// first install"
        );
    }

    #[test]
    fn test_write_library_json() {
        let tmp = tempfile::TempDir::new().unwrap();
        write_library_json(tmp.path(), "FastLED", "fastled", "registry", "3.7.8").unwrap();

        let content = std::fs::read_to_string(tmp.path().join("library.json")).unwrap();
        assert!(content.contains("FastLED"));
        assert!(content.contains("fastled"));
        assert!(content.contains("3.7.8"));
    }
}
