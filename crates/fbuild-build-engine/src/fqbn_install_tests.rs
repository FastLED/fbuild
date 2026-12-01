//! Tests for [`super`] — planning from an index, and a real install over
//! loopback HTTP (the only plain-`http` the policy allows).

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use fbuild_core::path::NormalizedPath;

use super::{host_system_keys, install, plan_from_json, plan_with_hosts};
use crate::fqbn::Fqbn;

const HOST: &str = "x86_64-linux-gnu";

// ---- fixtures ----

struct Archive {
    bytes: Vec<u8>,
    file_name: String,
    url: String,
}

impl Archive {
    fn checksum(&self) -> String {
        format!("SHA-256:{}", sha256_hex(&self.bytes))
    }

    fn size(&self) -> String {
        self.bytes.len().to_string()
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn tar_gz(entries: &[(&str, &str)]) -> Vec<u8> {
    use flate2::Compression;
    use flate2::write::GzEncoder;
    let mut encoder = GzEncoder::new(Vec::new(), Compression::fast());
    {
        let mut builder = tar::Builder::new(&mut encoder);
        for (name, content) in entries {
            let mut header = tar::Header::new_gnu();
            header.set_size(content.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            builder
                .append_data(&mut header, name, content.as_bytes())
                .expect("append tar entry");
        }
        builder.finish().expect("finish tar");
    }
    encoder.finish().expect("finish gzip")
}

fn core_archive(port: u16) -> Archive {
    Archive {
        bytes: tar_gz(&[
            ("boards.txt", "demo.name=Demo board\n"),
            ("platform.txt", "name=Demo platform\ncompiler.c.cmd=gcc\n"),
        ]),
        file_name: "demo-core-1.2.3.tar.gz".to_string(),
        url: format!("http://127.0.0.1:{port}/demo-core-1.2.3.tar.gz"),
    }
}

fn tool_archive(port: u16) -> Archive {
    Archive {
        bytes: tar_gz(&[("demo-gcc-9.9/bin/demo-gcc", "#!/bin/sh\n")]),
        file_name: "demo-gcc-9.9.tar.gz".to_string(),
        url: format!("http://127.0.0.1:{port}/demo-gcc-9.9.tar.gz"),
    }
}

/// Index JSON in the real shape: `archiveFileName`, `toolsDependencies`,
/// `systems[].host`, and `size` as a STRING, as Arduino publishes it.
fn index_json(host: &str, core: &Archive, tool: &Archive) -> String {
    serde_json::json!({
        "packages": [{
            "name": "Demo",
            "maintainer": "Demo",
            "platforms": [{
                "name": "Demo boards",
                "architecture": "dummy",
                "version": "1.2.3",
                "category": "Contributed",
                "url": core.url,
                "archiveFileName": core.file_name,
                "checksum": core.checksum(),
                "size": core.size(),
                "boards": [{"name": "Demo board"}],
                "toolsDependencies": [{
                    "packager": "Demo",
                    "name": "demo-gcc",
                    "version": "9.9"
                }]
            }],
            "tools": [{
                "name": "demo-gcc",
                "version": "9.9",
                "systems": [{
                    "host": host,
                    "url": tool.url,
                    "archiveFileName": tool.file_name,
                    "checksum": tool.checksum(),
                    "size": tool.size()
                }]
            }]
        }]
    })
    .to_string()
}

fn hosts() -> Vec<String> {
    vec![HOST.to_string()]
}

// ---- planning ----

#[test]
fn a_plan_names_the_package_then_the_tools_it_needs() {
    let core = core_archive(1);
    let tool = tool_archive(1);
    let json = index_json(HOST, &core, &tool);
    let fqbn = Fqbn::parse("Demo:dummy:demo").expect("parse fqbn");
    let data = NormalizedPath::from("/tmp/data");
    let plan = super::plan_with_hosts(&json, &fqbn, None, &data, &hosts(), "<test>")
        .expect("plan the install");
    let labels: Vec<String> = plan.steps.iter().map(|step| step.target.label()).collect();
    assert_eq!(labels, ["Demo:dummy@1.2.3", "Demo:demo-gcc@9.9"]);
    assert_eq!(
        plan.steps[0].destination.display_slash(),
        "/tmp/data/packages/Demo/hardware/dummy/1.2.3"
    );
    assert_eq!(
        plan.steps[1].destination.display_slash(),
        "/tmp/data/packages/Demo/tools/demo-gcc/9.9"
    );
    assert_eq!(plan.steps[0].size, core.bytes.len() as u64);
    assert_eq!(plan.steps[0].sha256, sha256_hex(&core.bytes));
}

#[test]
fn several_versions_are_refused_until_one_is_named() {
    let json = r#"{"packages":[{"name":"Demo","platforms":[
        {"architecture":"dummy","version":"1.0.0"},
        {"architecture":"dummy","version":"1.2.3"}]}]}"#;
    let fqbn = Fqbn::parse("Demo:dummy:demo").expect("parse fqbn");
    let data = NormalizedPath::from("/tmp/data");
    let error = super::plan_with_hosts(json, &fqbn, None, &data, &hosts(), "index.json")
        .expect_err("two versions must be refused");
    let text = error.to_string();
    assert!(text.contains("offers 2 versions"), "got: {text}");
    assert!(text.contains("1.0.0, 1.2.3"), "got: {text}");
    assert!(text.contains("pass the version explicitly"), "got: {text}");
}

