//! Neutral filesystem identity, permission, and replacement APIs.

use std::fs::{File, OpenOptions};
use std::path::Path;

use crate::path::NormalizedPath;

/// Opaque, open-handle identity for a filesystem object.
#[derive(Debug, Eq, PartialEq, Hash)]
pub struct FileIdentity(same_file::Handle);

/// Host classification of the volume containing a path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VolumeKind {
    Removable,
    Other,
}

/// Neutral facts about the volume containing a path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VolumeFacts {
    pub kind: VolumeKind,
    pub total_space: u64,
    pub available_space: u64,
    pub read_only: bool,
}

/// Stable classes for host-native filesystem errors.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorClass {
    AccessDenied,
    TimedOut,
    InvalidatedHandle,
    CorruptFilesystem,
    DeviceUnavailable,
    Other,
}

/// Current host policy for ordinary Windows paths longer than `MAX_PATH`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LongPathSupport {
    /// This host does not use the Windows long-path registry policy.
    NotApplicable,
    Enabled,
    Disabled,
}

/// Read the current long-path policy without changing system settings.
///
/// Missing Windows values are disabled; malformed values and read failures
/// remain errors so callers can explain why the policy could not be checked.
pub fn long_path_support() -> std::io::Result<LongPathSupport> {
    super::selected::fs::long_path_support()
}

/// Enable and verify the Windows long-path registry policy.
///
/// The caller owns authorization, elevation, and restarting processes that
/// cached the previous policy. Other hosts return `Unsupported`.
pub fn enable_long_paths() -> std::io::Result<()> {
    super::selected::fs::enable_long_paths()
}

/// Measure native path units, excluding a trailing NUL terminator.
///
/// Windows counts UTF-16 code units; Unix hosts count native pathname bytes.
#[must_use]
pub fn legacy_path_units(path: &Path) -> usize {
    super::selected::fs::legacy_path_units(path)
}

/// Return a short absolute local-drive root without creating directories.
///
/// User isolation, directory creation, permissions, and cache policy belong
/// to callers. Other hosts return `Unsupported`.
pub fn short_cache_base() -> std::io::Result<NormalizedPath> {
    super::selected::fs::short_cache_base()
}

/// Establish an automatic cache directory owned and writable only by this user.
///
/// Windows requires a direct local-drive child or its descendants, rejects
/// reparse points, verifies ownership before changing permissions, and protects
/// every non-root ancestor. The drive root itself is never changed. Callers
/// must not pass arbitrary configured roots under other users' directories.
pub fn ensure_private_directory(path: &Path) -> std::io::Result<()> {
    super::selected::fs::ensure_private_directory(path)
}

/// Open a path identity that compares by underlying filesystem object.
pub fn file_identity(path: &Path) -> std::io::Result<FileIdentity> {
    super::selected::fs::file_identity(path).map(FileIdentity)
}

/// Return whether two paths resolve to the same underlying filesystem object.
pub fn same_file(left: &Path, right: &Path) -> std::io::Result<bool> {
    Ok(file_identity(left)? == file_identity(right)?)
}

/// Return a change-sensitive identity for a short-lived executable hash memo.
pub fn executable_memo_identity(metadata: &std::fs::Metadata) -> std::io::Result<String> {
    super::selected::fs::executable_memo_identity(metadata)
}

/// Return whether this host can key a short-lived executable hash memo.
///
/// Unix hosts expose inode and change-time data that moves exactly when the
/// image is replaced. The Windows metadata set does not, so callers hash the
/// image directly there instead of trusting a memo.
#[must_use]
pub fn executable_memo_supported() -> bool {
    super::selected::fs::executable_memo_supported()
}

/// Normalize a lexical path into the host's comparison-key representation.
#[must_use]
pub fn comparison_key(path: &Path) -> String {
    super::selected::fs::comparison_key(path)
}

/// Render a path using the stable, case-preserving slash form.
#[must_use]
pub fn display_slash(path: &Path) -> String {
    super::selected::fs::display_slash(path)
}

/// Remove host-added extended-length prefixes from a canonical path.
#[must_use]
pub fn strip_extended_prefix(path: &Path) -> Box<Path> {
    super::selected::fs::strip_extended_prefix(path)
}

/// Set executable permissions where the host represents them.
pub fn set_executable(path: &Path) -> std::io::Result<()> {
    super::selected::fs::set_executable(path)
}

/// Return whether metadata carries execute permission where the host represents it.
pub fn is_executable(metadata: &std::fs::Metadata) -> bool {
    super::selected::fs::is_executable(metadata)
}

/// Clear execute permissions where the host represents them.
///
/// `restore()` calls this after overwriting an existing destination inode with a
/// non-executable archive entry: truncating a file preserves its old mode, so a
/// stale `+x` bit would otherwise survive the restore (FastLED/fbuild#2333).
pub fn clear_executable(path: &Path) -> std::io::Result<()> {
    super::selected::fs::clear_executable(path)
}

