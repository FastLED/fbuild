use super::*;
use crate::CacheSubdir;
use crate::toolchain_gcc_ar_tests::{serve_once, zip_bytes};

fn validate(path: &Path) -> Result<()> {
    if path.join("payload").is_file() {
        return Ok(());
    }
    Err(FbuildError::PackageError(
        "missing package payload".to_owned(),
    ))
}

fn package(
    project: &Path,
    slot: &str,
    kind: CacheSubdir,
    url: &str,
    checksum: &str,
) -> PackageBase {
    PackageBase::with_cache_root(
        "fixture",
        "1.2",
        url,
        "fixture",
        Some(checksum),
        kind,
        project,
        &project.join(slot),
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_isolated_slots_reuse_toolchain_and_platform_published_by_one_download() {
    let tmp = tempfile::tempdir().unwrap();
    for kind in [CacheSubdir::Toolchains, CacheSubdir::Platforms] {
        let archive = zip_bytes("payload", b"installed");
        let digest = format!("{:x}", Sha256::digest(&archive));
        let url = serve_once(archive).await;
        let root = NormalizedPath::new(tmp.path()).join("seed");
        let mut publisher = package(tmp.path(), "publisher", kind, &url, &digest);
        publisher.shared_seed = Some(SharedSeed {
            source: SeedSource::Publish(root.clone()),
            validate,
        });
        let entry = publisher.seed_entry().unwrap();
        let staging = publisher.install_staging_path(&entry.path);
        std::fs::create_dir_all(&staging).unwrap();
        std::fs::write(staging.join("interrupted"), b"partial").unwrap();
        let mut slot_a = package(tmp.path(), "slot-a", kind, &url, &digest);
        slot_a.shared_seed = Some(SharedSeed {
            source: SeedSource::Read(root),
            validate,
        });
        let mut slot_b = package(tmp.path(), "slot-b", kind, &url, &digest);
        slot_b.shared_seed = slot_a.shared_seed.clone();
        assert!(!slot_a.is_cached());

        let published = publisher.staged_install(validate).await.unwrap();
        assert_eq!(published, entry.path.as_path());
        assert!(!published.join("interrupted").exists());
        assert!(!publisher.install_path().exists());

        let rendezvous = std::sync::Arc::new(tokio::sync::Barrier::new(2));
        let [first, second] = [slot_a, slot_b].map(|slot| {
            let rendezvous = rendezvous.clone();
            let published = published.clone();
            tokio::spawn(async move {
                rendezvous.wait().await;
                assert_eq!(slot.staged_install(validate).await.unwrap(), published);
                assert!(slot.is_cached());
                assert_eq!(slot.installed_path().as_path(), published);
                assert!(!slot.install_path().exists());
            })
        });
        first.await.unwrap();
        second.await.unwrap();
    }
}

#[tokio::test]
async fn wrong_identity_and_incomplete_seed_fall_back_to_verified_private_install() {
    let tmp = tempfile::tempdir().unwrap();
    let archive = zip_bytes("payload", b"installed");
    let digest = format!("{:x}", Sha256::digest(&archive));
    let url = serve_once(archive).await;
    let mut slot = package(
        tmp.path(),
        "private",
        CacheSubdir::Toolchains,
        &url,
        &digest,
    );
    slot.shared_seed = Some(SharedSeed {
        source: SeedSource::Read(NormalizedPath::new(tmp.path()).join("seed")),
        validate,
    });
    let entry = slot.seed_entry().unwrap();
    std::fs::create_dir_all(&entry.path).unwrap();
    std::fs::write(entry.path.join("payload"), b"wrong").unwrap();
    std::fs::write(entry.path.join(SEED_MARKER), "wrong digest or layout").unwrap();
    assert!(!slot.is_cached());
    std::fs::write(entry.path.join(SEED_MARKER), &entry.identity).unwrap();
    std::fs::remove_file(entry.path.join("payload")).unwrap();
    assert!(!slot.is_cached());

    let installed = slot.staged_install(validate).await.unwrap();
    assert_eq!(installed, slot.install_path());
    assert_eq!(
        std::fs::read(installed.join("payload")).unwrap(),
        b"installed"
    );
    assert!(!entry.path.join("payload").exists());
}

#[tokio::test]
async fn absent_seed_entry_falls_back_without_touching_the_seed_root() {
    let tmp = tempfile::tempdir().unwrap();
    let archive = zip_bytes("payload", b"installed");
    let digest = format!("{:x}", Sha256::digest(&archive));
    let url = serve_once(archive).await;
    let mut slot = package(
        tmp.path(),
        "private",
        CacheSubdir::Toolchains,
        &url,
        &digest,
    );
    let seed_root = NormalizedPath::new(tmp.path()).join("seed");
    slot.shared_seed = Some(SharedSeed {
        source: SeedSource::Read(seed_root.clone()),
        validate,
    });
    assert!(!slot.is_cached());
    let installed = slot.staged_install(validate).await.unwrap();
    assert_eq!(installed, slot.install_path());
    assert!(!seed_root.exists(), "a read-only seed is never written");
}

#[test]
fn digest_and_release_select_different_seed_keys() {
    let tmp = tempfile::tempdir().unwrap();
    let mut slot = package(
        tmp.path(),
        "private",
        CacheSubdir::Toolchains,
        "https://example.invalid/tool.zip",
        &"a".repeat(64),
    );
    slot.shared_seed = Some(SharedSeed {
        source: SeedSource::Read(NormalizedPath::new(tmp.path()).join("seed")),
        validate,
    });
    let original = slot.seed_entry().unwrap().path;
    slot.version = "2.0".into();
    let other_release = slot.seed_entry().unwrap().path;
    assert_ne!(original, other_release);
    slot.checksum = Some("b".repeat(64));
    assert_ne!(other_release, slot.seed_entry().unwrap().path);
    slot.checksum = None;
    assert!(slot.seed_entry().is_none());
}
