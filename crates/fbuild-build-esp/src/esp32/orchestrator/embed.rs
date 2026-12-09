//! Convert `board_build.embed_files` / `embed_txtfiles` into linkable ELF objects.

use std::path::{Component, Path, PathBuf};

use fbuild_core::Result;
use fbuild_core::path::NormalizedPath;

/// Check whether `obj_path` must be regenerated from `src_path`.
///
/// Rebuilds when `obj_path` is missing, metadata cannot be read, or `src_path`
/// has a strictly newer modification timestamp than `obj_path`.
fn embed_needs_rebuild(src_path: &Path, obj_path: &Path) -> bool {
    let Ok(obj_mtime) = obj_path.metadata().and_then(|m| m.modified()) else {
        return true;
    };
    let Ok(src_mtime) = src_path.metadata().and_then(|m| m.modified()) else {
        return true;
    };
    src_mtime > obj_mtime
}

/// Derive a strictly relative staging path inside `embed_dir` for an
/// `embed_txtfiles` entry.
///
/// - Normal relative paths (containing only `Normal` components after
///   normalization, e.g. `config/timezones.json`) keep their exact relative
///   path so GNU `objcopy -I binary` produces `_binary_<path>_start` symbols.
/// - Absolute paths (e.g. materialized `.lnk`/`.fetch` paths or absolute user
///   entries) and paths escaping via `..` are mapped deterministically under
///   `_staged/<hash>/<file_name>` so staging stays strictly inside `embed_dir`
///   and never mutates original source files.
fn txt_staging_rel_path(file: &str) -> PathBuf {
    let normalized = fbuild_core::path::normalize(Path::new(file));
    let all_normal = !normalized.as_os_str().is_empty()
        && normalized
            .components()
            .all(|component| matches!(component, Component::Normal(_)));
    if all_normal {
        return normalized;
    }

    let hash_hex = short_path_hash(file);
    let sanitized_name = normalized
        .file_name()
        .and_then(|n| n.to_str())
        .map(|n| n.replace(['/', '\\', ':'], "_"))
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| "file".to_string());
    PathBuf::from("_staged").join(hash_hex).join(sanitized_name)
}

/// Convert an embed entry path to its `.o` filename inside `embed_dir`.
///
/// Safe relative paths keep the historical `<sanitized>.o` naming
/// (e.g. `config/timezones.json` -> `config_timezones_json.o`). Absolute or
/// `..`-escaping paths use the short hashed staging path so Windows drive
/// letters (`:`) and long absolute paths never produce invalid filenames.
fn embed_obj_name(file: &str) -> String {
    let rel = txt_staging_rel_path(file);
    let display = NormalizedPath::from(rel.as_path()).display_slash();
    let sanitized = display.replace(['/', '\\', '.', '-', ':'], "_");
    format!("{sanitized}.o")
}

fn short_path_hash(file: &str) -> String {
    let key = fbuild_core::path::normalize_for_key(Path::new(file));
    let digest = blake3::hash(key.as_bytes()).to_hex();
    digest[..16].to_string()
}

struct ObjcopySpec<'a> {
    objcopy_path: &'a Path,
    output_target: &'a str,
    binary_arch: &'a str,
    verbose: bool,
}

impl ObjcopySpec<'_> {
    async fn run(
        &self,
        input_arg: &str,
        obj_path: &Path,
        cwd: &Path,
        log_prefix: &str,
        err_kind: &str,
        file: &str,
    ) -> Result<()> {
        let args = [
            self.objcopy_path.to_string_lossy().to_string(),
            "--input-target".to_string(),
            "binary".to_string(),
            "--output-target".to_string(),
            self.output_target.to_string(),
            "--binary-architecture".to_string(),
            self.binary_arch.to_string(),
            "--rename-section".to_string(),
            ".data=.rodata.embedded".to_string(),
            input_arg.to_string(),
            obj_path.to_string_lossy().to_string(),
        ];

        if self.verbose {
            tracing::info!("{log_prefix}: {}", args.join(" "));
        }

        let args_ref: Vec<&str> = args.iter().map(String::as_str).collect();
        // FastLED/fbuild#809: bound objcopy embed at 30s per file.
        let result = fbuild_core::subprocess::run_command(
            &args_ref,
            Some(cwd),
            None,
            Some(std::time::Duration::from_secs(30)),
        )
        .await?;

        if !result.success() {
            return Err(fbuild_core::FbuildError::BuildFailed(format!(
                "objcopy failed for {err_kind} {file}:\n{}",
                result.stderr
            )));
        }
        Ok(())
    }
}

