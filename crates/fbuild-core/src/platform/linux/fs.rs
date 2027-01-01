use std::fs::{File, OpenOptions};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use crate::path::NormalizedPath;
use crate::platform::fs::{ErrorClass, LongPathSupport, VolumeFacts};

pub(crate) fn long_path_support() -> std::io::Result<LongPathSupport> {
    Ok(LongPathSupport::NotApplicable)
}

pub(crate) fn enable_long_paths() -> std::io::Result<()> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "Windows long-path repair is unavailable on this host",
    ))
}

pub(crate) fn open_for_time_update(path: &Path) -> std::io::Result<File> {
    File::open(path)
}

pub(crate) fn legacy_path_units(path: &Path) -> usize {
    path.as_os_str().as_encoded_bytes().len()
}

pub(crate) fn short_cache_base() -> std::io::Result<NormalizedPath> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "Windows short-cache drive selection is unavailable on this host",
    ))
}

pub(crate) fn ensure_private_directory(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};

    match std::fs::symlink_metadata(path) {
        Ok(metadata) if !metadata.is_dir() || metadata.file_type().is_symlink() => {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "private directory must not be a symlink or file",
            ));
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(path)?;
        }
        Err(error) => return Err(error),
    }
    let directory = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY)
        .open(path)?;
    // SAFETY: geteuid has no pointer arguments or preconditions.
    if directory.metadata()?.uid() != unsafe { libc::geteuid() } {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "private directory belongs to another user",
        ));
    }
    directory.set_permissions(std::fs::Permissions::from_mode(0o700))
}

pub(crate) fn file_identity(path: &Path) -> std::io::Result<same_file::Handle> {
    same_file::Handle::from_path(path)
}

pub(crate) fn executable_memo_supported() -> bool {
    // inode and change-time data key the memo exactly.
    true
}

pub(crate) fn executable_memo_identity(metadata: &std::fs::Metadata) -> std::io::Result<String> {
    use std::os::unix::fs::MetadataExt;
    let modified = metadata
        .modified()?
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
    Ok(format!(
        "{} {} {} {} {}.{}",
        metadata.len(),
        modified.as_nanos(),
        metadata.dev(),
        metadata.ino(),
        metadata.ctime(),
        metadata.ctime_nsec()
    ))
}

pub(crate) fn comparison_key(path: &Path) -> String {
    path.as_os_str().to_string_lossy().into_owned()
}

pub(crate) fn display_slash(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

pub(crate) fn strip_extended_prefix(path: &Path) -> Box<Path> {
    path.into()
}

pub(crate) fn set_executable(path: &Path) -> std::io::Result<()> {
    let mut permissions = std::fs::metadata(path)?.permissions();
    let mode = permissions.mode();
    permissions.set_mode(mode | ((mode & 0o444) >> 2));
    std::fs::set_permissions(path, permissions)
}

pub(crate) fn is_executable(metadata: &std::fs::Metadata) -> bool {
    metadata.permissions().mode() & 0o111 != 0
}

pub(crate) fn clear_executable(path: &Path) -> std::io::Result<()> {
    let mut permissions = std::fs::metadata(path)?.permissions();
    permissions.set_mode(permissions.mode() & !0o111);
    std::fs::set_permissions(path, permissions)
}

pub(crate) fn ensure_executable(path: &Path) -> std::io::Result<()> {
    let permissions = std::fs::metadata(path)?.permissions();
    if permissions.mode() & 0o111 == 0 {
        set_executable(path)?;
    }
    Ok(())
}

pub(crate) fn symlink_dir(original: &Path, link: &Path) -> std::io::Result<()> {
    std::os::unix::fs::symlink(original, link)
}

pub(crate) fn symlink_file(original: &Path, link: &Path) -> std::io::Result<()> {
    std::os::unix::fs::symlink(original, link)
}

pub(crate) fn is_link_or_reparse(path: &Path) -> std::io::Result<bool> {
    Ok(std::fs::symlink_metadata(path)?.file_type().is_symlink())
}

pub(crate) fn open_shared_write(
    options: &mut OpenOptions,
    path: &Path,
) -> std::io::Result<std::fs::File> {
    options.open(path)
}

pub(crate) fn replace_file(source: &Path, destination: &Path) -> std::io::Result<()> {
    std::fs::rename(source, destination)
}

pub(crate) fn rename_path(source: &Path, destination: &Path) -> std::io::Result<()> {
    std::fs::rename(source, destination)
}

pub(crate) fn volume_facts(path: &Path) -> std::io::Result<VolumeFacts> {
    volume_facts_from_statvfs(path)
}

pub(crate) fn removable_volume_roots() -> std::io::Result<Vec<NormalizedPath>> {
    Ok(Vec::new())
}

pub(crate) fn classify_error(error: &std::io::Error) -> ErrorClass {
    match error.raw_os_error() {
        Some(19) => ErrorClass::DeviceUnavailable,
        _ => crate::platform::fs::portable_error_class(error).unwrap_or(ErrorClass::Other),
    }
}

pub(crate) fn cancel_blocking_io(_worker: &std::thread::JoinHandle<()>) -> std::io::Result<bool> {
    Ok(false)
}

fn volume_facts_from_statvfs(path: &Path) -> std::io::Result<VolumeFacts> {
    use std::os::unix::ffi::OsStrExt;

    let path = std::ffi::CString::new(path.as_os_str().as_bytes()).map_err(|_| {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, "path contains a NUL byte")
    })?;
    let mut stats = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    // SAFETY: `path` is NUL-terminated and `stats` points to writable storage.
    if unsafe { libc::statvfs(path.as_ptr(), stats.as_mut_ptr()) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: successful statvfs initialized the complete output structure.
    let stats = unsafe { stats.assume_init() };
    let fragment_size = stats.f_frsize as u128;
    Ok(VolumeFacts {
        kind: crate::platform::fs::VolumeKind::Other,
        total_space: byte_count(stats.f_blocks as u128, fragment_size),
        available_space: byte_count(stats.f_bavail as u128, fragment_size),
        read_only: stats.f_flag & libc::ST_RDONLY != 0,
    })
}

fn byte_count(blocks: u128, fragment_size: u128) -> u64 {
    blocks
        .saturating_mul(fragment_size)
        .min(u128::from(u64::MAX)) as u64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relative_executable_preserves_symlink_parent_traversal() {
        let tmp = tempfile::tempdir().unwrap();
        let root = crate::path::NormalizedPath::new(tmp.path());
        let tools = root.join("tools");
        std::fs::create_dir_all(tools.join("bin")).unwrap();
        std::os::unix::fs::symlink(tools.join("bin"), root.join("link")).unwrap();
        std::os::unix::fs::symlink("/bin/echo", tools.join("echo")).unwrap();
        let out = crate::subprocess::run_command_blocking(
            &["./link/../echo", "symlink traversal"],
            Some(tmp.path()),
            None,
            Some(std::time::Duration::from_secs(10)),
        )
        .unwrap();
        assert!(out.success(), "{}", out.stderr);
        assert_eq!(out.stdout, "symlink traversal\n");
    }

    #[test]
    fn executable_permission_preserves_private_read_access() {
        let temp = tempfile::NamedTempFile::new().unwrap();
        std::fs::set_permissions(temp.path(), std::fs::Permissions::from_mode(0o600)).unwrap();
        set_executable(temp.path()).unwrap();
        assert_eq!(
            std::fs::metadata(temp.path()).unwrap().permissions().mode() & 0o777,
            0o700
        );
    }
}
