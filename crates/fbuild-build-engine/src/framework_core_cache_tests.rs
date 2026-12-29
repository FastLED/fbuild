use super::*;
use crate::compiler::{CompileResult, Compiler};
use fbuild_core::path::NormalizedPath;

struct FakeCompiler {
    gcc: NormalizedPath,
    gxx: NormalizedPath,
}

impl FakeCompiler {
    fn new() -> Self {
        Self {
            gcc: NormalizedPath::new("/toolchain/bin/gcc"),
            gxx: NormalizedPath::new("/toolchain/bin/g++"),
        }
    }
}

#[async_trait::async_trait]
impl Compiler for FakeCompiler {
    async fn compile_one(
        &self,
        _compiler_path: &Path,
        _source: &Path,
        output: &Path,
        _flags: &[String],
        _extra_flags: &[String],
    ) -> fbuild_core::Result<CompileResult> {
        Ok(CompileResult {
            success: true,
            object_file: output.to_path_buf(),
            stdout: String::new(),
            stderr: String::new(),
            exit_code: 0,
        })
    }

    fn gcc_path(&self) -> &Path {
        self.gcc.as_path()
    }

    fn gxx_path(&self) -> &Path {
        self.gxx.as_path()
    }

    fn c_flags(&self) -> Vec<String> {
        vec!["-Os".to_string()]
    }

    fn cpp_flags(&self) -> Vec<String> {
        vec!["-Os".to_string(), "-std=gnu++17".to_string()]
    }

    fn rebuild_signature(&self, source: &Path, extra_flags: &[String], _output: &Path) -> String {
        let mut hasher = Sha256::new();
        hasher.update(source.to_string_lossy().as_bytes());
        for flag in extra_flags {
            hasher.update([0]);
            hasher.update(flag.as_bytes());
        }
        format!("{:x}", hasher.finalize())
    }
}

fn cache_with_key(key: &str) -> FrameworkCoreCache {
    FrameworkCoreCache {
        key: key.to_string(),
        path: Path::new("/cache/core").join(key),
    }
}

#[test]
fn hydrate_summary_names_hit_miss_and_failure() {
    let cache = cache_with_key("0123456789abcdef0123");
    let hit = cache.hydrate_summary(&Ok(ArtifactCopyStats {
        copied: 3,
        skipped: 1,
    }));
    assert_eq!(
        hit,
        "framework core cache: hit key=0123456789ab copied=3 skipped=1"
    );
    let miss = cache.hydrate_summary(&Ok(ArtifactCopyStats::default()));
    assert_eq!(miss, "framework core cache: miss key=0123456789ab");
    let failed = cache.hydrate_summary(&Err(std::io::Error::other("disk gone")));
    assert_eq!(
        failed,
        "framework core cache: hydrate failed key=0123456789ab: disk gone"
    );
}

#[test]
fn store_summary_names_stored_up_to_date_and_failure() {
    let cache = cache_with_key("fedcba9876543210");
    let stored = cache.store_summary(&Ok(ArtifactCopyStats {
        copied: 5,
        skipped: 0,
    }));
    assert_eq!(
        stored,
        "framework core cache: stored key=fedcba987654 copied=5"
    );
    let unchanged = cache.store_summary(&Ok(ArtifactCopyStats::default()));
    assert_eq!(
        unchanged,
        "framework core cache: up to date key=fedcba987654"
    );
    let failed = cache.store_summary(&Err(std::io::Error::other("read-only")));
    assert_eq!(
        failed,
        "framework core cache: store failed key=fedcba987654: read-only"
    );
}

#[test]
fn key_changes_when_source_flags_change() {
    let compiler = FakeCompiler::new();
    let sources = vec![Path::new("/framework/core/main.cpp").to_path_buf()];
    let plain = LanguageExtraFlags {
        common: Vec::new(),
        c: Vec::new(),
        cxx: Vec::new(),
        asm: Vec::new(),
    };
    let flagged = LanguageExtraFlags {
        common: vec!["-DARDUINO=10819".to_string()],
        c: Vec::new(),
        cxx: Vec::new(),
        asm: Vec::new(),
    };
    let a = core_cache_key(
        Path::new("/project"),
        "avr",
        "uno",
        BuildProfile::Release,
        &compiler,
        &sources,
        &plain,
    );
    let b = core_cache_key(
        Path::new("/project"),
        "avr",
        "uno",
        BuildProfile::Release,
        &compiler,
        &sources,
        &flagged,
    );
    assert_ne!(a, b);
}

