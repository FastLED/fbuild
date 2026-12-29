//! File-exclusion filters for [`super::FingerprintWatch`] directory walks
//! (FastLED/fbuild#2739).

use std::path::Path;

use fbuild_core::path::NormalizedPath;

pub(super) fn is_ignored_watch_file(root: &Path, path: &Path) -> bool {
    let norm_root = NormalizedPath::new(root);
    let norm_path = NormalizedPath::new(path);
    let rel = norm_path
        .relative_to(&norm_root)
        .unwrap_or_else(|| norm_path.clone());
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default();
    let lower = file_name.to_ascii_lowercase();
    let is_root_file = rel
        .as_path()
        .parent()
        .is_none_or(|p| p.as_os_str().is_empty());

    // Generated outputs that fbuild/tools write inside project_dir must never
    // invalidate the warm-build fast-path (FastLED/fbuild#2739).
    if is_root_file
        && (lower == "compile_commands.json"
            || (lower.starts_with("build_info") && lower.ends_with(".json")))
    {
        return true;
    }

    // Documentation text files (README.txt, LICENSE.txt, etc.) are never build
    // inputs, while CMakeLists.txt, sdkconfig*.txt, and embedded data files
    // (board_build.embed_txtfiles like banner.txt / cert.txt) remain watched.
    if lower.ends_with(".txt")
        && (lower.starts_with("readme")
            || lower.starts_with("license")
            || lower.starts_with("changelog")
            || lower.starts_with("notice")
            || lower.starts_with("authors"))
    {
        return true;
    }

    false
}

pub(super) fn should_descend(path: &Path, root: &Path, excludes: &[String]) -> bool {
    if path == root {
        return true;
    }
    if !path.is_dir() {
        return true;
    }
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default();
    !excludes.iter().any(|exclude| exclude == name)
}
