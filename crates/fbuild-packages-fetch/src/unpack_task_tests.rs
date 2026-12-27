use std::io::Write;
use std::sync::Mutex;

use super::*;
use crate::toolchain_gcc_ar_tests::{serve_once, zip_bytes};
use crate::{CacheSubdir, PackageBase, install_lock};

/// Far more reads than any test waits for: 1 MB of incompressible data.
fn noise() -> Vec<u8> {
    let mut state = 0x9e37_79b9_7f4a_7c15_u64;
    (0..1_000_000)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state as u8
        })
        .collect()
}

fn slow(report_interval: Duration, read_pause: Duration) -> UnpackTiming {
    UnpackTiming {
        report_interval,
        read_pause,
    }
}

/// A package whose server answers one download with `body`.
async fn package(root: &Path, body: Vec<u8>) -> PackageBase {
    PackageBase::with_cache_root(
        "slow-tool",
        "1.0",
        &serve_once(body).await,
        "slow-tool",
        None,
        CacheSubdir::Toolchains,
        root,
        &root.join("cache"),
    )
}

/// Collects log lines; the daemon's liveness counter moves on nothing else.
#[derive(Clone, Default)]
struct Logged(Arc<Mutex<Vec<u8>>>);

impl Write for Logged {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Logged {
    fn capture() -> (Self, tracing::subscriber::DefaultGuard) {
        let logged = Self::default();
        let writer = logged.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .finish();
        (logged, tracing::subscriber::set_default(subscriber))
    }