async fn process_binary_embed_file(
    file: &str,
    project_dir: &Path,
    embed_dir: &Path,
    spec: &ObjcopySpec<'_>,
) -> Result<Option<PathBuf>> {
    let src_path = project_dir.join(file);
    if !src_path.exists() {
        tracing::warn!("embed_files: {} not found, skipping", src_path.display());
        return Ok(None);
    }

    let obj_path = embed_dir.join(embed_obj_name(file));
    if !embed_needs_rebuild(&src_path, &obj_path) {
        return Ok(Some(obj_path));
    }

    std::fs::create_dir_all(embed_dir)?;
    // FastLED/fbuild#911 — path-shape slash normalization goes
    // through `NormalizedPath::display_slash()`.
    let input_arg = NormalizedPath::from(file).display_slash();
    spec.run(
        &input_arg,
        &obj_path,
        project_dir,
        "embed",
        "embed file",
        file,
    )
    .await?;

    tracing::info!("embedded binary file: {}", file);
    Ok(Some(obj_path))
}

async fn process_text_embed_file(
    file: &str,
    project_dir: &Path,
    embed_dir: &Path,
    spec: &ObjcopySpec<'_>,
) -> Result<Option<PathBuf>> {
    let src_path = project_dir.join(file);
    if !src_path.exists() {
        tracing::warn!("embed_txtfiles: {} not found, skipping", src_path.display());
        return Ok(None);
    }

    let obj_path = embed_dir.join(embed_obj_name(file));
    let staged_rel = txt_staging_rel_path(file);
    let staged_path = embed_dir.join(&staged_rel);

    let mut content = std::fs::read(&src_path)?;
    if content.last() != Some(&0) {
        content.push(0);
    }

    let staged_matches = std::fs::read(&staged_path)
        .map(|existing| existing == content)
        .unwrap_or(false);
    if !embed_needs_rebuild(&src_path, &obj_path) && staged_matches {
        return Ok(Some(obj_path));
    }

    if let Some(parent) = staged_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(&staged_path, &content)?;

    // FastLED/fbuild#911 — path-shape slash normalization goes
    // through `NormalizedPath::display_slash()`.
    let input_arg = NormalizedPath::from(staged_rel.as_path()).display_slash();
    // Run from embed_dir so objcopy generates symbols from the relative path.
    spec.run(
        &input_arg,
        &obj_path,
        embed_dir,
        "embed txt",
        "embed txtfile",
        file,
    )
    .await?;

    tracing::info!("embedded text file: {}", file);
    Ok(Some(obj_path))
}

/// Process `board_build.embed_files` and `board_build.embed_txtfiles`.
///
/// Converts data files into linkable ELF objects using `objcopy --input-target binary`.
/// This generates `_binary_<name>_start`, `_binary_<name>_end`, and `_binary_<name>_size`
/// symbols that the firmware can reference.
///
/// - `embed_files`: embedded as-is (binary)
/// - `embed_txtfiles`: a null-terminated copy is staged inside `embed_dir`, then embedded
#[allow(clippy::too_many_arguments)]
pub(super) async fn process_embed_files(
    embed_files: &[String],
    embed_txtfiles: &[String],
    project_dir: &Path,
    embed_dir: &Path,
    objcopy_path: &Path,
    output_target: &str,
    binary_arch: &str,
    verbose: bool,
) -> Result<Vec<PathBuf>> {
    let mut objects = Vec::new();
    let spec = ObjcopySpec {
        objcopy_path,
        output_target,
        binary_arch,
        verbose,
    };

    for file in embed_files {
        if let Some(obj_path) =
            process_binary_embed_file(file, project_dir, embed_dir, &spec).await?
        {
            objects.push(obj_path);
        }
    }

    for file in embed_txtfiles {
        if let Some(obj_path) = process_text_embed_file(file, project_dir, embed_dir, &spec).await?
        {
            objects.push(obj_path);
        }
    }

    if !objects.is_empty() {
        tracing::info!("processed {} embedded files", objects.len());
    }

    Ok(objects)
}

