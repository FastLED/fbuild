//! Archive extraction: tar.gz, tar.bz2, tar.xz, tar.zst, zip.
//!
//! All extraction is pure Rust — no subprocess calls.

use std::path::Path;

use fbuild_core::path::NormalizedPath;
use fbuild_core::{FbuildError, Result};

use crate::unpack_task::UnpackMonitor;

/// Check the actual extracted layout before an installer marks it complete.
fn validate_extraction_tree(root: &Path, destination: &Path, required: bool) -> Result<()> {
    const LEGACY_DIRECTORY_UNITS: usize = 248;
    const LEGACY_FILE_UNITS: usize = 260;
    if !required {
        return Ok(());
    }
    let destination = NormalizedPath::new(destination);
    let source = NormalizedPath::new(root);
    for entry in walkdir::WalkDir::new(root).follow_links(false) {
        let entry = entry.map_err(|error| {
            FbuildError::PackageError(format!(
                "could not validate extracted Windows paths: {error}"
            ))
        })?;
        let limit = if entry.file_type().is_dir() {
            LEGACY_DIRECTORY_UNITS
        } else {
            LEGACY_FILE_UNITS
        };
        let relative = NormalizedPath::new(entry.path())
            .relative_to(&source)
            .ok_or_else(|| {
                FbuildError::PackageError(format!(
                    "extracted Windows path is outside the source directory: {}",
                    entry.path().display()
                ))
            })?;
        let path = destination.join(relative);
        if fbuild_core::platform::fs::legacy_path_units(&path) + 1 > limit {
            return Err(FbuildError::PackageError(format!(
                "Windows short-path fallback cannot safely use extracted path {}. Run fbuild --fix-win or use a shorter package location.",
                path.display()
            )));
        }
    }
    Ok(())
}

pub(crate) fn validate_extraction(root: &Path) -> Result<()> {
    validate_extraction_at(root, root)
}

/// Check the legacy Windows limits before copying an extracted tree to its install path.
pub fn validate_extraction_at(root: &Path, destination: &Path) -> Result<()> {
    validate_extraction_tree(
        root,
        destination,
        fbuild_paths::long_paths::current_resolution()
            .is_some_and(|resolution| resolution.observation.requires_fallback()),
    )
}

/// Extract an archive into the given directory.
///
/// Supported formats: .tar.gz, .tgz, .tar.bz2, .tar.xz, .txz, .tar.zst, .zip
///
/// Blocks for as long as it takes; async code uses
/// [`unpack_task::extract`](crate::unpack_task::extract).
pub fn extract(archive_path: &Path, dest_dir: &Path) -> Result<()> {
    extract_monitored(archive_path, dest_dir, &UnpackMonitor::default())
}

pub(crate) fn extract_monitored(
    archive_path: &Path,
    dest_dir: &Path,
    monitor: &UnpackMonitor,
) -> Result<()> {
    unpack(archive_path, dest_dir, monitor)?;
    validate_extraction(dest_dir)
}

pub(crate) fn unpack(archive_path: &Path, dest_dir: &Path, monitor: &UnpackMonitor) -> Result<()> {
    let name = archive_path
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .to_lowercase();

    if name.ends_with(".tar.gz") || name.ends_with(".tgz") {
        extract_tar_gz(archive_path, dest_dir, monitor)
    } else if name.ends_with(".tar.bz2") {
        extract_tar_bz2(archive_path, dest_dir, monitor)
    } else if name.ends_with(".tar.xz") || name.ends_with(".txz") {
        extract_tar_xz(archive_path, dest_dir, monitor)
    } else if name.ends_with(".tar.zst") {
        extract_tar_zst(archive_path, dest_dir, monitor)
    } else if name.ends_with(".zip") {
        extract_zip(archive_path, dest_dir, monitor)
    } else {
        Err(FbuildError::PackageError(format!(
            "unsupported archive format: {}",
            name
        )))
    }
}

/// Give every APE (Actually Portable Executable) host tool under `root` an
/// exec bit, returning how many files were inspected and found to be APE.
///
/// Zip archives built without Unix attributes (DOS-attribute or no-attribute
/// entries) extract with mode 0644, so a package shipping one `tool.com` APE
/// for every host would be unrunnable on Linux/macOS. Only regular files whose
/// first bytes carry an APE magic are touched (an 8-byte read each), symlinks
/// are never followed, and the call is a no-op on Windows.
pub fn mark_ape_executables(root: &Path) -> Result<usize> {
    let mut marked = 0;
    let mut pending = vec![root.to_path_buf()];
    while let Some(dir) = pending.pop() {
        let entries = std::fs::read_dir(&dir).map_err(|e| {
            FbuildError::PackageError(format!("failed to read {}: {}", dir.display(), e))
        })?;
        for entry in entries {
            let entry = entry?;
            // `DirEntry::file_type` does not follow symlinks.
            let file_type = entry.file_type()?;
            let path = entry.path();
            if file_type.is_dir() {
                pending.push(path);
            } else if file_type.is_file() && fbuild_core::platform::ape::is_ape_file(&path) {
                fbuild_core::platform::fs::ensure_executable(&path).map_err(|e| {
                    FbuildError::PackageError(format!(
                        "failed to mark APE {} executable: {}",
                        path.display(),
                        e
                    ))
                })?;
                marked += 1;
            }
        }
    }
    Ok(marked)
}