    fn lines(&self, needle: &str) -> Vec<String> {
        String::from_utf8_lossy(&self.0.lock().unwrap())
            .lines()
            .filter(|line| line.contains(needle))
            .map(String::from)
            .collect()
    }
}

/// The reported defect: a limit around an install did not fire while the
/// archive was being unpacked. Afterwards nothing half-unpacked and no lock may
/// remain, and the next install must succeed (FastLED/fbuild#2689).
#[tokio::test]
async fn a_limit_stops_a_slow_install_and_leaves_nothing_behind() {
    let tmp = tempfile::TempDir::new().unwrap();
    let body = zip_bytes("pkg/bin/tool", &noise());
    let mut base = package(tmp.path(), body.clone()).await;
    base.unpack_timing = slow(REPORT_INTERVAL, Duration::from_millis(100));
    let target = base.install_path();
    let staging = base.install_staging_path(&target);

    // Give up as soon as the first bytes are on disk. If unpacking held the
    // runtime, this would only get its turn after the last byte.
    let started = async {
        loop {
            match std::fs::metadata(staging.join("pkg/bin/tool")) {
                Ok(tool) if tool.len() > 0 => break tool.len(),
                _ => tokio::time::sleep(Duration::from_millis(5)).await,
            }
        }
    };
    tokio::select! {
        done = base.staged_install(|_| Ok(())) => panic!("must still be unpacking, got {done:?}"),
        begun = tokio::time::timeout(Duration::from_secs(30), started) => {
            let written = begun.expect("unpacking must begin");
            assert!(written < 1_000_000, "the caller only ran after the last byte");
        }
    }

    // The thread cleans up, then releases the lock; an installer that waits for
    // the lock therefore never meets the old files.
    let lock = tokio::time::timeout(
        Duration::from_secs(30),
        install_lock::acquire_for_install(&target, "slow-tool", "1.0"),
    )
    .await
    .expect("the lock must be released")
    .unwrap();
    assert!(!staging.exists(), "half-unpacked files were left behind");
    assert!(!target.exists());
    drop(lock);

    let again = package(tmp.path(), body).await;
    let installed = again.staged_install(|_| Ok(())).await.unwrap();
    assert_eq!(
        std::fs::read(installed.join("pkg/bin/tool")).unwrap(),
        noise()
    );
}

/// A failed install leaves no staging directory either.
#[tokio::test]
async fn a_failed_install_removes_its_staging_directory() {
    let tmp = tempfile::TempDir::new().unwrap();
    let base = package(tmp.path(), b"not a zip".to_vec()).await;
    let staging = base.install_staging_path(&base.install_path());

    assert!(base.staged_install(|_| Ok(())).await.is_err());

    assert!(!staging.exists());
}

/// Every reader has to notice the stop. `ErrorKind::Interrupted` would be
/// retried for ever by some of them.
#[test]
fn every_archive_format_stops_when_cancelled() {
    let tmp = tempfile::TempDir::new().unwrap();
    let mut header = tar::Header::new_gnu();
    header.set_size(noise().len() as u64);
    header.set_mode(0o644);
    header.set_cksum();
    let mut tar = tar::Builder::new(Vec::new());
    tar.append_data(&mut header, "pkg/tool", noise().as_slice())
        .unwrap();
    let tar = tar.into_inner().unwrap();
    let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    gz.write_all(&tar).unwrap();
    let mut bz2 = bzip2::write::BzEncoder::new(Vec::new(), bzip2::Compression::fast());
    bz2.write_all(&tar).unwrap();
    let mut xz = xz2::write::XzEncoder::new(Vec::new(), 1);
    xz.write_all(&tar).unwrap();
    for (name, bytes) in [
        ("a.tar.gz", gz.finish().unwrap()),
        ("a.tar.bz2", bz2.finish().unwrap()),
        ("a.tar.xz", xz.finish().unwrap()),
        ("a.tar.zst", zstd::encode_all(tar.as_slice(), 1).unwrap()),
        ("a.zip", zip_bytes("pkg/tool", &noise())),
    ] {
        let archive = tmp.path().join(name);
        std::fs::write(&archive, bytes).unwrap();
        let monitor = UnpackMonitor::default();
        let whole = tmp.path().join(format!("{name}-whole"));
        std::fs::create_dir_all(&whole).unwrap();
        extractor::extract_monitored(&archive, &whole, &monitor).unwrap();
        assert!(monitor.read_bytes() > 900_000, "{name}: bytes not counted");

        monitor.cancelled.store(true, Ordering::Release);
        let stopped = tmp.path().join(format!("{name}-stopped"));
        std::fs::create_dir_all(&stopped).unwrap();
        assert!(
            extractor::extract_monitored(&archive, &stopped, &monitor).is_err(),
            "{name}: ignored the stop"
        );
    }
}

/// Slow but moving: every report carries bytes and a rate.
#[tokio::test]
async fn a_slow_unpacking_logs_bytes_and_rate() {
    let (logged, _subscriber) = Logged::capture();
    let tmp = tempfile::TempDir::new().unwrap();
    let mut base = package(tmp.path(), zip_bytes("pkg/bin/tool", &noise())).await;
    base.unpack_timing = slow(Duration::from_millis(250), Duration::from_millis(15));

    base.staged_install(|_| Ok(())).await.unwrap();

    let lines = logged.lines("MB/s");
    assert!(lines.len() >= 2, "progress must be logged, got {lines:?}");
    assert!(
        lines
            .iter()
            .all(|line| line.contains("extracting slow-tool 1.0: read ")
                && line.contains(" of 1.0 MB (")),
        "{lines:?}"
    );
}

/// A standstill is named once. Repeating it would look like life to the CLI's
/// stall watchdog and hide a real hang (FastLED/fbuild#2646).
#[tokio::test]
async fn a_standstill_is_logged_once() {
    let (logged, _subscriber) = Logged::capture();
    let mut report = Report::new(InstallPhase::Extracting, "tool 1.0", 10_000_000);

    report.publish(4_000_000);
    report.publish(4_000_000);
    report.publish(4_000_000);
    assert_eq!(logged.lines("no progress").len(), 1);
    assert_eq!(logged.lines("read 4.0 of 10.0 MB (40%)").len(), 2);

    report.publish(5_000_000);
    report.publish(5_000_000);
    assert_eq!(logged.lines("no progress").len(), 2);
}