#[cfg(test)]
mod tests {
    use super::*;
    use filetime::{FileTime, set_file_mtime};
    use std::path::PathBuf;

    /// Build a tiny stub `objcopy` executable that copies its second-to-last
    /// argument (the input path, resolved against cwd) into its last argument
    /// (the output `.o` path) and logs `<input_arg>` per invocation.
    ///
    /// Staged and renamed into place to avoid Linux `ETXTBSY` races when
    /// another test thread forks concurrently.
    fn write_stub_objcopy(dir: &Path, log_path: &Path) -> PathBuf {
        let stub = dir.join("fake-objcopy");
        let staging = dir.join("fake-objcopy.staging");
        let script = format!(
            "#!/bin/sh\n\
             set -eu\n\
             eval \"in_arg=\\${{$(($# - 1))}}\"\n\
             eval \"out_arg=\\${{$#}}\"\n\
             printf '%s\\n' \"$in_arg\" >> '{}'\n\
             cp \"$in_arg\" \"$out_arg\"\n",
            log_path.display()
        );
        std::fs::write(&staging, script).unwrap();
        fbuild_core::platform::fs::set_executable(&staging).unwrap();
        std::fs::rename(&staging, &stub).unwrap();
        stub
    }

    fn read_logged_inputs(log_path: &Path) -> Vec<String> {
        if !log_path.exists() {
            return Vec::new();
        }
        std::fs::read_to_string(log_path)
            .unwrap()
            .lines()
            .map(ToString::to_string)
            .collect()
    }

    #[tokio::test]
    async fn embed_files_regenerates_when_source_is_newer() {
        if fbuild_core::platform::host::is_windows() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let project_dir = tmp.path().join("project");
        let embed_dir = tmp.path().join("build/embed");
        std::fs::create_dir_all(&project_dir).unwrap();
        std::fs::create_dir_all(&embed_dir).unwrap();

        let log_path = tmp.path().join("objcopy.log");
        let objcopy = write_stub_objcopy(tmp.path(), &log_path);

        let src = project_dir.join("data.bin");
        std::fs::write(&src, b"v1").unwrap();
        set_file_mtime(&src, FileTime::from_unix_time(1_700_000_000, 0)).unwrap();

        let objs = process_embed_files(
            &["data.bin".to_string()],
            &[],
            &project_dir,
            &embed_dir,
            &objcopy,
            "elf32-littleriscv",
            "riscv",
            false,
        )
        .await
        .unwrap();
        assert_eq!(objs.len(), 1);
        assert_eq!(std::fs::read(&objs[0]).unwrap(), b"v1");
        assert_eq!(read_logged_inputs(&log_path), vec!["data.bin"]);

        // Re-running without changes must reuse the existing .o without invoking objcopy.
        let objs_cached = process_embed_files(
            &["data.bin".to_string()],
            &[],
            &project_dir,
            &embed_dir,
            &objcopy,
            "elf32-littleriscv",
            "riscv",
            false,
        )
        .await
        .unwrap();
        assert_eq!(objs_cached, objs);
        assert_eq!(read_logged_inputs(&log_path).len(), 1);

        // Modify data.bin with a newer mtime -> objcopy must re-run and update the .o.
        std::fs::write(&src, b"v2").unwrap();
        set_file_mtime(&src, FileTime::from_unix_time(2_000_000_000, 0)).unwrap();

        let objs_updated = process_embed_files(
            &["data.bin".to_string()],
            &[],
            &project_dir,
            &embed_dir,
            &objcopy,
            "elf32-littleriscv",
            "riscv",
            false,
        )
        .await
        .unwrap();
        assert_eq!(objs_updated, objs);
        assert_eq!(std::fs::read(&objs_updated[0]).unwrap(), b"v2");
        assert_eq!(read_logged_inputs(&log_path).len(), 2);
    }