/// Extract a `.zip` archive. Public so callers (e.g. lnk materializer)
/// can dispatch without depending on the source file's extension.
pub fn extract_zip_public(archive_path: &Path, dest_dir: &Path) -> Result<()> {
    extract_zip(archive_path, dest_dir, &UnpackMonitor::default())?;
    validate_extraction(dest_dir)
}

/// Extract a `.tar.gz` archive. Public so callers (e.g. lnk materializer)
/// can dispatch without depending on the source file's extension.
pub fn extract_tar_gz_public(archive_path: &Path, dest_dir: &Path) -> Result<()> {
    extract_tar_gz(archive_path, dest_dir, &UnpackMonitor::default())?;
    validate_extraction(dest_dir)
}

fn extract_tar_gz(archive_path: &Path, dest_dir: &Path, monitor: &UnpackMonitor) -> Result<()> {
    let file = monitor.open(archive_path)?;
    let decoder = flate2::read::GzDecoder::new(file);
    let mut archive = tar::Archive::new(decoder);
    archive.unpack(dest_dir).map_err(|e| {
        FbuildError::PackageError(format!(
            "failed to extract {}: {}",
            archive_path.display(),
            e
        ))
    })?;
    Ok(())
}

fn extract_tar_bz2(archive_path: &Path, dest_dir: &Path, monitor: &UnpackMonitor) -> Result<()> {
    let file = monitor.open(archive_path)?;
    let decoder = bzip2::read::BzDecoder::new(file);
    let mut archive = tar::Archive::new(decoder);
    archive.unpack(dest_dir).map_err(|e| {
        FbuildError::PackageError(format!(
            "failed to extract {}: {}",
            archive_path.display(),
            e
        ))
    })?;
    Ok(())
}

fn extract_tar_zst(archive_path: &Path, dest_dir: &Path, monitor: &UnpackMonitor) -> Result<()> {
    let file = monitor.open(archive_path)?;
    let decoder = zstd::Decoder::new(file).map_err(|e| {
        FbuildError::PackageError(format!(
            "failed to open zstd {}: {}",
            archive_path.display(),
            e
        ))
    })?;
    let mut archive = tar::Archive::new(decoder);
    archive.unpack(dest_dir).map_err(|e| {
        FbuildError::PackageError(format!(
            "failed to extract {}: {}",
            archive_path.display(),
            e
        ))
    })?;
    Ok(())
}

fn extract_tar_xz(archive_path: &Path, dest_dir: &Path, monitor: &UnpackMonitor) -> Result<()> {
    let file = monitor.open(archive_path)?;
    let decoder = xz2::read::XzDecoder::new(file);
    let mut archive = tar::Archive::new(decoder);
    archive.unpack(dest_dir).map_err(|e| {
        FbuildError::PackageError(format!(
            "failed to extract {}: {}",
            archive_path.display(),
            e
        ))
    })?;
    Ok(())
}

