//! Content-addressed cache for ESP32 framework-supplied library archives.
//!
//! Framework libraries are not project outputs. A normal clean removes the
//! project's build directory, then hydrates these archives again; `--clean-all`
//! explicitly evicts this cache entry.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;
use std::sync::{Mutex, OnceLock};

use fbuild_core::BuildProfile;
use fbuild_core::path::NormalizedPath;
use sha2::{Digest, Sha256};
use walkdir::WalkDir;

const CACHE_VERSION: &str = "fbuild-esp32-framework-libraries-v2";
const LOCAL_IDENTITY_FILE: &str = ".cache-identity";

pub(super) struct FrameworkLibraryCache {
    path: NormalizedPath,
    key: String,
}

impl FrameworkLibraryCache {
    pub(super) fn new_with_scope<P: AsRef<Path>>(
        project_dir: &Path,
        profile: BuildProfile,
        compile_signature: &str,
        libraries_dir: &Path,
        extra_header_roots: &[&Path],
        project_inc_dirs: &[P],
    ) -> Self {
        let key = cache_key_with_scope(
            project_dir,
            profile,
            compile_signature,
            libraries_dir,
            extra_header_roots,
            project_inc_dirs,
        );
        let path = fbuild_packages::Cache::new(project_dir)
            .framework_library_artifacts_dir()
            .join(&key);
        Self {
            path: NormalizedPath::new(path),
            key,
        }
    }

    #[cfg(test)]
    pub(super) fn with_cache_root(
        project_dir: &Path,
        cache_root: &Path,
        profile: BuildProfile,
        compile_signature: &str,
        libraries_dir: &Path,
    ) -> Self {
        let default_proj: [&Path; 0] = [];
        let key = cache_key_with_scope(
            project_dir,
            profile,
            compile_signature,
            libraries_dir,
            &[],
            &default_proj,
        );
        let path = fbuild_packages::Cache::with_cache_root(project_dir, cache_root)
            .framework_library_artifacts_dir()
            .join(&key);
        Self {
            path: NormalizedPath::new(path),
            key,
        }
    }

    #[cfg(test)]
    pub(super) fn hydrate(&self, target_dir: &Path) -> std::io::Result<usize> {
        self.prepare_local(target_dir)?;
        let mut copied = 0;
        if self.path.is_dir() {
            for entry in std::fs::read_dir(&self.path)? {
                let entry = entry?;
                if !entry.file_type()?.is_file() || !is_archive(&entry.path()) {
                    continue;
                }
                let destination = target_dir.join(entry.file_name());
                if destination.exists() {
                    continue;
                }
                crate::framework_core_cache::deliver_artifact_file(
                    &entry.path(),
                    &destination,
                    true,
                )?;
                copied += 1;
            }
        }
        // Publish only after all copies finish. An interrupted hydrate leaves
        // no identity, so the next build discards any partial archives.
        fbuild_core::fs::write_atomic_sync(
            target_dir.join(LOCAL_IDENTITY_FILE),
            self.key.as_bytes(),
        )?;
        Ok(copied)
    }