/// Ensure an extracted tool is executable without changing an already-runnable file.
pub fn ensure_executable(path: &Path) -> std::io::Result<()> {
    super::selected::fs::ensure_executable(path)
}

/// Create a directory symlink using the host-native operation.
pub fn symlink_dir(original: &Path, link: &Path) -> std::io::Result<()> {
    super::selected::fs::symlink_dir(original, link)
}

/// Create a file symlink using the host-native operation.
pub fn symlink_file(original: &Path, link: &Path) -> std::io::Result<()> {
    super::selected::fs::symlink_file(original, link)
}

/// Return whether a path is a symbolic link or Windows reparse point.
pub fn is_link_or_reparse(path: &Path) -> std::io::Result<bool> {
    super::selected::fs::is_link_or_reparse(path)
}

/// Open a create/truncate destination with removable-volume-safe sharing.
pub fn open_shared_write(path: &Path) -> std::io::Result<File> {
    let mut options = OpenOptions::new();
    options.write(true).create(true).truncate(true);
    super::selected::fs::open_shared_write(&mut options, path)
}

/// Open a file or directory handle that can be re-dated with
/// [`File::set_modified`].
///
/// Windows refuses [`File::open`] on a directory, so the selected host opens it
/// with backup semantics; nothing else about the handle differs.
pub fn open_for_time_update(path: &Path) -> std::io::Result<File> {
    super::selected::fs::open_for_time_update(path)
}

/// Atomically replace `destination` with `source` on the same filesystem.
pub fn replace_file(source: &Path, destination: &Path) -> std::io::Result<()> {
    super::selected::fs::replace_file(source, destination)
}

/// Atomically rename a file or directory on the same filesystem.
pub fn rename_path(source: &Path, destination: &Path) -> std::io::Result<()> {
    super::selected::fs::rename_path(source, destination)
}

/// Async bridge for [`replace_file`], dispatched away from the Tokio worker.
pub async fn replace_file_async(source: &Path, destination: &Path) -> std::io::Result<()> {
    let source = source.to_path_buf();
    let destination = destination.to_path_buf();
    tokio::task::spawn_blocking(move || replace_file(&source, &destination))
        .await
        .map_err(std::io::Error::other)?
}

/// Total capacity of the filesystem containing `path`.
pub fn total_space(path: &Path) -> std::io::Result<u64> {
    fs2::total_space(path)
}

/// Query neutral capacity, writability, and host volume-kind facts.
pub fn volume_facts(path: &Path) -> std::io::Result<VolumeFacts> {
    super::selected::fs::volume_facts(path)
}

/// Snapshot mounted removable volume roots without probing candidate paths.
pub fn removable_volume_roots() -> std::io::Result<Vec<NormalizedPath>> {
    super::selected::fs::removable_volume_roots()
}

/// Classify a native filesystem error without exposing host error numbers.
#[must_use]
pub fn classify_error(error: &std::io::Error) -> ErrorClass {
    super::selected::fs::classify_error(error)
}

pub(crate) fn portable_error_class(error: &std::io::Error) -> Option<ErrorClass> {
    use std::io::ErrorKind;

    match error.kind() {
        ErrorKind::NotFound
        | ErrorKind::BrokenPipe
        | ErrorKind::ConnectionAborted
        | ErrorKind::ConnectionReset
        | ErrorKind::UnexpectedEof => Some(ErrorClass::DeviceUnavailable),
        _ => None,
    }
}