#[test]
fn key_is_independent_of_source_order() {
    let compiler = FakeCompiler::new();
    let tmp = tempfile::tempdir().unwrap();
    let a_source = tmp.path().join("a.cpp");
    let b_source = tmp.path().join("b.cpp");
    std::fs::write(&a_source, b"a").unwrap();
    std::fs::write(&b_source, b"b").unwrap();
    let plain = LanguageExtraFlags {
        common: Vec::new(),
        c: Vec::new(),
        cxx: Vec::new(),
        asm: Vec::new(),
    };

    let a = core_cache_key(
        tmp.path(),
        "avr",
        "uno",
        BuildProfile::Release,
        &compiler,
        &[a_source.clone(), b_source.clone()],
        &plain,
    );
    let b = core_cache_key(
        tmp.path(),
        "avr",
        "uno",
        BuildProfile::Release,
        &compiler,
        &[b_source, a_source],
        &plain,
    );
    assert_eq!(a, b);
}

#[test]
fn key_changes_when_source_content_changes() {
    let compiler = FakeCompiler::new();
    let tmp = tempfile::tempdir().unwrap();
    let source = tmp.path().join("main.cpp");
    let plain = LanguageExtraFlags {
        common: Vec::new(),
        c: Vec::new(),
        cxx: Vec::new(),
        asm: Vec::new(),
    };

    std::fs::write(&source, b"first").unwrap();
    let first = core_cache_key(
        tmp.path(),
        "avr",
        "uno",
        BuildProfile::Release,
        &compiler,
        std::slice::from_ref(&source),
        &plain,
    );
    std::fs::write(&source, b"second").unwrap();
    let second = core_cache_key(
        tmp.path(),
        "avr",
        "uno",
        BuildProfile::Release,
        &compiler,
        std::slice::from_ref(&source),
        &plain,
    );
    assert_ne!(first, second);
}

#[test]
fn key_is_independent_of_project_directory_name() {
    let compiler = FakeCompiler::new();
    let tmp = tempfile::tempdir().unwrap();
    let project_a = tmp.path().join("nds");
    let project_b = tmp.path().join("nds-copy");
    let source_a = project_a.join("src").join("main.cpp");
    let source_b = project_b.join("src").join("main.cpp");
    std::fs::create_dir_all(source_a.parent().unwrap()).unwrap();
    std::fs::create_dir_all(source_b.parent().unwrap()).unwrap();
    std::fs::write(&source_a, b"same core").unwrap();
    std::fs::write(&source_b, b"same core").unwrap();
    let plain = LanguageExtraFlags {
        common: Vec::new(),
        c: Vec::new(),
        cxx: Vec::new(),
        asm: Vec::new(),
    };

    let a = core_cache_key(
        &project_a,
        "esp32",
        "esp32dev",
        BuildProfile::Release,
        &compiler,
        &[source_a],
        &plain,
    );
    let b = core_cache_key(
        &project_b,
        "esp32",
        "esp32dev",
        BuildProfile::Release,
        &compiler,
        &[source_b],
        &plain,
    );

    assert_eq!(a, b);
}

#[test]
fn key_is_shared_across_env_names_with_identical_flags() {
    let compiler = FakeCompiler::new();
    let tmp = tempfile::tempdir().unwrap();
    let source = tmp.path().join("main.cpp");
    std::fs::write(&source, b"core source").unwrap();
    let plain = LanguageExtraFlags {
        common: Vec::new(),
        c: Vec::new(),
        cxx: Vec::new(),
        asm: Vec::new(),
    };

    let a = core_cache_key(
        tmp.path(),
        "esp32",
        "xiao",
        BuildProfile::Release,
        &compiler,
        std::slice::from_ref(&source),
        &plain,
    );
    let b = core_cache_key(
        tmp.path(),
        "esp32",
        "xiao_c6",
        BuildProfile::Release,
        &compiler,
        std::slice::from_ref(&source),
        &plain,
    );
    assert_eq!(a, b, "env_name alone must not fragment FrameworkCoreCache");
}