#[test]
fn an_explicit_version_must_exist_in_the_index() {
    let json = r#"{"packages":[{"name":"Demo","platforms":[
        {"architecture":"dummy","version":"1.2.3"}]}]}"#;
    let fqbn = Fqbn::parse("Demo:dummy:demo").expect("parse fqbn");
    let data = NormalizedPath::from("/tmp/data");
    let error = super::plan_with_hosts(json, &fqbn, Some("9.9.9"), &data, &hosts(), "index.json")
        .expect_err("absent version must be refused");
    assert!(
        error.to_string().contains("version `9.9.9`"),
        "got: {error}"
    );
}

#[test]
fn an_unknown_vendor_lists_the_packages_the_index_carries() {
    let json = r#"{"packages":[{"name":"Other","platforms":[]}]}"#;
    let fqbn = Fqbn::parse("Demo:dummy:demo").expect("parse fqbn");
    let data = NormalizedPath::from("/tmp/data");
    let error = super::plan_with_hosts(json, &fqbn, None, &data, &hosts(), "index.json")
        .expect_err("unknown vendor must be refused");
    let text = error.to_string();
    assert!(text.contains("no package `Demo`"), "got: {text}");
    assert!(text.contains("packages: Other"), "got: {text}");
}

#[test]
fn an_unknown_host_names_the_hosts_the_index_offers() {
    let core = core_archive(1);
    let tool = tool_archive(1);
    let json = index_json("i686-mingw32", &core, &tool);
    let fqbn = Fqbn::parse("Demo:dummy:demo").expect("parse fqbn");
    let data = NormalizedPath::from("/tmp/data");
    let error = super::plan_with_hosts(&json, &fqbn, None, &data, &hosts(), "index.json")
        .expect_err("unknown host must be refused");
    let text = error.to_string();
    assert!(
        text.contains("no archive of tool `Demo:demo-gcc@9.9`"),
        "got: {text}"
    );
    assert!(text.contains("hosts: i686-mingw32"), "got: {text}");
}

#[test]
fn plain_http_is_accepted_because_the_index_digest_is_the_guarantee() {
    // Measured on the published Seeeduino index: its `openocd` and `mkspiffs`
    // tools are served over plain `http`. The archive is pinned by the SHA-256
    // in the caller-supplied index, so the transport is not the identity.
    let core = core_archive(1);
    let tool = tool_archive(1);
    let json = index_json(HOST, &core, &tool)
        .replace("http://127.0.0.1:1/", "http://downloads.example.test/");
    let fqbn = Fqbn::parse("Demo:dummy:demo").expect("parse fqbn");
    let data = NormalizedPath::from("/tmp/data");
    let plan = super::plan_with_hosts(&json, &fqbn, None, &data, &hosts(), "index.json")
        .expect("plain http must be accepted");
    assert_eq!(plan.steps.len(), 2);
}

#[test]
fn an_unsupported_scheme_is_refused_by_name() {
    let core = core_archive(1);
    let tool = tool_archive(1);
    let json =
        index_json(HOST, &core, &tool).replace("http://127.0.0.1:1/", "ftp://files.example.test/");
    let fqbn = Fqbn::parse("Demo:dummy:demo").expect("parse fqbn");
    let data = NormalizedPath::from("/tmp/data");
    let error = super::plan_with_hosts(&json, &fqbn, None, &data, &hosts(), "index.json")
        .expect_err("ftp must be refused");
    let text = error.to_string();
    assert!(text.contains("scheme `ftp` is not"), "got: {text}");
    assert!(text.contains("only `http` and `https`"), "got: {text}");
}

