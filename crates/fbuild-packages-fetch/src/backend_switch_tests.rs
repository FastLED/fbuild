//! End-to-end tests cementing that `site/mirror/manifest.json`'s `mirrors[]`
//! switches fbuild between artifact backends (e.g. DigitalOcean Spaces <->
//! Cloudflare R2) with zero shard rewrites and automatic failover
//! (FastLED/fbuild#2239).

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::extract::Path as AxumPath;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::get;
use sha2::{Digest, Sha256};

use super::RetryTiming;
use super::manifest::{
    ARTIFACT_MIRRORS_ENV, CACHE_TTL, EntryLookup, MirrorEntry, MirrorManifest, load_with,
};
use super::mirror_tests::ScopedEnv;
use super::mirrors::{
    DO_SPACES_MIRROR, MIRROR_FIRST_ENV, MIRRORS_ENV, MirrorCircuitBreaker, R2_MIRROR,
    get_from_candidates_with_breaker, resolve_with_mirrors,
};
use super::tests::{FAST_RETRY_TIMING, network_test_guard, test_client};
use crate::prebuilt::{Fetcher, Query, Reader, Resolution};
use crate::variants::{FetchRequest, PrebuiltLibsPolicy, select_with_mirrors};

fn sha256_hex(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

struct MockBackend {
    base_url: String,
    hits: Arc<AtomicUsize>,
    fail: Arc<AtomicBool>,
    corrupt: Arc<AtomicBool>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for MockBackend {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Local HTTP server mimicking an S3-compatible artifact backend (Spaces/R2).
async fn start_backend(objects: HashMap<String, Vec<u8>>) -> MockBackend {
    let objects = Arc::new(objects);
    let hits = Arc::new(AtomicUsize::new(0));
    let fail = Arc::new(AtomicBool::new(false));
    let corrupt = Arc::new(AtomicBool::new(false));

    let objects_c = objects.clone();
    let hits_c = hits.clone();
    let fail_c = fail.clone();
    let corrupt_c = corrupt.clone();

    let app = Router::new().route(
        "/{*key}",
        get(move |AxumPath(key): AxumPath<String>| {
            let objects = objects_c.clone();
            let hits = hits_c.clone();
            let fail = fail_c.clone();
            let corrupt = corrupt_c.clone();
            async move {
                hits.fetch_add(1, Ordering::SeqCst);
                if fail.load(Ordering::SeqCst) {
                    return (StatusCode::SERVICE_UNAVAILABLE, Vec::new()).into_response();
                }
                match objects.get(&key) {
                    Some(bytes) => {
                        let mut body = bytes.clone();
                        if corrupt.load(Ordering::SeqCst) && !body.is_empty() {
                            body[0] ^= 0xff;
                        }
                        (StatusCode::OK, body).into_response()
                    }
                    None => (StatusCode::NOT_FOUND, Vec::new()).into_response(),
                }
            }
        }),
    );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let task = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    MockBackend {
        base_url: format!("http://{addr}"),
        hits,
        fail,
        corrupt,
        task,
    }
}

struct MockManifestServer {
    manifest_url: String,
    files: Arc<Mutex<HashMap<String, Vec<u8>>>>,
    task: tokio::task::JoinHandle<()>,
}

impl MockManifestServer {
    fn set_file(&self, name: &str, bytes: Vec<u8>) {
        self.files.lock().unwrap().insert(name.to_string(), bytes);
    }
}

impl Drop for MockManifestServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn start_manifest_server(initial: HashMap<String, Vec<u8>>) -> MockManifestServer {
    let files = Arc::new(Mutex::new(initial));
    let files_c = files.clone();
    let app = Router::new().route(
        "/{*path}",
        get(move |AxumPath(path): AxumPath<String>| {
            let files = files_c.clone();
            async move {
                match files.lock().unwrap().get(&path).cloned() {
                    Some(bytes) => (StatusCode::OK, bytes).into_response(),
                    None => (StatusCode::NOT_FOUND, Vec::new()).into_response(),
                }
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let task = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    MockManifestServer {
        manifest_url: format!("http://{addr}/manifest.json"),
        files,
        task,
    }
}

fn index_bytes(
    serial: u64,
    mirrors: &[(&str, &str, u32)],
    owner: &str,
    shard_path: &str,
    shard: &[u8],
) -> Vec<u8> {
    let mirror_docs: Vec<serde_json::Value> = mirrors
        .iter()
        .map(|(id, base, weight)| serde_json::json!({"id": id, "base_url": base, "weight": weight}))
        .collect();
    serde_json::to_vec(&serde_json::json!({
        "kind": "Index",
        "schema_version": 1,
        "serial": serial,
        "mirrors": mirror_docs,
        "tools": {
            owner: {
                "descriptor": {
                    "url": shard_path,
                    "sha256": sha256_hex(shard),
                    "size_bytes": shard.len()
                }
            }
        }
    }))
    .unwrap()
}

fn registry_shard_bytes(key: &str, vendor_url: &str, payload: &[u8]) -> Vec<u8> {
    let spaces_url = format!("https://fbuild.sfo3.digitaloceanspaces.com/{key}");
    serde_json::to_vec(&serde_json::json!({
        "kind": "Release",
        "schema_version": 1,
        "components": [{
            "id": key,
            "asset": {
                "urls": [spaces_url, vendor_url],
                "sha256": sha256_hex(payload)
            }
        }]
    }))
    .unwrap()
}

fn esp_libs_shard_bytes(
    whole_key: &str,
    slice_key: &str,
    vendor_url: &str,
    whole_bytes: &[u8],
    slice_bytes: &[u8],
) -> Vec<u8> {
    serde_json::to_vec(&serde_json::json!({
        "kind": "Release",
        "schema_version": 1,
        "components": [{
            "id": "framework-arduinoespressif32-libs/3.3.5",
            "asset": {
                "urls": [
                    format!("https://fbuild.sfo3.digitaloceanspaces.com/{whole_key}"),
                    vendor_url
                ],
                "sha256": sha256_hex(whole_bytes),
                "slices": {
                    "esp32s3": {
                        "url": format!("https://fbuild.sfo3.digitaloceanspaces.com/{slice_key}"),
                        "sha256": sha256_hex(slice_bytes),
                        "size": slice_bytes.len(),
                        "format": "tar.zst"
                    }
                }
            }
        }]
    }))
    .unwrap()
}

fn prebuilt_catalog_bytes(fp: &str, key: &str, payload: &[u8]) -> Vec<u8> {
    serde_json::to_vec(&serde_json::json!({
        "kind": "Catalog",
        "schema_version": 1,
        "tool": "prebuilt-arduino-esp32",
        "channels": {"3.3.12": "3.3.12"},
        "releases": [{
            "tool": "prebuilt-arduino-esp32",
            "version": "3.3.12",
            "min_client_version": 1,
            "platforms": [{
                "platform": {"os": "none", "arch": "esp32s3", "abi": "gcc@1"},
                "variant": {"flavor": format!("fp-{}", &fp[..16])},
                "asset": {
                    "filename": "arduino-esp32-core-3.3.12-esp32s3.0123456789abcdef.tar.zst",
                    "size_bytes": payload.len(),
                    "sha256": sha256_hex(payload),
                    "urls": [format!("https://fbuild.sfo3.digitaloceanspaces.com/{key}")],
                    "provides": [format!("fbuild-fp:{fp}")]
                }
            }]
        }]
    }))
    .unwrap()
}

async fn fetch_registry_with(manifest: &MirrorManifest, vendor_url: &str) -> Vec<u8> {
    let EntryLookup::Found(entry) = manifest.entry_lookup(vendor_url, Some("fastled")).await else {
        panic!("missing shard entry");
    };
    let candidates = resolve_with_mirrors(vendor_url, Some(&entry), &manifest.effective_mirrors());
    let timing = RetryTiming {
        max_attempts: 1,
        ..FAST_RETRY_TIMING
    };
    get_from_candidates_with_breaker(
        &test_client(),
        &candidates,
        timing,
        &MirrorCircuitBreaker::new(),
    )
    .await
    .expect("registry fetch should succeed")
}

/// Changing ONLY `manifest.json`'s `mirrors[]` switches a PlatformIO registry
/// download from Backend A (DO-like) to Backend B (R2-like) without modifying
/// the shard, and automatically fails back to Backend A if Backend B is down.
#[tokio::test]
async fn mirrors_file_switches_registry_downloads_and_fails_over_between_backends() {
    let _guard = network_test_guard().await;
    let _m = ScopedEnv::unset(MIRRORS_ENV);
    let _a = ScopedEnv::unset(ARTIFACT_MIRRORS_ENV);
    let _f = ScopedEnv::unset(MIRROR_FIRST_ENV);

    let key = "fastled/library/FastLED/3.10.0/FastLED-3.10.0.tar.gz";
    let vendor_url = format!("https://dl.registry.platformio.org/download/{key}");
    let payload = b"fastled-archive-payload".to_vec();

    let backend_a = start_backend(HashMap::from([(key.to_string(), payload.clone())])).await;
    let backend_b = start_backend(HashMap::from([(key.to_string(), payload.clone())])).await;
    let shard = registry_shard_bytes(key, &vendor_url, &payload);
    let manifest_srv = start_manifest_server(HashMap::from([
        ("shards/fastled.json".to_string(), shard.clone()),
        (
            "manifest.json".to_string(),
            index_bytes(
                1,
                &[
                    ("do-a", &backend_a.base_url, 100),
                    ("r2-b", &backend_b.base_url, 50),
                ],
                "fastled",
                "shards/fastled.json",
                &shard,
            ),
        ),
    ]))
    .await;

    let tmp = tempfile::tempdir().unwrap();
    let cache = tmp.path().join("manifest.json");
    let sources = vec![manifest_srv.manifest_url.clone()];

    // Phase 1: mirrors = [A, B] -> served by Backend A.
    let m1 = load_with(&test_client(), &sources, Some(&cache), CACHE_TTL)
        .await
        .unwrap();
    assert_eq!(fetch_registry_with(&m1, &vendor_url).await, payload);
    assert_eq!(backend_a.hits.load(Ordering::SeqCst), 1);
    assert_eq!(backend_b.hits.load(Ordering::SeqCst), 0);

    // Phase 2: switch over! ONLY manifest.json changes to mirrors = [B, A], serial = 2.
    manifest_srv.set_file(
        "manifest.json",
        index_bytes(
            2,
            &[
                ("r2-b", &backend_b.base_url, 100),
                ("do-a", &backend_a.base_url, 50),
            ],
            "fastled",
            "shards/fastled.json",
            &shard,
        ),
    );
    let m2 = load_with(&test_client(), &sources, Some(&cache), Duration::ZERO)
        .await
        .unwrap();
    assert_eq!(m2.serial(), Some(2));
    assert_eq!(fetch_registry_with(&m2, &vendor_url).await, payload);
    assert_eq!(backend_a.hits.load(Ordering::SeqCst), 1);
    assert_eq!(backend_b.hits.load(Ordering::SeqCst), 1);

    // Phase 3: Backend B returns 503 -> automatic failover back to Backend A.
    backend_b.fail.store(true, Ordering::SeqCst);
    assert_eq!(fetch_registry_with(&m2, &vendor_url).await, payload);
    assert_eq!(backend_b.hits.load(Ordering::SeqCst), 2);
    assert_eq!(backend_a.hits.load(Ordering::SeqCst), 2);
}

async fn fetch_into_fresh_dir(req: &FetchRequest<'_>, manifest: &MirrorManifest) -> Vec<u8> {
    let dir = tempfile::tempdir().unwrap();
    let path = req
        .fetch_with_manifest(dir.path(), Some(manifest))
        .await
        .unwrap();
    std::fs::read(path.as_path()).unwrap()
}

/// Changing ONLY `manifest.json`'s `mirrors[]` switches BOTH per-chip slices
/// (`@esp-libs`) AND whole-bundle fallback downloads from Backend A to
/// Backend B, and fails over if Backend B returns corrupt bytes.
#[tokio::test]
async fn mirrors_file_switches_slice_and_whole_bundle_downloads_without_touching_shards() {
    let _guard = network_test_guard().await;
    let _m = ScopedEnv::unset(MIRRORS_ENV);
    let _a = ScopedEnv::unset(ARTIFACT_MIRRORS_ENV);
    let _f = ScopedEnv::unset(MIRROR_FIRST_ENV);

    let slice_key = "v1/espressif/esp32-arduino-libs/release/3.3.5/esp32s3/esp32-arduino-libs-3.3.5-esp32s3.tar.zst";
    let whole_key =
        "v1/espressif/esp32-arduino-libs/release/3.3.5/whole/esp32-arduino-libs-3.3.5.tar.xz";
    let vendor_url = "https://github.com/espressif/arduino-esp32/releases/download/3.3.5/esp32-3.3.5-libs.tar.xz";
    let slice_bytes = b"esp32s3-slice-bytes".to_vec();
    let whole_bytes = b"esp32-whole-bundle-bytes".to_vec();

    let objects = HashMap::from([
        (slice_key.to_string(), slice_bytes.clone()),
        (whole_key.to_string(), whole_bytes.clone()),
    ]);
    let backend_a = start_backend(objects.clone()).await;
    let backend_b = start_backend(objects).await;
    let shard = esp_libs_shard_bytes(whole_key, slice_key, vendor_url, &whole_bytes, &slice_bytes);
    let manifest_srv = start_manifest_server(HashMap::from([
        ("shards/esp-libs.json".to_string(), shard.clone()),
        (
            "manifest.json".to_string(),
            index_bytes(
                1,
                &[
                    ("do-a", &backend_a.base_url, 100),
                    ("r2-b", &backend_b.base_url, 50),
                ],
                "@esp-libs",
                "shards/esp-libs.json",
                &shard,
            ),
        ),
    ]))
    .await;

    let sources = vec![manifest_srv.manifest_url.clone()];
    let slice_req = FetchRequest {
        name: "framework-arduinoespressif32-libs",
        version: "3.3.5",
        url: vendor_url,
        variant: Some("esp32s3"),
        prebuilt_libs: PrebuiltLibsPolicy::Slices,
    };
    let whole_req = FetchRequest {
        prebuilt_libs: PrebuiltLibsPolicy::WholeBundle,
        ..slice_req
    };

    // Phase 1: mirrors = [A, B] -> served by Backend A.
    let m1 = load_with(&test_client(), &sources, None, CACHE_TTL)
        .await
        .unwrap();
    assert_eq!(fetch_into_fresh_dir(&slice_req, &m1).await, slice_bytes);
    assert_eq!(backend_a.hits.load(Ordering::SeqCst), 1);
    assert_eq!(backend_b.hits.load(Ordering::SeqCst), 0);

    // Phase 2: switch manifest.json mirrors to [B, A] -> slice + whole from Backend B.
    manifest_srv.set_file(
        "manifest.json",
        index_bytes(
            2,
            &[
                ("r2-b", &backend_b.base_url, 100),
                ("do-a", &backend_a.base_url, 50),
            ],
            "@esp-libs",
            "shards/esp-libs.json",
            &shard,
        ),
    );
    let m2 = load_with(&test_client(), &sources, None, CACHE_TTL)
        .await
        .unwrap();
    assert_eq!(fetch_into_fresh_dir(&slice_req, &m2).await, slice_bytes);
    assert_eq!(fetch_into_fresh_dir(&whole_req, &m2).await, whole_bytes);
    assert_eq!(backend_a.hits.load(Ordering::SeqCst), 1);
    assert_eq!(backend_b.hits.load(Ordering::SeqCst), 2);

    // Phase 3: Backend B serves corrupt bytes -> rejected, fails over to Backend A.
    backend_b.corrupt.store(true, Ordering::SeqCst);
    assert_eq!(fetch_into_fresh_dir(&slice_req, &m2).await, slice_bytes);
    assert_eq!(fetch_into_fresh_dir(&whole_req, &m2).await, whole_bytes);
    assert_eq!(backend_a.hits.load(Ordering::SeqCst), 3);
}

/// Changing ONLY `manifest.json`'s `mirrors[]` switches exact-fingerprint
/// prebuilt core downloads (`prebuilt::Reader` + `Fetcher`) between backends.
#[tokio::test]
async fn mirrors_file_switches_prebuilt_core_downloads_between_backends() {
    let _guard = network_test_guard().await;
    let _m = ScopedEnv::unset(MIRRORS_ENV);
    let _a = ScopedEnv::unset(ARTIFACT_MIRRORS_ENV);
    let _f = ScopedEnv::unset(MIRROR_FIRST_ENV);

    let fp = "e".repeat(64);
    let key = "v1/espressif/arduino-esp32-core/release/3.3.12/esp32s3/arduino-esp32-core-3.3.12-esp32s3.0123456789abcdef.tar.zst";
    let payload = b"prebuilt-core-archive".to_vec();

    let backend_a = start_backend(HashMap::from([(key.to_string(), payload.clone())])).await;
    let backend_b = start_backend(HashMap::from([(key.to_string(), payload.clone())])).await;
    let catalog = prebuilt_catalog_bytes(&fp, key, &payload);
    let manifest_srv = start_manifest_server(HashMap::from([
        ("shards/prebuilt.json".to_string(), catalog.clone()),
        (
            "manifest.json".to_string(),
            index_bytes(
                1,
                &[
                    ("do-a", &backend_a.base_url, 100),
                    ("r2-b", &backend_b.base_url, 50),
                ],
                "prebuilt-arduino-esp32",
                "shards/prebuilt.json",
                &catalog,
            ),
        ),
    ]))
    .await;

    let query = Query {
        framework: "arduino-esp32".into(),
        arch: "esp32s3".into(),
        abi: "gcc@1".into(),
        version: "3.3.12".into(),
        fp,
    };

    // Phase 1: mirrors = [A, B] -> served by Backend A.
    let tmp1 = tempfile::tempdir().unwrap();
    let reader1 = Reader::new(
        tmp1.path(),
        vec![manifest_srv.manifest_url.clone()],
        test_client(),
    );
    let Resolution::Hit(asset1) = reader1.resolve(&query).await else {
        panic!("expected hit in phase 1");
    };
    let art1 = Fetcher::new(tmp1.path(), test_client())
        .fetch(&asset1)
        .await
        .unwrap();
    assert_eq!(
        art1.url.as_deref(),
        Some(format!("{}/{key}", backend_a.base_url).as_str())
    );
    assert_eq!(backend_a.hits.load(Ordering::SeqCst), 1);
    assert_eq!(backend_b.hits.load(Ordering::SeqCst), 0);

    // Phase 2: switch ONLY manifest.json to mirrors = [B, A] -> served by Backend B.
    manifest_srv.set_file(
        "manifest.json",
        index_bytes(
            2,
            &[
                ("r2-b", &backend_b.base_url, 100),
                ("do-a", &backend_a.base_url, 50),
            ],
            "prebuilt-arduino-esp32",
            "shards/prebuilt.json",
            &catalog,
        ),
    );
    let tmp2 = tempfile::tempdir().unwrap();
    let reader2 = Reader::new(
        tmp2.path(),
        vec![manifest_srv.manifest_url.clone()],
        test_client(),
    );
    let Resolution::Hit(asset2) = reader2.resolve(&query).await else {
        panic!("expected hit in phase 2");
    };
    let art2 = Fetcher::new(tmp2.path(), test_client())
        .fetch(&asset2)
        .await
        .unwrap();
    assert_eq!(
        art2.url.as_deref(),
        Some(format!("{}/{key}", backend_b.base_url).as_str())
    );
    assert_eq!(backend_a.hits.load(Ordering::SeqCst), 1);
    assert_eq!(backend_b.hits.load(Ordering::SeqCst), 1);
}

#[allow(clippy::too_many_arguments)]
fn assert_all_four_classes_route_to(
    label: &str,
    mirrors: &[String],
    expected_primary: &str,
    expected_secondary: &str,
    pio_vendor: &str,
    pio_entry: &MirrorEntry,
    libs_vendor: &str,
    libs_entry: &MirrorEntry,
    tc_vendor: &str,
    tc_entry: &MirrorEntry,
) {
    let reg = resolve_with_mirrors(pio_vendor, Some(pio_entry), mirrors);
    assert!(
        reg.urls[reg.order[0]].starts_with(expected_primary),
        "{label} registry primary: {:?}",
        reg.urls
    );
    assert!(
        reg.urls[reg.order[1]].starts_with(expected_secondary),
        "{label} registry secondary: {:?}",
        reg.urls
    );

    let libs_sel = select_with_mirrors(
        &FetchRequest {
            name: "framework-arduinoespressif32-libs",
            version: "3.3.5",
            url: libs_vendor,
            variant: Some("esp32s3"),
            prebuilt_libs: PrebuiltLibsPolicy::Slices,
        },
        Some(libs_entry),
        "https://fastled.github.io/fbuild/mirror/manifest.json",
        mirrors,
    )
    .unwrap();
    assert!(libs_sel.url.starts_with(expected_primary), "{label} libs");
    assert!(
        libs_sel.fallback_urls[0].starts_with(expected_secondary),
        "{label} libs fallback"
    );

    let tc_sel = select_with_mirrors(
        &FetchRequest {
            name: "toolchain-xtensa-esp-elf",
            version: "14.2.0_20260121",
            url: tc_vendor,
            variant: Some("esp32s3"),
            prebuilt_libs: PrebuiltLibsPolicy::Slices,
        },
        Some(tc_entry),
        "https://fastled.github.io/fbuild/mirror/manifest.json",
        mirrors,
    )
    .unwrap();
    assert!(tc_sel.url.starts_with(expected_primary), "{label} tc");
    assert!(
        tc_sel.fallback_urls[0].starts_with(expected_secondary),
        "{label} tc fallback"
    );

    let arm_vendor = "https://developer.arm.com/-/media/Files/downloads/gnu/15.2.rel1/binrel/arm-gnu-toolchain-15.2.rel1-x86_64-arm-none-eabi.tar.xz";
    let arm = resolve_with_mirrors(arm_vendor, None, mirrors);
    assert!(
        arm.urls[arm.order[0]].starts_with(expected_primary),
        "{label} vendor"
    );
    assert!(
        arm.urls[arm.order[1]].starts_with(expected_secondary),
        "{label} vendor fallback"
    );
}

/// Cement the real committed `site/mirror/manifest.json` contract across all
/// four artifact classes (registry, `@esp-libs`, `@esp-toolchain`, `vendor/`).
#[tokio::test]
async fn committed_manifest_switches_all_four_artifact_classes_via_mirrors_alone() {
    let _guard = network_test_guard().await;
    let _m = ScopedEnv::unset(MIRRORS_ENV);
    let _a = ScopedEnv::unset(ARTIFACT_MIRRORS_ENV);
    let _f = ScopedEnv::unset(MIRROR_FIRST_ENV);

    let mirror_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join("site/mirror");
    let index =
        MirrorManifest::parse(&std::fs::read(mirror_dir.join("manifest.json")).unwrap()).unwrap();
    assert!(index.serial().unwrap_or(0) >= 1);

    let r2_base = R2_MIRROR.trim_end_matches("/{path}");
    let spaces_base = DO_SPACES_MIRROR.trim_end_matches("/{path}");
    let r2_first = index.effective_mirrors();
    assert_eq!(r2_first, vec![r2_base.to_string(), spaces_base.to_string()]);
    let spaces_first = vec![spaces_base.to_string(), r2_base.to_string()];

    let load_shard = |owner: &str| {
        let sref = index.shard_ref(owner).unwrap();
        MirrorManifest::parse(&std::fs::read(mirror_dir.join(&sref.url)).unwrap()).unwrap()
    };
    let pio_shard = load_shard("platformio");
    let pio_entry = pio_shard.entries().first().unwrap();
    let pio_vendor = pio_entry
        .urls
        .iter()
        .find(|u| u.starts_with("https://dl.registry.platformio.org/download/"))
        .unwrap();
    let libs_shard = load_shard("@esp-libs");
    let libs_entry = libs_shard.entries().first().unwrap();
    let tc_shard = load_shard("@esp-toolchain");
    let tc_entry = tc_shard.entries().first().unwrap();

    assert_all_four_classes_route_to(
        "R2 primary (committed)",
        &r2_first,
        r2_base,
        spaces_base,
        pio_vendor,
        pio_entry,
        libs_entry.urls.last().unwrap(),
        libs_entry,
        tc_entry.urls.last().unwrap(),
        tc_entry,
    );
    assert_all_four_classes_route_to(
        "DO Spaces primary (flipped)",
        &spaces_first,
        spaces_base,
        r2_base,
        pio_vendor,
        pio_entry,
        libs_entry.urls.last().unwrap(),
        libs_entry,
        tc_entry.urls.last().unwrap(),
        tc_entry,
    );
}

// ---------------------------------------------------------------------------
// #2241 adversarial audit regression tests
// ---------------------------------------------------------------------------

#[test]
fn mirror_base_rejects_backslash_bypass_bad_ports_and_traversal() {
    use super::manifest::{
        canonicalize_mirror_base, extract_bucket_key_from_url, is_safe_relative_path,
    };

    for bad in [
        "https://attacker.example\\.r2.dev",
        "https://artifacts.fbuild.dev:bogus",
        "https://artifacts.fbuild.dev:8443",
        "https:///no-host",
        "https://user@pub-abc.r2.dev",
        "https://pub-abc.r2.dev/../../escape",
        "https://pub-abc.r2.dev/%2e%2e/escape",
    ] {
        assert_eq!(
            canonicalize_mirror_base(bad),
            None,
            "{bad:?} must be rejected"
        );
    }
    assert_eq!(
        canonicalize_mirror_base("https://ARTIFACTS.FBUILD.DEV/"),
        Some("https://artifacts.fbuild.dev".to_string())
    );
    assert_eq!(
        extract_bucket_key_from_url("https://f003.backblazeb2.com/file/fbuild/v1/a/b.tar.zst"),
        Some("v1/a/b.tar.zst".to_string())
    );
    assert_eq!(
        extract_bucket_key_from_url("https://artifacts.fbuild.dev///"),
        None
    );
    assert_eq!(
        extract_bucket_key_from_url("https://artifacts.fbuild.dev/../../secret"),
        None
    );
    assert!(is_safe_relative_path("v1/foo..bar.tar.zst"));
    assert!(!is_safe_relative_path("v1/%2e%2e/secret"));
    assert!(!is_safe_relative_path("v1/a%2fb"));
}

#[test]
fn percent25_and_percent20_real_shards_preserve_exact_wire_encoding_on_r2() {
    let _m = ScopedEnv::unset(MIRRORS_ENV);
    let _a = ScopedEnv::unset(ARTIFACT_MIRRORS_ENV);
    let _f = ScopedEnv::unset(MIRROR_FIRST_ENV);

    let r2 = "https://pub-7c5c27ede6434441a4ba3cd065938e8c.r2.dev";
    let mirrors = vec![r2.to_string()];

    // Case 1: real `%2520` shard (S3 object key contains literal `%20`).
    let gpstar_vendor = "https://dl.registry.platformio.org/download/gpstartechnologies/library/GPStar%20Audio%20Serial/1.0.0/GPStarAudioSerial-1.0.0.tar.gz";
    let gpstar_spaces = "https://fbuild.sfo3.digitaloceanspaces.com/gpstartechnologies/library/GPStar%2520Audio%2520Serial/1.0.0/GPStarAudioSerial-1.0.0.tar.gz";
    let gpstar_entry = MirrorEntry {
        id: None,
        key: None,
        systems: vec![],
        urls: vec![gpstar_spaces.to_string(), gpstar_vendor.to_string()],
        sha256: Some("a".repeat(64)),
        yanked: false,
        slices: None,
    };
    let c = resolve_with_mirrors(gpstar_vendor, Some(&gpstar_entry), &mirrors);
    assert_eq!(
        c.urls[c.order[0]],
        format!(
            "{r2}/gpstartechnologies/library/GPStar%2520Audio%2520Serial/1.0.0/GPStarAudioSerial-1.0.0.tar.gz"
        )
    );

    // Case 2: real `%20` shard (S3 object key contains literal space).
    let embui_vendor = "https://dl.registry.platformio.org/download/dmytro%20korniienko/library/EmbUI/2.7.0/EmbUI-2.7.0.tar.gz";
    let embui_spaces = "https://fbuild.sfo3.digitaloceanspaces.com/dmytro%20korniienko/library/EmbUI/2.7.0/EmbUI-2.7.0.tar.gz";
    let embui_entry = MirrorEntry {
        id: None,
        key: None,
        systems: vec![],
        urls: vec![embui_spaces.to_string(), embui_vendor.to_string()],
        sha256: Some("b".repeat(64)),
        yanked: false,
        slices: None,
    };
    let c2 = resolve_with_mirrors(embui_vendor, Some(&embui_entry), &mirrors);
    assert_eq!(
        c2.urls[c2.order[0]],
        format!("{r2}/dmytro%20korniienko/library/EmbUI/2.7.0/EmbUI-2.7.0.tar.gz")
    );
}

#[tokio::test]
async fn circuit_breaker_ignores_404_recovers_after_cooldown_and_never_bricks_slices() {
    use super::mirrors::{download_verified_candidates_with, is_host_failure};

    let _guard = network_test_guard().await;
    assert!(!is_host_failure(&fbuild_core::FbuildError::PackageError(
        "download failed for https://x/y: HTTP 404 Not Found".into()
    )));
    assert!(!is_host_failure(&fbuild_core::FbuildError::PackageError(
        "failed to write partial download at /tmp/a.part: No space left on device".into()
    )));
    assert!(is_host_failure(&fbuild_core::FbuildError::PackageError(
        "download failed for https://x/y: HTTP 503 Service Unavailable".into()
    )));

    // Cooldown expiry transitions host to half-open.
    let breaker = MirrorCircuitBreaker::with_cooldown(Duration::from_millis(30));
    let url = "https://pub-test.r2.dev/a.bin";
    for _ in 0..3 {
        breaker.record_failure(url);
    }
    assert!(breaker.is_tripped(url));
    tokio::time::sleep(Duration::from_millis(45)).await;
    assert!(
        !breaker.is_tripped(url),
        "cooldown must allow half-open probe"
    );

    // Even when every mirror is tripped, verified candidate download still probes!
    let payload = b"slice-ok".to_vec();
    let sha = sha256_hex(&payload);
    let backend =
        start_backend(HashMap::from([("s.tar.zst".to_string(), payload.clone())])).await;
    let tripped = MirrorCircuitBreaker::with_cooldown(Duration::from_secs(600));
    let slice_url = format!("{}/s.tar.zst", backend.base_url);
    for _ in 0..3 {
        tripped.record_failure(&slice_url);
    }
    assert!(tripped.is_tripped(&slice_url));
    let tmp = tempfile::tempdir().unwrap();
    let got = download_verified_candidates_with(
        &test_client(),
        &[slice_url],
        "s.tar.zst",
        tmp.path(),
        payload.len() as u64,
        &sha,
        RetryTiming {
            max_attempts: 1,
            ..FAST_RETRY_TIMING
        },
        &tripped,
    )
    .await
    .expect("all-tripped mirrors must still be probed");
    assert_eq!(std::fs::read(got.as_path()).unwrap(), payload);
}

#[tokio::test]
async fn manifest_rejects_omitted_serial_and_isolates_cross_source_etags() {
    let _guard = network_test_guard().await;
    let s1_body = Arc::new(Mutex::new(
        serde_json::to_vec(&serde_json::json!({
            "kind": "Index",
            "schema_version": 1,
            "serial": 5,
            "tools": {}
        }))
        .unwrap(),
    ));
    let s1_fail = Arc::new(AtomicBool::new(false));
    let s2_saw_if_none_match = Arc::new(AtomicBool::new(false));

    let s1_b = s1_body.clone();
    let s1_f = s1_fail.clone();
    let app1 = Router::new().route(
        "/manifest.json",
        get(move || {
            let b = s1_b.clone();
            let f = s1_f.clone();
            async move {
                if f.load(Ordering::SeqCst) {
                    return StatusCode::SERVICE_UNAVAILABLE.into_response();
                }
                (
                    StatusCode::OK,
                    [(axum::http::header::ETAG, "\"etag-s1\"")],
                    b.lock().unwrap().clone(),
                )
                    .into_response()
            }
        }),
    );
    let l1 = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let u1 = format!("http://{}/manifest.json", l1.local_addr().unwrap());
    let t1 = tokio::spawn(async move {
        let _ = axum::serve(l1, app1).await;
    });

    let saw = s2_saw_if_none_match.clone();
    let app2 = Router::new().route(
        "/manifest.json",
        get(move |headers: axum::http::HeaderMap| {
            let saw = saw.clone();
            async move {
                if headers.contains_key(axum::http::header::IF_NONE_MATCH) {
                    saw.store(true, Ordering::SeqCst);
                }
                let doc = serde_json::to_vec(&serde_json::json!({
                    "kind": "Index",
                    "schema_version": 1,
                    "serial": 6,
                    "tools": {}
                }))
                .unwrap();
                (StatusCode::OK, doc).into_response()
            }
        }),
    );
    let l2 = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let u2 = format!("http://{}/manifest.json", l2.local_addr().unwrap());
    let t2 = tokio::spawn(async move {
        let _ = axum::serve(l2, app2).await;
    });

    let tmp = tempfile::tempdir().unwrap();
    let cache = tmp.path().join("manifest.json");
    let m1 = load_with(
        &test_client(),
        std::slice::from_ref(&u1),
        Some(&cache),
        CACHE_TTL,
    )
    .await
    .unwrap();
    assert_eq!(m1.serial(), Some(5));

    // Omitting `serial` must be rejected; cached serial 5 must survive.
    *s1_body.lock().unwrap() = serde_json::to_vec(&serde_json::json!({
        "kind": "Index",
        "schema_version": 1,
        "tools": {}
    }))
    .unwrap();
    let m2 = load_with(
        &test_client(),
        std::slice::from_ref(&u1),
        Some(&cache),
        Duration::ZERO,
    )
    .await
    .unwrap();
    assert_eq!(m2.serial(), Some(5));

    // Fail over to Source #2: must NOT leak Source #1's ETag!
    s1_fail.store(true, Ordering::SeqCst);
    let m3 = load_with(&test_client(), &[u1, u2], Some(&cache), Duration::ZERO)
        .await
        .unwrap();
    assert_eq!(m3.serial(), Some(6));
    assert!(
        !s2_saw_if_none_match.load(Ordering::SeqCst),
        "Source #1 ETag must never be sent to Source #2"
    );
    t1.abort();
    t2.abort();
}

#[tokio::test]
async fn daemon_process_cache_refreshes_after_ttl_and_recovers_from_outage() {
    use super::manifest::ProcessManifestCache;

    let _guard = network_test_guard().await;
    let down = Arc::new(AtomicBool::new(true));
    let serial = Arc::new(AtomicUsize::new(1));
    let d = down.clone();
    let s = serial.clone();
    let app = Router::new().route(
        "/manifest.json",
        get(move || {
            let d = d.clone();
            let s = s.clone();
            async move {
                if d.load(Ordering::SeqCst) {
                    return StatusCode::SERVICE_UNAVAILABLE.into_response();
                }
                let n = s.load(Ordering::SeqCst);
                let doc = serde_json::to_vec(&serde_json::json!({
                    "kind": "Index",
                    "schema_version": 1,
                    "serial": n,
                    "tools": {}
                }))
                .unwrap();
                (StatusCode::OK, doc).into_response()
            }
        }),
    );
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/manifest.json", l.local_addr().unwrap());
    let task = tokio::spawn(async move {
        let _ = axum::serve(l, app).await;
    });

    let cache = ProcessManifestCache::new();
    let ttl = Duration::from_millis(40);
    // Outage -> None, then recovers after cooldown!
    assert!(
        cache
            .get_or_refresh(&test_client(), std::slice::from_ref(&url), None, ttl, ttl)
            .await
            .is_none()
    );
    down.store(false, Ordering::SeqCst);
    tokio::time::sleep(Duration::from_millis(55)).await;
    let m1 = cache
        .get_or_refresh(&test_client(), std::slice::from_ref(&url), None, ttl, ttl)
        .await
        .expect("daemon cache must recover from initial outage");
    assert_eq!(m1.serial(), Some(1));

    // Publish serial 2 -> daemon picks it up after TTL expires!
    serial.store(2, Ordering::SeqCst);
    tokio::time::sleep(Duration::from_millis(55)).await;
    let m2 = cache
        .get_or_refresh(&test_client(), std::slice::from_ref(&url), None, ttl, ttl)
        .await
        .unwrap();
    assert_eq!(m2.serial(), Some(2));
    task.abort();
}

#[test]
fn artifact_mirrors_empty_opt_out_and_empty_base_absolute_slice_url() {
    let _m = ScopedEnv::unset(MIRRORS_ENV);
    let _a = ScopedEnv::set(ARTIFACT_MIRRORS_ENV, "");
    let _f = ScopedEnv::unset(MIRROR_FIRST_ENV);

    let sha = "c".repeat(64);
    let slice_url = "https://fbuild.sfo3.digitaloceanspaces.com/v1/espressif/esp32-arduino-libs/release/3.3.12/esp32s3/s.tar.zst";
    let mut slices = HashMap::new();
    slices.insert(
        "esp32s3".to_string(),
        super::manifest::SliceEntry {
            key: Some("v1/espressif/esp32-arduino-libs/release/3.3.12/esp32s3/s.tar.zst".into()),
            url: slice_url.to_string(),
            sha256: sha.clone(),
            size: 100,
            format: "tar.zst".to_string(),
        },
    );
    let entry = MirrorEntry {
        id: None,
        key: None,
        systems: vec![],
        urls: vec![
            "https://fbuild.sfo3.digitaloceanspaces.com/v1/whole.tar.xz".into(),
            "https://github.com/espressif/arduino-esp32/releases/download/3.3.12/whole.tar.xz"
                .into(),
        ],
        sha256: Some(sha),
        yanked: false,
        slices: Some(slices),
    };
    let req = FetchRequest {
        name: "framework-arduinoespressif32-libs",
        version: "3.3.12",
        url: "https://github.com/espressif/arduino-esp32/releases/download/3.3.12/whole.tar.xz",
        variant: Some("esp32s3"),
        prebuilt_libs: PrebuiltLibsPolicy::Slices,
    };
    // Empty `base` works for absolute slice URL, AND empty `FBUILD_ARTIFACT_MIRRORS`
    // does NOT inject R2 ahead of the published slice URL.
    let sel = select_with_mirrors(&req, Some(&entry), "", &[]).unwrap();
    assert_eq!(sel.url, slice_url);
    assert!(sel.fallback_urls.is_empty());
}

#[test]
fn prebuilt_operator_urls_deduplicates_and_treats_commas_as_opt_out() {
    let asset = crate::prebuilt::Asset {
        filename: "prebuilt.tar.zst".into(),
        size_bytes: 123,
        sha256: "d".repeat(64),
        urls: vec![
            "https://f003.backblazeb2.com/file/fbuild/v1/espressif/prebuilt/fp-1234567890abcdef/prebuilt.tar.zst".into(),
        ],
        provides: vec![],
        parts: vec![],
    };
    let query = Query {
        framework: "arduino-esp32".into(),
        version: "3.3.12".into(),
        arch: "esp32s3".into(),
        abi: "default".into(),
        fp: "1234567890abcdef".repeat(4),
    };
    assert!(crate::prebuilt::operator_urls(&asset, &query, Some(" , , "), true).is_empty());
    let urls = crate::prebuilt::operator_urls(
        &asset,
        &query,
        Some("https://pub-x.r2.dev/{path}, https://pub-x.r2.dev/{path}"),
        true,
    );
    assert_eq!(
        urls,
        vec![
            "https://pub-x.r2.dev/v1/espressif/prebuilt/fp-1234567890abcdef/prebuilt.tar.zst",
            "https://f003.backblazeb2.com/file/fbuild/v1/espressif/prebuilt/fp-1234567890abcdef/prebuilt.tar.zst",
        ]
    );
}