#[test]
fn hydrate_and_store_only_core_artifact_files() {
    let tmp = tempfile::tempdir().unwrap();
    let project = tmp.path().join("project");
    std::fs::create_dir_all(&project).unwrap();
    let cache_root = tmp.path().join("cache-root");
    let cache = FrameworkCoreCache::new_with_cache_root(
        &cache_root,
        &project,
        "avr",
        "uno",
        BuildProfile::Release,
        &FakeCompiler::new(),
        &[Path::new("/framework/core/main.cpp").to_path_buf()],
        &LanguageExtraFlags {
            common: Vec::new(),
            c: Vec::new(),
            cxx: Vec::new(),
            asm: Vec::new(),
        },
    );

    let core = tmp.path().join("core");
    std::fs::create_dir_all(&core).unwrap();
    let source = project.join("src").join("main.cpp");
    std::fs::create_dir_all(source.parent().unwrap()).unwrap();
    std::fs::write(&source, b"int main() { return 0; }\n").unwrap();
    let object = CompilerBase::object_path(&source, &core);
    let depfile = object.with_extension("d");
    let cmdhash = object.with_extension("cmdhash");
    std::fs::write(&object, b"obj").unwrap();
    std::fs::write(&depfile, b"dep").unwrap();
    std::fs::write(&cmdhash, b"hash").unwrap();
    std::fs::write(core.join("note.txt"), b"ignore").unwrap();

    let stored = cache.store(&core).unwrap();
    assert_eq!(stored.copied, 3);
    assert!(cache.path().join(object.file_name().unwrap()).exists());
    assert!(!cache.path().join("note.txt").exists());

    let hydrated = tmp.path().join("hydrated");
    let flags = LanguageExtraFlags {
        common: Vec::new(),
        c: Vec::new(),
        cxx: Vec::new(),
        asm: Vec::new(),
    };
    let compiler = FakeCompiler::new();
    let sources = vec![source.clone()];
    let stats = cache
        .hydrate(&hydrated, &compiler, &sources, &flags)
        .unwrap();
    assert_eq!(stats.copied, 3);
    let hydrated_object = hydrated.join(object.file_name().unwrap());
    let hydrated_cmdhash = hydrated_object.with_extension("cmdhash");
    assert_eq!(std::fs::read(&hydrated_object).unwrap(), b"obj");
    assert_eq!(
        std::fs::read_to_string(hydrated_cmdhash).unwrap(),
        compiler.rebuild_signature(&source, &[], &hydrated_object)
    );
}

#[test]
fn hydrate_skips_existing_project_artifacts() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    let dst = tmp.path().join("dst");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::create_dir_all(&dst).unwrap();
    std::fs::write(src.join("main.cpp.o"), b"cache").unwrap();
    std::fs::write(dst.join("main.cpp.o"), b"project").unwrap();

    let outcome = copy_artifacts(&src, &dst, false, true, false).unwrap();
    assert_eq!(outcome.stats.copied, 0);
    assert_eq!(outcome.stats.skipped, 1);
    assert_eq!(std::fs::read(dst.join("main.cpp.o")).unwrap(), b"project");
}

#[test]
fn remove_deletes_only_the_selected_cache_entry() {
    let tmp = tempfile::tempdir().unwrap();
    let project = tmp.path().join("project");
    std::fs::create_dir_all(&project).unwrap();
    let compiler = FakeCompiler::new();
    let flags = LanguageExtraFlags {
        common: Vec::new(),
        c: Vec::new(),
        cxx: Vec::new(),
        asm: Vec::new(),
    };
    let source = project.join("src/main.cpp");
    std::fs::create_dir_all(source.parent().unwrap()).unwrap();
    std::fs::write(&source, b"same").unwrap();
    let cache_root = tmp.path().join("cache-root");
    let selected = FrameworkCoreCache::new_with_cache_root(
        &cache_root,
        &project,
        "avr",
        "uno",
        BuildProfile::Release,
        &compiler,
        std::slice::from_ref(&source),
        &flags,
    );
    let sibling = FrameworkCoreCache::new_with_cache_root(
        &cache_root,
        &project,
        "avr",
        "mega",
        BuildProfile::Quick,
        &compiler,
        std::slice::from_ref(&source),
        &flags,
    );
    std::fs::create_dir_all(selected.path()).unwrap();
    std::fs::create_dir_all(sibling.path()).unwrap();
    std::fs::write(selected.path().join("marker"), b"selected").unwrap();
    std::fs::write(sibling.path().join("marker"), b"sibling").unwrap();

    selected.remove().unwrap();

    assert!(!selected.path().exists());
    assert_eq!(
        std::fs::read(sibling.path().join("marker")).unwrap(),
        b"sibling"
    );
    selected.remove().unwrap();
}