#[test]
fn https_is_accepted() {
    let core = core_archive(1);
    let tool = tool_archive(1);
    let mut json = index_json(HOST, &core, &tool);
    json = json.replace("http://127.0.0.1:1/", "https://files.example.test/");
    let fqbn = Fqbn::parse("Demo:dummy:demo").expect("parse fqbn");
    let data = NormalizedPath::from("/tmp/data");
    let plan = super::plan_with_hosts(&json, &fqbn, None, &data, &hosts(), "index.json")
        .expect("https must be accepted");
    assert_eq!(plan.steps.len(), 2);
}

#[test]
fn a_non_sha256_checksum_is_refused_by_name() {
    let core = core_archive(1);
    let tool = tool_archive(1);
    let mut json = index_json(HOST, &core, &tool);
    json = json.replace(&core.checksum(), "MD5:0123456789abcdef0123456789abcdef");
    let fqbn = Fqbn::parse("Demo:dummy:demo").expect("parse fqbn");
    let data = NormalizedPath::from("/tmp/data");
    let error = super::plan_with_hosts(&json, &fqbn, None, &data, &hosts(), "index.json")
        .expect_err("md5 must be refused");
    let text = error.to_string();
    assert!(
        text.contains("verifies `Demo:dummy@1.2.3` with `MD5`"),
        "got: {text}"
    );
    assert!(text.contains("only `SHA-256`"), "got: {text}");
}

#[test]
fn a_short_sha256_digest_is_refused() {
    let core = core_archive(1);
    let tool = tool_archive(1);
    let mut json = index_json(HOST, &core, &tool);
    json = json.replace(&core.checksum(), "SHA-256:abc123");
    let fqbn = Fqbn::parse("Demo:dummy:demo").expect("parse fqbn");
    let data = NormalizedPath::from("/tmp/data");
    let error = super::plan_with_hosts(&json, &fqbn, None, &data, &hosts(), "index.json")
        .expect_err("short digest must be refused");
    assert!(error.to_string().contains("not 64"), "got: {error}");
}

#[test]
fn a_missing_size_is_refused() {
    let json = r#"{"packages":[{"name":"Demo","platforms":[{
        "architecture":"dummy","version":"1.2.3",
        "url":"https://files.example.test/core.tar.gz",
        "checksum":"SHA-256:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"}]}]}"#;
    let fqbn = Fqbn::parse("Demo:dummy:demo").expect("parse fqbn");
    let data = NormalizedPath::from("/tmp/data");
    let error = super::plan_with_hosts(json, &fqbn, None, &data, &hosts(), "index.json")
        .expect_err("missing size must be refused");
    assert!(
        error.to_string().contains("gives no `size`"),
        "got: {error}"
    );
}

#[test]
fn a_malformed_unrelated_entry_does_not_break_the_index() {
    // The published Seeed index really carries a *platform* object inside a
    // `tools` array (no `host`, no `systems`). A strict parse rejected the
    // whole file, which made every other package in it unusable.
    let core = core_archive(1);
    let tool = tool_archive(1);
    let json = index_json(HOST, &core, &tool).replace(
        "\"tools\":[",
        "\"tools\":[{\"name\":\"junk\",\"version\":\"1.0.0\",\"architecture\":\"mbed\",\
         \"boards\":[{\"name\":\"x\"}],\"category\":\"Contributed\"}, ",
    );
    let fqbn = Fqbn::parse("Demo:dummy:demo").expect("parse fqbn");
    let data = NormalizedPath::from("/tmp/data");
    let plan = super::plan_with_hosts(&json, &fqbn, None, &data, &hosts(), "<test>")
        .expect("an unrelated malformed tool entry must not fail the plan");
    assert_eq!(plan.steps.len(), 2);
}

#[test]
fn the_host_keys_are_never_empty_on_a_supported_host() {
    let keys = host_system_keys();
    assert!(
        !keys.is_empty(),
        "a supported host must map to an index key"
    );
    assert!(keys.iter().all(|key| key.contains('-')), "got: {keys:?}");
}

// ---- installing over loopback HTTP ----