/// Ask the host to retire blocking filesystem I/O owned by `worker`.
pub fn cancel_blocking_io(worker: &std::thread::JoinHandle<()>) -> std::io::Result<bool> {
    super::selected::fs::cancel_blocking_io(worker)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn private_directory_creation_is_repeatable_and_preserves_existing_files() {
        if crate::platform::host::is_windows() {
            return; // Native Windows fixture uses a direct drive child.
        }
        let temp = tempfile::tempdir().unwrap();
        let private = temp.path().join("private");
        ensure_private_directory(&private).unwrap();
        ensure_private_directory(&private).unwrap();
        assert!(private.is_dir());
        let file = temp.path().join("file");
        std::fs::write(&file, b"untouched").unwrap();
        assert!(ensure_private_directory(&file).is_err());
        assert_eq!(std::fs::read(file).unwrap(), b"untouched");
    }

    #[test]
    fn private_directory_rejects_symlinks_without_modifying_the_target() {
        if crate::platform::host::is_windows() {
            return; // Windows symlink creation requires external privileges.
        }
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("target");
        std::fs::create_dir_all(&target).unwrap();
        std::fs::write(target.join("sentinel"), b"untouched").unwrap();
        let link = temp.path().join("link");
        symlink_dir(&target, &link).unwrap();
        assert!(ensure_private_directory(&link).is_err());
        assert_eq!(
            std::fs::read(target.join("sentinel")).unwrap(),
            b"untouched"
        );
    }

    #[test]
    fn long_path_policy_is_not_applicable_on_non_windows_hosts() {
        if crate::platform::host::is_windows() {
            return;
        }
        assert_eq!(long_path_support().unwrap(), LongPathSupport::NotApplicable);
        assert_eq!(
            enable_long_paths().unwrap_err().kind(),
            std::io::ErrorKind::Unsupported
        );
        assert_eq!(
            short_cache_base().unwrap_err().kind(),
            std::io::ErrorKind::Unsupported
        );
    }

    #[test]
    fn legacy_path_units_measure_native_units_without_nul_terminator() {
        let path = Path::new("a/😀/é");
        let expected = if crate::platform::host::is_windows() {
            6
        } else {
            9
        };
        assert_eq!(legacy_path_units(path), expected);
        assert_eq!(legacy_path_units(Path::new("")), 0);
    }

    #[test]
    fn selected_path_rules_match_the_current_host() {
        let mixed = Path::new(r"Case\Mixed");
        let key = comparison_key(mixed);
        if crate::platform::host::is_windows() {
            assert_eq!(key, "case/mixed");
            assert_eq!(display_slash(mixed), "Case/Mixed");
        } else if crate::platform::host::current().os() == crate::platform::host::HostOs::Macos {
            assert_eq!(key, r"case\mixed");
        } else {
            assert_eq!(key, r"Case\Mixed");
        }
    }

    #[test]
    fn replacement_overwrites_an_existing_destination() {
        let temp = tempfile::tempdir().expect("tempdir");
        let source = temp.path().join("source");
        let destination = temp.path().join("destination");
        std::fs::write(&source, b"new").expect("write source");
        std::fs::write(&destination, b"old").expect("write destination");
        replace_file(&source, &destination).expect("replace destination");
        assert_eq!(std::fs::read(&destination).unwrap(), b"new");
        assert!(!source.exists());
    }

    #[test]
    fn identities_distinguish_paths_and_match_aliases() {
        let temp = tempfile::tempdir().expect("tempdir");
        let first = temp.path().join("first");
        let alias = temp.path().join("alias");
        let second = temp.path().join("second");
        std::fs::write(&first, b"first").unwrap();
        std::fs::hard_link(&first, &alias).unwrap();
        std::fs::write(&second, b"second").unwrap();
        assert!(same_file(&first, &alias).unwrap());
        assert!(!same_file(&first, &second).unwrap());
    }

    #[test]
    fn volume_facts_are_internally_consistent() {
        let temp = tempfile::tempdir().expect("tempdir");
        let nested = temp.path().join("read-only-file");
        std::fs::write(&nested, b"contents").unwrap();
        let root_facts = volume_facts(temp.path()).unwrap();
        let original_permissions = std::fs::metadata(&nested).unwrap().permissions();
        let mut read_only_permissions = original_permissions.clone();
        read_only_permissions.set_readonly(true);
        std::fs::set_permissions(&nested, read_only_permissions).unwrap();
        let facts = volume_facts(&nested).unwrap();
        assert!(facts.total_space > 0);
        assert!(facts.available_space <= facts.total_space);
        assert_eq!(facts.read_only, root_facts.read_only);
        std::fs::set_permissions(&nested, original_permissions).unwrap();
    }

    #[test]
    fn windows_error_numbers_are_not_reinterpreted_on_unix() {
        let input_output = std::io::Error::from_raw_os_error(5);
        let remote_input_output = std::io::Error::from_raw_os_error(121);
        if crate::platform::host::is_windows() {
            assert_eq!(classify_error(&input_output), ErrorClass::AccessDenied);
            assert_eq!(classify_error(&remote_input_output), ErrorClass::TimedOut);
        } else {
            assert_ne!(classify_error(&input_output), ErrorClass::AccessDenied);
            assert_ne!(classify_error(&remote_input_output), ErrorClass::TimedOut);
        }
    }

    #[test]
    fn linux_tmpfs_capacity_is_queried_for_the_exact_mount_when_available() {
        if crate::platform::host::current().os() != crate::platform::host::HostOs::Linux {
            return;
        }
        let tmpfs = Path::new("/dev/shm");
        if !tmpfs.exists() {
            return;
        }
        let facts = volume_facts(tmpfs).unwrap();
        assert_eq!(facts.total_space, fs2::total_space(tmpfs).unwrap());
        assert_eq!(facts.available_space, fs2::available_space(tmpfs).unwrap());
    }
}