    #[tokio::test]
    async fn embed_txtfiles_regenerates_when_source_is_newer_and_preserves_relative_symbol_path() {
        if fbuild_core::platform::host::is_windows() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let project_dir = tmp.path().join("project");
        let embed_dir = tmp.path().join("build/embed");
        std::fs::create_dir_all(project_dir.join("config")).unwrap();
        std::fs::create_dir_all(&embed_dir).unwrap();

        let log_path = tmp.path().join("objcopy.log");
        let objcopy = write_stub_objcopy(tmp.path(), &log_path);

        let src = project_dir.join("config/msg.txt");
        std::fs::write(&src, b"hello v1").unwrap();
        set_file_mtime(&src, FileTime::from_unix_time(1_700_000_000, 0)).unwrap();

        let objs = process_embed_files(
            &[],
            &["config/msg.txt".to_string()],
            &project_dir,
            &embed_dir,
            &objcopy,
            "elf32-xtensa-le",
            "xtensa",
            false,
        )
        .await
        .unwrap();
        assert_eq!(objs.len(), 1);
        assert_eq!(std::fs::read(&objs[0]).unwrap(), b"hello v1\0");
        assert_eq!(
            read_logged_inputs(&log_path),
            vec!["config/msg.txt"],
            "relative embed_txtfiles must preserve input path for GNU objcopy symbol names"
        );
        // Unchanged source must not re-run objcopy.
        process_embed_files(
            &[],
            &["config/msg.txt".to_string()],
            &project_dir,
            &embed_dir,
            &objcopy,
            "elf32-xtensa-le",
            "xtensa",
            false,
        )
        .await
        .unwrap();
        assert_eq!(read_logged_inputs(&log_path).len(), 1);

        // Newer source must regenerate both staged text copy and .o output.
        std::fs::write(&src, b"hello v2").unwrap();
        set_file_mtime(&src, FileTime::from_unix_time(2_000_000_000, 0)).unwrap();

        let objs_updated = process_embed_files(
            &[],
            &["config/msg.txt".to_string()],
            &project_dir,
            &embed_dir,
            &objcopy,
            "elf32-xtensa-le",
            "xtensa",
            false,
        )
        .await
        .unwrap();
        assert_eq!(std::fs::read(&objs_updated[0]).unwrap(), b"hello v2\0");
        assert_eq!(read_logged_inputs(&log_path).len(), 2);
    }

    #[tokio::test]
    async fn embed_txtfiles_absolute_path_does_not_mutate_source() {
        if fbuild_core::platform::host::is_windows() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let project_dir = tmp.path().join("project");
        let embed_dir = tmp.path().join("build/embed");
        let external_dir = tmp.path().join("external");
        std::fs::create_dir_all(&project_dir).unwrap();
        std::fs::create_dir_all(&embed_dir).unwrap();
        std::fs::create_dir_all(&external_dir).unwrap();

        let log_path = tmp.path().join("objcopy.log");
        let objcopy = write_stub_objcopy(tmp.path(), &log_path);

        let abs_txt = external_dir.join("abs.txt");
        std::fs::write(&abs_txt, b"hello").unwrap();
        assert_eq!(std::fs::read(&abs_txt).unwrap().len(), 5);

        let objs = process_embed_files(
            &[],
            &[abs_txt.to_string_lossy().into_owned()],
            &project_dir,
            &embed_dir,
            &objcopy,
            "elf32-littleriscv",
            "riscv",
            false,
        )
        .await
        .unwrap();

        assert_eq!(objs.len(), 1);
        assert_eq!(
            std::fs::read(&abs_txt).unwrap(),
            b"hello",
            "absolute embed_txtfiles source must never be overwritten on disk"
        );
        assert_eq!(
            std::fs::read(&objs[0]).unwrap(),
            b"hello\0",
            "embedded object must receive null-terminated staged bytes"
        );
        let logged = read_logged_inputs(&log_path);
        assert_eq!(logged.len(), 1);
        assert!(
            Path::new(&logged[0]).is_relative(),
            "objcopy input for staged txtfile must be relative to embed_dir, got {}",
            logged[0]
        );
        assert_eq!(
            std::fs::read(embed_dir.join(&logged[0])).unwrap(),
            b"hello\0"
        );
    }