/// One request per connection, `200` with the body for that path (or `404`).
async fn serve(routes: HashMap<String, Vec<u8>>) -> (u16, Arc<AtomicUsize>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let hits = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&hits);
    let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        let _ = ready_tx.send(());
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            counter.fetch_add(1, Ordering::SeqCst);
            let routes = routes.clone();
            tokio::spawn(async move {
                let mut buffer = vec![0u8; 4096];
                let read = stream.read(&mut buffer).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&buffer[..read]).to_string();
                let path = request.split_whitespace().nth(1).unwrap_or("/").to_string();
                let response = match routes.get(&path) {
                    Some(body) => {
                        let mut head = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        )
                        .into_bytes();
                        head.extend_from_slice(body);
                        head
                    }
                    None => {
                        b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                            .to_vec()
                    }
                };
                let _ = stream.write_all(&response).await;
                let _ = stream.shutdown().await;
            });
        }
    });
    ready_rx.await.expect("server ready");
    (port, hits)
}

#[tokio::test]
async fn install_writes_the_canonical_layout_and_reuses_it_without_a_download() {
    let core = core_archive(0);
    let tool = tool_archive(0);
    let mut routes = HashMap::new();
    routes.insert("/demo-core-1.2.3.tar.gz".to_string(), core.bytes.clone());
    routes.insert("/demo-gcc-9.9.tar.gz".to_string(), tool.bytes.clone());
    let (port, hits) = serve(routes).await;
    let core = core_archive(port);
    let tool = tool_archive(port);
    let json = index_json(HOST, &core, &tool);
    let fqbn = Fqbn::parse("Demo:dummy:demo").expect("parse fqbn");
    let temp = tempfile::tempdir().expect("tempdir");
    let data = NormalizedPath::new(temp.path());
    let plan = super::plan_with_hosts(&json, &fqbn, None, &data, &hosts(), "<test>")
        .expect("plan the install");

    let report = install(&plan).await.expect("install");
    assert!(report.steps.iter().all(|step| !step.reused), "{report:?}");
    assert_eq!(hits.load(Ordering::SeqCst), 2, "one request per archive");
    let package_root = data.join("packages/Demo/hardware/dummy/1.2.3");
    assert!(package_root.join("boards.txt").as_path().is_file());
    assert!(package_root.join("platform.txt").as_path().is_file());
    let tool_root = data.join("packages/Demo/tools/demo-gcc/9.9");
    assert!(
        tool_root.join("bin/demo-gcc").as_path().is_file(),
        "the tool's single top-level directory must be flattened"
    );

    // Second run: every step reused, no network at all.
    let again = install(&plan).await.expect("second install");
    assert!(again.steps.iter().all(|step| step.reused), "{again:?}");
    assert_eq!(hits.load(Ordering::SeqCst), 2, "reuse must not download");
    assert!(again.render().contains("state=reused"));
}

#[tokio::test]
async fn a_corrupt_archive_is_refused_before_extraction() {
    let core = core_archive(0);
    let tool = tool_archive(0);
    // Same length as the index describes, different bytes: only the checksum
    // can catch this, and it must catch it before anything is extracted.
    let served = tar_gz(&[("boards.txt", "demo.name=Wrong core\n")]);
    let mut routes = HashMap::new();
    routes.insert("/demo-core-1.2.3.tar.gz".to_string(), served.clone());
    routes.insert("/demo-gcc-9.9.tar.gz".to_string(), tool.bytes.clone());
    let (port, _hits) = serve(routes).await;
    let core = Archive {
        bytes: core.bytes,
        file_name: "demo-core-1.2.3.tar.gz".to_string(),
        url: format!("http://127.0.0.1:{port}/demo-core-1.2.3.tar.gz"),
    };
    let tool = Archive {
        bytes: tool.bytes,
        file_name: "demo-gcc-9.9.tar.gz".to_string(),
        url: format!("http://127.0.0.1:{port}/demo-gcc-9.9.tar.gz"),
    };
    let json = index_json(HOST, &core, &tool);
    // The index must not trip the size guard first, or this would test that
    // guard instead of the digest.
    let json = json.replacen(
        &format!("\"size\":\"{}\"", core.bytes.len()),
        &format!("\"size\":\"{}\"", served.len()),
        1,
    );
    let fqbn = Fqbn::parse("Demo:dummy:demo").expect("parse fqbn");
    let temp = tempfile::tempdir().expect("tempdir");
    let data = NormalizedPath::new(temp.path());
    let plan = super::plan_with_hosts(&json, &fqbn, None, &data, &hosts(), "<test>")
        .expect("plan the install");
    let error = install(&plan).await.expect_err("checksum must fail");
    let text = error.to_string();
    assert!(text.contains("checksum"), "got: {text}");
    assert!(
        !text.contains("bytes, but the package index"),
        "got: {text}"
    );
    assert!(
        !data
            .join("packages/Demo/hardware/dummy/1.2.3")
            .as_path()
            .exists(),
        "a refused archive must leave no installed package"
    );
}