fn ancient_mtime() -> std::time::SystemTime {
    std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_600_000_000)
}

fn set_mtime(path: &Path, mtime: std::time::SystemTime) {
    std::fs::File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(mtime)
        .unwrap();
}

fn read_mtime(path: &Path) -> std::time::SystemTime {
    std::fs::metadata(path).unwrap().modified().unwrap()
}

#[test]
fn alias_delivery_avoids_copying_bytes_and_keeps_the_mtime() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("cached.o");
    let dst = tmp.path().join("hydrated.o");
    std::fs::write(&src, b"object bytes").unwrap();
    set_mtime(&src, ancient_mtime());

    let delivery = deliver_artifact(&src, &dst, true).unwrap();

    assert_ne!(delivery, Delivery::Copy);
    assert_eq!(std::fs::read(&dst).unwrap(), b"object bytes");
    assert_eq!(read_mtime(&dst), ancient_mtime());
}

#[test]
fn delivery_without_aliasing_copies_and_stays_independent() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("cached.o");
    let dst = tmp.path().join("stored.o");
    std::fs::write(&src, b"object bytes").unwrap();
    set_mtime(&src, ancient_mtime());

    let delivery = deliver_artifact(&src, &dst, false).unwrap();

    assert_eq!(delivery, Delivery::Copy);
    assert_eq!(read_mtime(&dst), ancient_mtime());
    std::fs::write(&dst, b"changed!!!!!").unwrap();
    assert_eq!(std::fs::read(&src).unwrap(), b"object bytes");
}

#[test]
fn store_owns_its_bytes_even_though_hydrate_aliases() {
    let tmp = tempfile::tempdir().unwrap();
    let build = tmp.path().join("build");
    let cache = tmp.path().join("cache");
    std::fs::create_dir_all(&build).unwrap();
    std::fs::create_dir_all(&cache).unwrap();
    std::fs::write(build.join("main.cpp.o"), b"object bytes").unwrap();

    copy_artifacts(&build, &cache, true, true, false).unwrap();

    std::fs::write(cache.join("main.cpp.o"), b"corrupted!!!").unwrap();
    assert_eq!(
        std::fs::read(build.join("main.cpp.o")).unwrap(),
        b"object bytes"
    );
}

#[test]
fn hydrate_artifacts_alias_when_the_caller_allows_it() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("cache-entry");
    let dst = tmp.path().join("core");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::write(src.join("a.cpp.o"), b"a").unwrap();
    std::fs::write(src.join("b.cpp.o"), b"b").unwrap();
    std::fs::write(src.join("ignored.txt"), b"no").unwrap();

    let aliased = copy_artifacts(&src, &dst, false, false, true).unwrap();
    assert_eq!(aliased.stats.copied, 2);
    assert_eq!(aliased.deliveries.aliased(), 2);
    assert_eq!(aliased.deliveries.copied, 0);

    let fresh = tmp.path().join("fresh");
    let copied = copy_artifacts(&src, &fresh, false, false, false).unwrap();
    assert_eq!(copied.stats.copied, 2);
    assert_eq!(copied.deliveries.aliased(), 0);
    assert_eq!(copied.deliveries.copied, 2);
}

#[test]
fn store_skips_unchanged_artifacts_and_updates_modified_ones() {
    let tmp = tempfile::tempdir().unwrap();
    let build = tmp.path().join("build");
    let cache = tmp.path().join("cache");
    std::fs::create_dir_all(&build).unwrap();
    std::fs::write(build.join("a.cpp.o"), b"obj-a").unwrap();
    std::fs::write(build.join("a.cpp.d"), b"dep-a").unwrap();
    std::fs::write(build.join("a.cpp.o.cmdhash"), b"hash-a").unwrap();

    let first = copy_artifacts(&build, &cache, true, true, false).unwrap();
    assert_eq!(first.stats.copied, 3);
    assert_eq!(first.stats.skipped, 0);

    let second = copy_artifacts(&build, &cache, true, true, false).unwrap();
    assert_eq!(second.stats.copied, 0);
    assert_eq!(second.stats.skipped, 3);

    std::fs::write(build.join("a.cpp.o"), b"obj-a-v2").unwrap();
    let third = copy_artifacts(&build, &cache, true, true, false).unwrap();
    assert_eq!(third.stats.copied, 1);
    assert_eq!(third.stats.skipped, 2);
    assert_eq!(std::fs::read(cache.join("a.cpp.o")).unwrap(), b"obj-a-v2");
}