    #[tokio::test]
    async fn embed_txtfiles_parent_traversal_stages_inside_embed_dir() {
        if fbuild_core::platform::host::is_windows() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let project_dir = tmp.path().join("project");
        let build_dir = tmp.path().join("build");
        let embed_dir = build_dir.join("embed");
        std::fs::create_dir_all(&project_dir).unwrap();
        std::fs::create_dir_all(&embed_dir).unwrap();

        let log_path = tmp.path().join("objcopy.log");
        let objcopy = write_stub_objcopy(tmp.path(), &log_path);

        let outside_src = tmp.path().join("outside.txt");
        std::fs::write(&outside_src, b"parent").unwrap();

        let objs = process_embed_files(
            &[],
            &["../outside.txt".to_string()],
            &project_dir,
            &embed_dir,
            &objcopy,
            "elf32-littleriscv",
            "riscv",
            false,
        )
        .await
        .unwrap();

        assert_eq!(objs.len(), 1);
        assert_eq!(std::fs::read(&outside_src).unwrap(), b"parent");
        assert!(
            !build_dir.join("outside.txt").exists(),
            "staging must never write outside embed_dir"
        );
        assert_eq!(std::fs::read(&objs[0]).unwrap(), b"parent\0");
    }

    #[tokio::test]
    async fn embed_txtfiles_regenerates_when_content_changes_without_newer_mtime() {
        if fbuild_core::platform::host::is_windows() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let project_dir = tmp.path().join("project");
        let embed_dir = tmp.path().join("build/embed");
        std::fs::create_dir_all(&project_dir).unwrap();
        std::fs::create_dir_all(&embed_dir).unwrap();

        let log_path = tmp.path().join("objcopy.log");
        let objcopy = write_stub_objcopy(tmp.path(), &log_path);

        let src = project_dir.join("note.txt");
        let fixed_time = FileTime::from_unix_time(1_700_000_000, 0);
        std::fs::write(&src, b"alpha").unwrap();
        set_file_mtime(&src, fixed_time).unwrap();

        let objs = process_embed_files(
            &[],
            &["note.txt".to_string()],
            &project_dir,
            &embed_dir,
            &objcopy,
            "elf32-littleriscv",
            "riscv",
            false,
        )
        .await
        .unwrap();
        assert_eq!(std::fs::read(&objs[0]).unwrap(), b"alpha\0");
        set_file_mtime(&objs[0], FileTime::from_unix_time(1_800_000_000, 0)).unwrap();

        // Replace content while keeping src mtime older than obj mtime.
        std::fs::write(&src, b"beta!").unwrap();
        set_file_mtime(&src, fixed_time).unwrap();

        let objs_updated = process_embed_files(
            &[],
            &["note.txt".to_string()],
            &project_dir,
            &embed_dir,
            &objcopy,
            "elf32-littleriscv",
            "riscv",
            false,
        )
        .await
        .unwrap();
        assert_eq!(std::fs::read(&objs_updated[0]).unwrap(), b"beta!\0");
        assert_eq!(read_logged_inputs(&log_path).len(), 2);
    }