#[tokio::test]
async fn a_size_mismatch_is_refused_and_names_both_lengths() {
    let core = core_archive(0);
    let tool = tool_archive(0);
    let mut routes = HashMap::new();
    routes.insert(
        "/demo-core-1.2.3.tar.gz".to_string(),
        [core.bytes.clone(), b"extra".to_vec()].concat(),
    );
    routes.insert("/demo-gcc-9.9.tar.gz".to_string(), tool.bytes.clone());
    let (port, _hits) = serve(routes).await;
    let core = core_archive(port);
    let tool = tool_archive(port);
    let json = index_json(HOST, &core, &tool);
    let fqbn = Fqbn::parse("Demo:dummy:demo").expect("parse fqbn");
    let temp = tempfile::tempdir().expect("tempdir");
    let data = NormalizedPath::new(temp.path());
    let plan = super::plan_with_hosts(&json, &fqbn, None, &data, &hosts(), "<test>")
        .expect("plan the install");
    let error = install(&plan).await.expect_err("size must fail");
    let text = error.to_string();
    assert!(text.contains("is "), "got: {text}");
    assert!(
        text.contains("bytes, but the package index says"),
        "got: {text}"
    );
}

#[tokio::test]
async fn an_archive_without_the_package_files_is_refused() {
    let core = Archive {
        bytes: tar_gz(&[("README.md", "not a package\n")]),
        file_name: "demo-core-1.2.3.tar.gz".to_string(),
        url: String::new(),
    };
    let tool = tool_archive(0);
    let mut routes = HashMap::new();
    routes.insert("/demo-core-1.2.3.tar.gz".to_string(), core.bytes.clone());
    routes.insert("/demo-gcc-9.9.tar.gz".to_string(), tool.bytes.clone());
    let (port, _hits) = serve(routes).await;
    let core = Archive {
        url: format!("http://127.0.0.1:{port}/demo-core-1.2.3.tar.gz"),
        ..core
    };
    let tool = tool_archive(port);
    let json = index_json(HOST, &core, &tool);
    let fqbn = Fqbn::parse("Demo:dummy:demo").expect("parse fqbn");
    let temp = tempfile::tempdir().expect("tempdir");
    let data = NormalizedPath::new(temp.path());
    let plan = super::plan_with_hosts(&json, &fqbn, None, &data, &hosts(), "<test>")
        .expect("plan the install");
    let error = install(&plan)
        .await
        .expect_err("a non-package must be refused");
    let text = error.to_string();
    assert!(
        text.contains("does not contain boards.txt and platform.txt"),
        "got: {text}"
    );
    assert!(text.contains("entries: README.md"), "got: {text}");
}

#[test]
fn plan_from_json_uses_this_host() {
    // The public entry point must not panic or require a host list.
    let core = core_archive(1);
    let tool = tool_archive(1);
    let keys = host_system_keys();
    let json = index_json(&keys[0], &core, &tool);
    let fqbn = Fqbn::parse("Demo:dummy:demo").expect("parse fqbn");
    let data = NormalizedPath::from("/tmp/data");
    let plan = plan_from_json(&json, &fqbn, Some("1.2.3"), &data).expect("plan");
    assert_eq!(plan.steps.len(), 2);
    assert_eq!(plan.data_dir.display_slash(), "/tmp/data");
}

#[test]
fn a_dependency_without_a_packager_uses_the_packages_own_name() {
    let core = core_archive(1);
    let tool = tool_archive(1);
    let json = index_json(HOST, &core, &tool).replace("\"packager\":\"Demo\",", "");
    let fqbn = Fqbn::parse("Demo:dummy:demo").expect("parse fqbn");
    let data = NormalizedPath::from("/tmp/data");
    let plan = plan_with_hosts(&json, &fqbn, None, &data, &hosts(), "<test>").expect("plan");
    assert_eq!(plan.steps[1].target.label(), "Demo:demo-gcc@9.9");
}