    #[cfg(test)]
    fn prepare_local(&self, target_dir: &Path) -> std::io::Result<()> {
        let identity = target_dir.join(LOCAL_IDENTITY_FILE);
        match std::fs::read(&identity) {
            Ok(recorded) if recorded.as_slice() == self.key.as_bytes() => {
                // Consume the identity while hydration is in progress.
                std::fs::remove_file(identity)?;
                return Ok(());
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        // This directory contains only generated framework archives/objects.
        // Legacy outputs have no identity and must not authorize cache hits.
        if target_dir.exists() {
            std::fs::remove_dir_all(target_dir)?;
        }
        std::fs::create_dir_all(target_dir)
    }

    pub(super) fn store_archive(&self, archive: &Path) -> std::io::Result<()> {
        let Some(name) = archive.file_name() else {
            return Ok(());
        };
        if !is_archive(archive) {
            return Ok(());
        }
        std::fs::create_dir_all(&self.path)?;
        let destination = self.path.join(name);
        if !destination.exists() {
            super::include_scope::atomic_deliver_to_cache(archive, destination.as_path())?;
        }
        Ok(())
    }

    /// Hydrate a single library archive (`lib<lib_name>.a`) without touching
    /// sibling archives in `target_dir` (FastLED/fbuild#2736).
    ///
    /// Writes `.cache-identity.<lib>` ONLY on a cache hit (`restored == true`)
    /// so an interrupted compilation leaving a partial `lib<name>.a` is never
    /// mistakenly authorized on the next build; fresh compiles stamp their
    /// identity via [`Self::mark_library_local_fresh`] after archiving succeeds.
    pub(super) fn hydrate_library(
        &self,
        lib_name: &str,
        target_dir: &Path,
    ) -> std::io::Result<bool> {
        std::fs::create_dir_all(target_dir)?;
        let archive_name = format!("lib{lib_name}.a");
        let dest = target_dir.join(&archive_name);
        let id_file = target_dir.join(format!("{LOCAL_IDENTITY_FILE}.{lib_name}"));
        let id_matches = match std::fs::read(&id_file) {
            Ok(recorded) => recorded.as_slice() == self.key.as_bytes(),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
            Err(error) => return Err(error),
        };
        if id_matches && dest.is_file() {
            return Ok(false);
        }
        // Invalidate only this library's stale archive/identity, never sibling libraries.
        if id_file.exists() {
            std::fs::remove_file(&id_file)?;
        }
        if dest.exists() {
            std::fs::remove_file(&dest)?;
        }
        let cached = self.path.join(&archive_name);
        if !cached.is_file() {
            return Ok(false);
        }
        crate::framework_core_cache::deliver_artifact_file(&cached, &dest, true)?;
        fbuild_core::fs::write_atomic_sync(&id_file, self.key.as_bytes())?;
        Ok(true)
    }

    /// Record the current library identity after a fresh compile so the next
    /// warm build reuses `lib<lib_name>.a` in-place.
    pub(super) fn mark_library_local_fresh(
        &self,
        lib_name: &str,
        target_dir: &Path,
    ) -> std::io::Result<()> {
        let id_file = target_dir.join(format!("{LOCAL_IDENTITY_FILE}.{lib_name}"));
        fbuild_core::fs::write_atomic_sync(&id_file, self.key.as_bytes())
    }

    pub(super) fn has_failed(&self, library_name: &str) -> bool {
        self.failure_path(library_name).is_file()
    }

    pub(super) fn record_failure(&self, library_name: &str) -> std::io::Result<()> {
        std::fs::create_dir_all(self.path.join("failed"))?;
        std::fs::write(self.failure_path(library_name), b"failed\n")
    }

    pub(super) fn remove(&self) -> std::io::Result<()> {
        if self.path.exists() {
            std::fs::remove_dir_all(&self.path)?;
        }
        Ok(())
    }

    fn failure_path(&self, library_name: &str) -> NormalizedPath {
        self.path.join("failed").join(library_name)
    }
}

/// Build-output line for a [`FrameworkLibraryCache::hydrate`] outcome. CI logs
/// only carry build output, so this is how a restored cache shows it was used
/// (FastLED/fbuild#1433).
pub(super) fn hydrate_summary(outcome: &std::io::Result<usize>) -> String {
    match outcome {
        Ok(copied) if *copied > 0 => format!("framework-libs cache: hit restored={copied}"),
        Ok(_) => "framework-libs cache: miss".to_string(),
        Err(error) => format!("framework-libs cache: hydrate failed: {error}"),
    }
}

/// Build-output line for the archives compiled and stored by this build.
pub(super) fn store_summary(stored: usize) -> String {
    if stored > 0 {
        format!("framework-libs cache: stored {stored}")
    } else {
        "framework-libs cache: up to date".to_string()
    }
}

#[derive(Clone)]
struct FrameworkTreeDigest {
    stat_sig: String,
    content_hash: String,
    referenced_headers: HashSet<String>,
}

static FRAMEWORK_TREE_CACHE: OnceLock<Mutex<HashMap<NormalizedPath, FrameworkTreeDigest>>> =
    OnceLock::new();

#[cfg(test)]
fn cache_key(
    project_dir: &Path,
    profile: BuildProfile,
    compile_signature: &str,
    libraries_dir: &Path,
) -> String {
    let empty_proj: [&Path; 0] = [];
    cache_key_with_scope(
        project_dir,
        profile,
        compile_signature,
        libraries_dir,
        &[],
        &empty_proj,
    )
}

fn cache_key_with_scope<P: AsRef<Path>>(
    project_dir: &Path,
    profile: BuildProfile,
    compile_signature: &str,
    libraries_dir: &Path,
    extra_header_roots: &[&Path],
    project_inc_dirs: &[P],
) -> String {
    let mut hasher = Sha256::new();
    hasher.update(CACHE_VERSION.as_bytes());
    hasher.update([0]);
    hasher.update(env!("CARGO_PKG_VERSION").as_bytes());
    hasher.update([0]);
    hasher.update(profile.as_dir_name().as_bytes());
    hasher.update([0]);
    hasher.update(normalize_compile_signature(project_dir, compile_signature).as_bytes());
    hasher.update([0]);
    let tree = framework_tree_digest(libraries_dir);
    hasher.update(tree.content_hash.as_bytes());
    hasher.update([0]);
    let mut referenced = tree.referenced_headers;
    for root in extra_header_roots {
        let extra_tree = framework_tree_digest(root);
        referenced.extend(extra_tree.referenced_headers);
    }
    hash_shadowing_project_headers(&mut hasher, project_dir, project_inc_dirs, &referenced);
    format!("{:x}", hasher.finalize())
}

/// Library compilation receives project include directories. Replace the
/// machine-specific project prefix so identical projects share the global
/// cache, while preserving all framework/toolchain paths and flags.
fn normalize_compile_signature(project_dir: &Path, signature: &str) -> String {
    super::include_scope::replace_project_root(project_dir, signature)
}

fn is_framework_build_file(path: &Path) -> bool {
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    if matches!(name, "library.json" | "library.properties") {
        return true;
    }
    super::include_scope::is_header_file(path)
        || matches!(
            path.extension().and_then(|e| e.to_str()),
            Some("c" | "cc" | "cpp" | "cxx" | "s" | "S")
        )
}

/// Compute (or return memoized) digest and header-basename set for an immutable
/// framework library tree so warm builds skip re-reading hundreds of files
/// (FastLED/fbuild#2736).
fn framework_tree_digest(root: &Path) -> FrameworkTreeDigest {
    if !root.is_dir() {
        return FrameworkTreeDigest {
            stat_sig: String::new(),
            content_hash: "missing".to_string(),
            referenced_headers: HashSet::new(),
        };
    }
    let key = NormalizedPath::new(root);
    let mut files: BTreeMap<String, (NormalizedPath, u64, u128)> = BTreeMap::new();
    for entry in WalkDir::new(root).into_iter().flatten() {
        if !entry.file_type().is_file() || !is_framework_build_file(entry.path()) {
            continue;
        }
        let norm = NormalizedPath::new(entry.path());
        let rel = norm
            .relative_to(&key)
            .map(|r| r.display_slash())
            .unwrap_or_else(|| norm.display_slash());
        let (len, mtime) = entry
            .metadata()
            .ok()
            .map(|meta| {
                let m = meta
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map(|d| d.as_nanos())
                    .unwrap_or(0);
                (meta.len(), m)
            })
            .unwrap_or((0, 0));
        files.insert(rel, (norm, len, mtime));
    }
    let mut stat_hasher = Sha256::new();
    for (rel, (_, len, mtime)) in &files {
        stat_hasher.update(rel.as_bytes());
        stat_hasher.update([0]);
        stat_hasher.update(len.to_le_bytes());
        stat_hasher.update(mtime.to_le_bytes());
    }
    let stat_sig = format!("{:x}", stat_hasher.finalize());
    let cache = FRAMEWORK_TREE_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(guard) = cache.lock() {
        if let Some(hit) = guard.get(&key) {
            if hit.stat_sig == stat_sig {
                return hit.clone();
            }
        }
    }

    let mut hasher = Sha256::new();
    let mut referenced_headers = HashSet::new();
    for (rel, (path, _, _)) in files {
        hasher.update(rel.as_bytes());
        hasher.update([0]);
        if is_header(path.as_path()) {
            referenced_headers.insert(rel.to_ascii_lowercase());
            if let Some(base) = path.as_path().file_name().and_then(|n| n.to_str()) {
                referenced_headers.insert(base.to_ascii_lowercase());
            }
        }
        match std::fs::read(path.as_path()) {
            Ok(bytes) => {
                super::include_scope::collect_includes_from_bytes(&bytes, &mut referenced_headers);
                hasher.update(&bytes);
            }
            Err(error) => hasher.update(format!("unreadable:{:?}", error.kind()).as_bytes()),
        }
        hasher.update([0xff]);
    }
    let digest = FrameworkTreeDigest {
        stat_sig,
        content_hash: format!("{:x}", hasher.finalize()),
        referenced_headers,
    };
    if let Ok(mut guard) = cache.lock() {
        if guard.len() >= 128 {
            guard.clear();
        }
        guard.insert(key, digest.clone());
    }
    digest
}

/// Hash only project headers whose relative path or basename collides with a
/// header owned or `#include`d by the framework libraries or core/variant.
/// Editing private sketch headers (e.g. `src/sea_shell_water.h`) never
/// invalidates framework library archives (FastLED/fbuild#2736).
fn hash_shadowing_project_headers<P: AsRef<Path>>(
    hasher: &mut Sha256,
    project_dir: &Path,
    project_inc_dirs: &[P],
    referenced_headers: &HashSet<String>,
) {
    if referenced_headers.is_empty() {
        return;
    }
    let mut roots: Vec<NormalizedPath> = ["src", "include", "lib"]
        .into_iter()
        .map(|name| NormalizedPath::new(project_dir.join(name)))
        .collect();
    for dir in project_inc_dirs {
        let norm = NormalizedPath::new(dir.as_ref());
        if !roots.contains(&norm) {
            roots.push(norm);
        }
    }
    let norm_proj = NormalizedPath::new(project_dir);
    for root in roots {
        let label = root
            .relative_to(&norm_proj)
            .map(|r| r.display_slash())
            .unwrap_or_else(|| root.display_slash());
        hasher.update(label.as_bytes());
        hasher.update([0]);
        if !root.as_path().is_dir() {
            continue;
        }
        let mut matches: BTreeMap<String, NormalizedPath> = BTreeMap::new();
        for entry in WalkDir::new(root.as_path()).into_iter().flatten() {
            if !entry.file_type().is_file() || !is_header(entry.path()) {
                continue;
            }
            let norm = NormalizedPath::new(entry.path());
            let rel = norm
                .relative_to(&root)
                .map(|r| r.display_slash())
                .unwrap_or_else(|| norm.display_slash());
            let base_match = entry
                .path()
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|base| referenced_headers.contains(&base.to_ascii_lowercase()));
            if base_match || referenced_headers.contains(&rel.to_ascii_lowercase()) {
                matches.insert(rel, norm);
            }
        }
        for (rel, path) in matches {
            hasher.update(rel.as_bytes());
            hasher.update([0]);
            match std::fs::read(path.as_path()) {
                Ok(bytes) => hasher.update(bytes),
                Err(error) => hasher.update(format!("unreadable:{:?}", error.kind()).as_bytes()),
            }
            hasher.update([0xff]);
        }
    }
}

fn is_archive(path: &Path) -> bool {
    path.extension().and_then(|extension| extension.to_str()) == Some("a")
}

fn is_header(path: &Path) -> bool {
    super::include_scope::is_header_file(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn summaries_name_hit_miss_failure_and_stores() {
        assert_eq!(
            hydrate_summary(&Ok(4)),
            "framework-libs cache: hit restored=4"
        );
        assert_eq!(hydrate_summary(&Ok(0)), "framework-libs cache: miss");
        assert_eq!(
            hydrate_summary(&Err(std::io::Error::other("gone"))),
            "framework-libs cache: hydrate failed: gone"
        );
        assert_eq!(store_summary(2), "framework-libs cache: stored 2");
        assert_eq!(store_summary(0), "framework-libs cache: up to date");
    }

    #[test]
    fn cache_key_is_independent_of_project_path_when_headers_match() {
        let tmp = tempfile::tempdir().unwrap();
        let framework = tmp.path().join("framework");
        std::fs::create_dir_all(framework.join("WiFi/src")).unwrap();
        std::fs::write(framework.join("WiFi/src/WiFi.cpp"), "int wifi;").unwrap();
        let project_a = tmp.path().join("project-a");
        let project_b = tmp.path().join("project-b");
        for project in [&project_a, &project_b] {
            std::fs::create_dir_all(project.join("include")).unwrap();
            std::fs::write(project.join("include/config.h"), "#define WIFI 1").unwrap();
        }

        let a_signature = format!("-I{}", project_a.join("include").display());
        let b_signature = format!("-I{}", project_b.join("include").display());
        let a = cache_key(&project_a, BuildProfile::Quick, &a_signature, &framework);
        let b = cache_key(&project_b, BuildProfile::Quick, &b_signature, &framework);
        assert_eq!(a, b);
    }

    #[test]
    fn cache_key_normalizes_windows_style_project_paths_in_flags() {
        let tmp = tempfile::tempdir().unwrap();
        let framework = tmp.path().join("framework");
        std::fs::create_dir_all(framework.join("WiFi/src")).unwrap();
        std::fs::write(framework.join("WiFi/src/WiFi.cpp"), "int wifi;").unwrap();
        let project = tmp.path().join("project");
        std::fs::create_dir_all(project.join("include")).unwrap();

        let raw_signature = format!("-I{}", project.display());
        let slash_signature = format!("-I{}", NormalizedPath::new(&project).display_slash());
        let raw = cache_key(&project, BuildProfile::Quick, &raw_signature, &framework);
        let slash = cache_key(&project, BuildProfile::Quick, &slash_signature, &framework);
        assert_eq!(raw, slash);
    }

    #[test]
    fn header_changes_invalidate_the_cache_key_only_when_shadowing_or_included() {
        let tmp = tempfile::tempdir().unwrap();
        let framework = tmp.path().join("framework");
        std::fs::create_dir_all(framework.join("WiFi/src")).unwrap();
        std::fs::write(framework.join("WiFi/src/WiFi.h"), "void wifi();\n").unwrap();
        std::fs::write(
            framework.join("WiFi/src/WiFi.cpp"),
            "#include \"config.h\"\nint wifi;\n",
        )
        .unwrap();
        let project = tmp.path().join("project");
        std::fs::create_dir_all(project.join("src")).unwrap();
        std::fs::create_dir_all(project.join("include")).unwrap();

        // Editing an unrelated private sketch header must NOT bust the framework library cache.
        let private_hdr = project.join("src/sea_shell_water.h");
        std::fs::write(&private_hdr, "int v = 1;\n").unwrap();
        let k1 = cache_key(&project, BuildProfile::Quick, "-O2", &framework);
        std::fs::write(&private_hdr, "int v = 2;\n").unwrap();
        let k2 = cache_key(&project, BuildProfile::Quick, "-O2", &framework);
        assert_eq!(k1, k2, "private sketch header must not bust fw-libs cache");

        // Editing a header referenced via #include by the framework library MUST invalidate.
        let config_hdr = project.join("include/config.h");
        std::fs::write(&config_hdr, "#define WIFI 1\n").unwrap();
        let k3 = cache_key(&project, BuildProfile::Quick, "-O2", &framework);
        std::fs::write(&config_hdr, "#define WIFI 2\n").unwrap();
        let k4 = cache_key(&project, BuildProfile::Quick, "-O2", &framework);
        assert_ne!(k3, k4, "framework-included header must invalidate");

        // Editing a header that shadows a framework header MUST invalidate.
        let shadow_hdr = project.join("include/WiFi.h");
        std::fs::write(&shadow_hdr, "// shadow 1\n").unwrap();
        let k5 = cache_key(&project, BuildProfile::Quick, "-O2", &framework);
        std::fs::write(&shadow_hdr, "// shadow 2\n").unwrap();
        let k6 = cache_key(&project, BuildProfile::Quick, "-O2", &framework);
        assert_ne!(k5, k6, "shadowing header must invalidate");
    }

    #[test]
    fn per_library_hydrate_preserves_sibling_archives() {
        let tmp = tempfile::tempdir().unwrap();
        let project = tmp.path().join("project");
        let framework = tmp.path().join("framework");
        std::fs::create_dir_all(framework.join("WiFi/src")).unwrap();
        std::fs::write(framework.join("WiFi/src/WiFi.cpp"), "int wifi;").unwrap();
        let cache = FrameworkLibraryCache::with_cache_root(
            &project,
            &tmp.path().join("cache"),
            BuildProfile::Quick,
            "-O2",
            &framework,
        );
        let src_wifi = tmp.path().join("libwifi.a");
        std::fs::write(&src_wifi, b"wifi-bytes").unwrap();
        cache.store_archive(&src_wifi).unwrap();

        let fw_dir = tmp.path().join("fw_libs");
        std::fs::create_dir_all(&fw_dir).unwrap();
        std::fs::write(fw_dir.join("libwire.a"), b"sibling-wire").unwrap();

        assert!(cache.hydrate_library("wifi", &fw_dir).unwrap());
        assert_eq!(
            std::fs::read(fw_dir.join("libwifi.a")).unwrap(),
            b"wifi-bytes"
        );
        assert_eq!(
            std::fs::read(fw_dir.join("libwire.a")).unwrap(),
            b"sibling-wire",
            "hydrating one library must never delete sibling archives"
        );
    }

    #[test]
    fn hydrate_restores_archives_and_preserves_failure_markers() {
        let tmp = tempfile::tempdir().unwrap();
        let project = tmp.path().join("project");
        let framework = tmp.path().join("framework");
        std::fs::create_dir_all(framework.join("WiFi/src")).unwrap();
        std::fs::write(framework.join("WiFi/src/WiFi.cpp"), "int wifi;").unwrap();
        let cache = FrameworkLibraryCache::with_cache_root(
            &project,
            &tmp.path().join("cache"),
            BuildProfile::Quick,
            "-O2",
            &framework,
        );
        let source_archive = tmp.path().join("libwifi.a");
        std::fs::write(&source_archive, "archive").unwrap();
        cache.store_archive(&source_archive).unwrap();
        cache.record_failure("matter").unwrap();

        let hydrated = tmp.path().join("hydrated");
        assert_eq!(cache.hydrate(&hydrated).unwrap(), 1);
        assert_eq!(
            std::fs::read(hydrated.join("libwifi.a")).unwrap(),
            b"archive"
        );
        assert!(cache.has_failed("matter"));
        cache.remove().unwrap();
        assert!(!cache.has_failed("matter"));
    }
}