    #[tokio::test]
    async fn embed_txtfiles_distinct_absolute_paths_with_same_basename_do_not_collide() {
        if fbuild_core::platform::host::is_windows() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let project_dir = tmp.path().join("project");
        let embed_dir = tmp.path().join("build/embed");
        let dir_a = tmp.path().join("dir_a");
        let dir_b = tmp.path().join("dir_b");
        std::fs::create_dir_all(&project_dir).unwrap();
        std::fs::create_dir_all(&embed_dir).unwrap();
        std::fs::create_dir_all(&dir_a).unwrap();
        std::fs::create_dir_all(&dir_b).unwrap();

        let log_path = tmp.path().join("objcopy.log");
        let objcopy = write_stub_objcopy(tmp.path(), &log_path);

        let txt_a = dir_a.join("info.txt");
        let txt_b = dir_b.join("info.txt");
        std::fs::write(&txt_a, b"first").unwrap();
        std::fs::write(&txt_b, b"second").unwrap();

        let objs = process_embed_files(
            &[],
            &[
                txt_a.to_string_lossy().into_owned(),
                txt_b.to_string_lossy().into_owned(),
            ],
            &project_dir,
            &embed_dir,
            &objcopy,
            "elf32-littleriscv",
            "riscv",
            false,
        )
        .await
        .unwrap();

        assert_eq!(objs.len(), 2);
        assert_ne!(objs[0], objs[1]);
        assert_eq!(std::fs::read(&txt_a).unwrap(), b"first");
        assert_eq!(std::fs::read(&txt_b).unwrap(), b"second");
        assert_eq!(std::fs::read(&objs[0]).unwrap(), b"first\0");
        assert_eq!(std::fs::read(&objs[1]).unwrap(), b"second\0");
    }

    #[test]
    fn txt_staging_rel_path_preserves_safe_relative_and_confines_unsafe_paths() {
        assert_eq!(
            txt_staging_rel_path("config/timezones.json"),
            PathBuf::from("config/timezones.json")
        );
        assert_eq!(
            txt_staging_rel_path("./config/sub/../timezones.json"),
            PathBuf::from("config/timezones.json")
        );

        let abs_rel = txt_staging_rel_path("/tmp/external/abs.txt");
        assert!(abs_rel.is_relative());
        assert!(
            abs_rel
                .components()
                .all(|c| matches!(c, Component::Normal(_)))
        );
        assert_eq!(
            abs_rel.file_name().and_then(|n| n.to_str()),
            Some("abs.txt")
        );

        let parent_rel = txt_staging_rel_path("../outside/certs.pem");
        assert!(parent_rel.is_relative());
        assert!(
            parent_rel
                .components()
                .all(|c| matches!(c, Component::Normal(_)))
        );
        assert_eq!(
            parent_rel.file_name().and_then(|n| n.to_str()),
            Some("certs.pem")
        );

        assert_ne!(
            txt_staging_rel_path("/dir_a/info.txt"),
            txt_staging_rel_path("/dir_b/info.txt")
        );
    }

    #[test]
    fn embed_obj_name_preserves_relative_and_sanitizes_unsafe_paths() {
        assert_eq!(
            embed_obj_name("config/timezones.json"),
            "config_timezones_json.o"
        );
        let obj_a = embed_obj_name("/dir_a/info.txt");
        let obj_b = embed_obj_name("/dir_b/info.txt");
        assert_ne!(obj_a, obj_b);
        assert!(!obj_a.contains(['/', '\\', ':']));
        assert!(obj_a.ends_with(".o"));
    }

    #[test]
    fn embed_needs_rebuild_detects_missing_and_newer_sources() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("asset.bin");
        let obj = tmp.path().join("asset_bin.o");
        std::fs::write(&src, b"v1").unwrap();

        assert!(embed_needs_rebuild(&src, &obj));

        std::fs::write(&obj, b"v1").unwrap();
        let t1 = FileTime::from_unix_time(1_700_000_000, 0);
        let t2 = FileTime::from_unix_time(1_700_000_100, 0);
        set_file_mtime(&src, t1).unwrap();
        set_file_mtime(&obj, t2).unwrap();
        assert!(!embed_needs_rebuild(&src, &obj));

        set_file_mtime(&src, t2).unwrap();
        assert!(!embed_needs_rebuild(&src, &obj));

        set_file_mtime(&src, FileTime::from_unix_time(1_700_000_200, 0)).unwrap();
        assert!(embed_needs_rebuild(&src, &obj));
    }
}