fn extract_zip(archive_path: &Path, dest_dir: &Path, monitor: &UnpackMonitor) -> Result<()> {
    let file = monitor.open(archive_path)?;
    let mut archive = zip::ZipArchive::new(file).map_err(|e| {
        FbuildError::PackageError(format!(
            "failed to open zip {}: {}",
            archive_path.display(),
            e
        ))
    })?;

    archive.extract(dest_dir).map_err(|e| {
        FbuildError::PackageError(format!(
            "failed to extract zip {}: {}",
            archive_path.display(),
            e
        ))
    })?;
    // Zip entries without Unix attributes extract without the exec bit; every
    // zip caller (not just staged package installs) needs APE tools runnable.
    mark_ape_executables(dest_dir)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_fallback_distinguishes_directory_and_file_limits() {
        let root = tempfile::tempdir().unwrap();
        let units = fbuild_core::platform::fs::legacy_path_units(root.path());
        let directory = root.path().join("d".repeat(246 - units));
        std::fs::create_dir_all(&directory).unwrap();
        std::fs::write(directory.join("123456789.h"), b"header").unwrap();
        validate_extraction_tree(root.path(), root.path(), true).unwrap();

        std::fs::write(directory.join("1234567890.h"), b"too long").unwrap();
        assert!(validate_extraction_tree(root.path(), root.path(), true).is_err());
    }

    #[test]
    fn windows_path_fallback_rejects_sdk_members_that_still_exceed_the_limit() {
        let root = tempfile::tempdir().unwrap();
        let deep = (0..18).fold(root.path().to_path_buf(), |path, _| {
            path.join("sdk-component")
        });
        std::fs::create_dir_all(&deep).unwrap();
        std::fs::write(deep.join("header.h"), b"// SDK header").unwrap();
        let error = validate_extraction_tree(root.path(), root.path(), true)
            .unwrap_err()
            .to_string();
        assert!(error.contains("--fix-win"), "{error}");
        assert!(error.contains("sdk-component"), "{error}");
    }

    #[test]
    fn windows_path_enabled_keeps_extended_sdk_members_available() {
        let root = tempfile::tempdir().unwrap();
        let deep = (0..18).fold(root.path().to_path_buf(), |path, _| {
            path.join("sdk-component")
        });
        std::fs::create_dir_all(&deep).unwrap();
        std::fs::write(deep.join("header.h"), b"// SDK header").unwrap();
        validate_extraction_tree(root.path(), root.path(), false).unwrap();
        assert!(deep.join("header.h").exists());
    }

    #[test]
    fn test_unsupported_format() {
        let result = extract(Path::new("file.xyz"), Path::new("/tmp"));
        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        assert!(err.contains("unsupported archive format"));
    }

    /// Helper: create a minimal .tar.gz archive containing a single file.
    fn make_tar_gz(dest: &Path, entry_name: &str, content: &[u8]) {
        use flate2::Compression;
        use flate2::write::GzEncoder;

        let file = std::fs::File::create(dest).expect("create tar.gz");
        let enc = GzEncoder::new(file, Compression::default());
        let mut builder = tar::Builder::new(enc);

        let mut header = tar::Header::new_gnu();
        header.set_size(content.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();

        builder
            .append_data(&mut header, entry_name, content)
            .expect("append entry");
        builder
            .into_inner()
            .expect("finish gz")
            .finish()
            .expect("finish encoder");
    }

    /// Helper: create a minimal .tar.xz archive containing a single file.
    fn make_tar_xz(dest: &Path, entry_name: &str, content: &[u8]) {
        use xz2::write::XzEncoder;

        let file = std::fs::File::create(dest).expect("create tar.xz");
        let enc = XzEncoder::new(file, 6);
        let mut builder = tar::Builder::new(enc);

        let mut header = tar::Header::new_gnu();
        header.set_size(content.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();

        builder
            .append_data(&mut header, entry_name, content)
            .expect("append entry");
        builder
            .into_inner()
            .expect("finish xz")
            .finish()
            .expect("finish encoder");
    }

    /// Helper: create a minimal .zip archive containing a single file.
    fn make_zip(dest: &Path, entry_name: &str, content: &[u8]) {
        use std::io::Write;
        use zip::write::SimpleFileOptions;

        let file = std::fs::File::create(dest).expect("create zip");
        let mut zip = zip::ZipWriter::new(file);
        zip.start_file(entry_name, SimpleFileOptions::default())
            .expect("start file");
        zip.write_all(content).expect("write content");
        zip.finish().expect("finish zip");
    }

    #[test]
    fn test_extract_tar_gz() {
        let tmp = tempfile::TempDir::new().unwrap();
        let archive = tmp.path().join("test.tar.gz");
        let dest = tmp.path().join("out");
        std::fs::create_dir_all(&dest).unwrap();

        make_tar_gz(&archive, "hello.txt", b"hello from tar.gz");

        extract(&archive, &dest).expect("extraction should succeed");

        let extracted = dest.join("hello.txt");
        assert!(extracted.exists(), "extracted file should exist");
        let bytes = std::fs::read(&extracted).unwrap();
        assert_eq!(bytes, b"hello from tar.gz");
    }

    #[test]
    fn test_extract_tar_xz() {
        let tmp = tempfile::TempDir::new().unwrap();
        let archive = tmp.path().join("test.tar.xz");
        let dest = tmp.path().join("out");
        std::fs::create_dir_all(&dest).unwrap();

        make_tar_xz(&archive, "hello.txt", b"hello from tar.xz");

        extract(&archive, &dest).expect("extraction should succeed");

        let extracted = dest.join("hello.txt");
        assert!(extracted.exists(), "extracted file should exist");
        let bytes = std::fs::read(&extracted).unwrap();
        assert_eq!(bytes, b"hello from tar.xz");
    }

    #[test]
    fn mark_ape_executables_marks_only_apes_and_does_not_follow_symlinks() {
        use fbuild_core::platform::fs::is_executable;

        let tmp = tempfile::TempDir::new().unwrap();
        let archive = tmp.path().join("tools.zip");
        make_zip(&archive, "bin/tool.com", b"MZqFpD='\n");
        let dest = tmp.path().join("out");
        std::fs::create_dir_all(&dest).unwrap();
        extract(&archive, &dest).unwrap();
        std::fs::write(dest.join("bin/notes.txt"), b"plain").unwrap();
        let notes_before = std::fs::metadata(dest.join("bin/notes.txt"))
            .unwrap()
            .permissions();

        // An APE outside the tree, reachable only through a symlink.
        let outside = tmp.path().join("outside.com");
        std::fs::write(&outside, b"MZqFpD='\n").unwrap();
        let outside_before = std::fs::metadata(&outside).unwrap().permissions();
        let linked =
            fbuild_core::platform::fs::symlink_file(&outside, &dest.join("bin/link.com")).is_ok();

        let marked = mark_ape_executables(&dest).unwrap();
        assert_eq!(marked, 1, "only the in-tree regular APE is marked");
        assert!(is_executable(
            &std::fs::metadata(dest.join("bin/tool.com")).unwrap()
        ));
        assert_eq!(
            std::fs::metadata(dest.join("bin/notes.txt"))
                .unwrap()
                .permissions(),
            notes_before
        );
        if linked {
            assert_eq!(
                std::fs::metadata(&outside).unwrap().permissions(),
                outside_before,
                "symlink targets outside the tree must not be modified"
            );
        }
    }

    #[test]
    fn test_extract_zip() {
        let tmp = tempfile::TempDir::new().unwrap();
        let archive = tmp.path().join("test.zip");
        let dest = tmp.path().join("out");
        std::fs::create_dir_all(&dest).unwrap();

        make_zip(&archive, "hello.txt", b"hello from zip");

        extract(&archive, &dest).expect("extraction should succeed");

        let extracted = dest.join("hello.txt");
        assert!(extracted.exists(), "extracted file should exist");
        let bytes = std::fs::read(&extracted).unwrap();
        assert_eq!(bytes, b"hello from zip");
    }

    /// `extract` dispatches on the *file extension*, not the file magic.
    /// A file with .tar.gz extension that contains invalid data should fail,
    /// not silently extract nothing.
    #[test]
    fn test_invalid_tar_gz_content_errors() {
        let tmp = tempfile::TempDir::new().unwrap();
        let archive = tmp.path().join("bad.tar.gz");
        std::fs::write(&archive, b"this is not a valid gzip stream").unwrap();
        let dest = tmp.path().join("out");
        std::fs::create_dir_all(&dest).unwrap();

        let result = extract(&archive, &dest);
        assert!(result.is_err(), "corrupt tar.gz should return an error");
    }

    /// A .tar.xz with wrong content should fail clearly.
    #[test]
    fn test_invalid_tar_xz_content_errors() {
        let tmp = tempfile::TempDir::new().unwrap();
        let archive = tmp.path().join("bad.tar.xz");
        std::fs::write(&archive, b"this is not a valid xz stream").unwrap();
        let dest = tmp.path().join("out");
        std::fs::create_dir_all(&dest).unwrap();

        let result = extract(&archive, &dest);
        assert!(result.is_err(), "corrupt tar.xz should return an error");
    }

    /// A .zip with wrong content should fail clearly.
    #[test]
    fn test_invalid_zip_content_errors() {
        let tmp = tempfile::TempDir::new().unwrap();
        let archive = tmp.path().join("bad.zip");
        std::fs::write(&archive, b"this is not a valid zip file").unwrap();
        let dest = tmp.path().join("out");
        std::fs::create_dir_all(&dest).unwrap();

        let result = extract(&archive, &dest);
        assert!(result.is_err(), "corrupt zip should return an error");
    }

    /// `.tgz` is an alias for `.tar.gz` and should be handled.
    #[test]
    fn test_extract_tgz_extension() {
        let tmp = tempfile::TempDir::new().unwrap();
        let archive = tmp.path().join("test.tgz");
        let dest = tmp.path().join("out");
        std::fs::create_dir_all(&dest).unwrap();

        make_tar_gz(&archive, "file.txt", b"tgz content");

        extract(&archive, &dest).expect(".tgz should be handled like .tar.gz");
        assert!(dest.join("file.txt").exists());
    }
}
