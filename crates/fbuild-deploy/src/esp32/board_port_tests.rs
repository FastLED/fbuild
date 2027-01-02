//! A board that re-enumerates between two esptool runs must be flashed on the
//! port it comes back on, and no other board may ever be flashed instead.
//!
//! The deploys here drive the real spawn path with a scripted `esptool`. The
//! script drops a marker file when the board "resets", and the injected port
//! list replays the USB re-enumeration from there.

#![cfg(test)]

use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use fbuild_core::Result;
use fbuild_core::path::NormalizedPath;

use fbuild_serial::usb_reacquire::UsbTty;

use super::board_port::{BoardPort, PortHost};
use super::deployer::Esp32Deployer;
use super::tests::test_esptool_params;
use crate::{Deployer, DeploymentResult};

const BOARD: &str = "80:F1:B2:00:00:01";
const OTHER: &str = "8C:BF:EA:00:00:02";
const OLD: &str = "/dev/ttyFAKE0";
const NEW: &str = "/dev/ttyFAKE1";

fn tty(name: &str, serial: &str) -> UsbTty {
    (name.to_string(), Some(serial.to_string()))
}

/// A bus where the board is on [`OLD`] until `dropped` exists. It then misses
/// two enumerations, and after that the bus looks like `after`, which a
/// `back` marker tells the scripted esptool.
fn host(dir: &Path, after: Vec<UsbTty>) -> PortHost {
    let dropped = NormalizedPath::new(dir.join("dropped"));
    let back = NormalizedPath::new(dir.join("back"));
    let seen_since_drop = AtomicUsize::new(0);
    PortHost {
        list: Arc::new(move || {
            if !dropped.as_path().exists() {
                return Ok(vec![tty(OLD, BOARD)]);
            }
            if seen_since_drop.fetch_add(1, Ordering::SeqCst) < 2 {
                return Ok(vec![]);
            }
            std::fs::write(back.as_path(), "").unwrap();
            Ok(after.clone())
        }),
        opens: Arc::new(|_| true),
        deadline: Duration::from_millis(600),
        board: Arc::default(),
    }
}

struct Bench {
    tmp: tempfile::TempDir,
    deployer: Esp32Deployer,
}

impl Bench {
    /// `esptool` drops the board off the bus and fails on the `drops_on`
    /// subcommand, the first time it runs. Until the board is back every run
    /// fails to open the port; everything else succeeds.
    fn new(drops_on: &str, after: Vec<UsbTty>) -> Self {
        let tmp = tempfile::TempDir::new().unwrap();
        let script = tmp.path().join("esptool");
        let staging = tmp.path().join("esptool.staging");
        std::fs::write(tmp.path().join("firmware.bin"), [0u8; 32]).unwrap();
        // Written aside and renamed: exec of a file another test thread still
        // holds open for writing fails with ETXTBSY.
        std::fs::write(
            &staging,
            format!(
                "#!/bin/sh\n\
                 cd '{dir}'\n\
                 echo \"$@\" >> argv.log\n\
                 if [ ! -e dropped ]; then case \" $* \" in *\" {drops_on} \"*)\n\
                   : > dropped\n\
                   echo 'A serial exception error occurred: Write timeout' >&2\n\
                   exit 1;; esac; fi\n\
                 if [ -e dropped ] && [ ! -e back ]; then\n\
                   echo 'Could not open the port: No such file or directory' >&2\n\
                   exit 2; fi\n\
                 echo 'Detected flash size: 4MB'\n",
                dir = tmp.path().display()
            ),
        )
        .unwrap();
        fbuild_core::platform::fs::set_executable(&staging).unwrap();
        std::fs::rename(&staging, &script).unwrap();

        let mut deployer = Esp32Deployer::new(
            "esp32p4",
            "460800",
            "0x2000",
            "0x8000",
            "0x10000",
            &test_esptool_params(),
            false,
        )
        .with_esptool_path(Some(NormalizedPath::new(&script)));
        deployer.port_host = host(tmp.path(), after);
        deployer.app_reset = Arc::new(|_| Ok(()));
        Self { tmp, deployer }
    }

    fn firmware(&self) -> NormalizedPath {
        NormalizedPath::new(self.tmp.path().join("firmware.bin"))
    }

    /// The daemon's sequence: verify, then write on the port that yields.
    async fn verify_then_write(&self) -> Result<DeploymentResult> {
        let firmware = self.firmware();
        let (outcome, port) = self
            .deployer
            .verify_and_follow(firmware.as_path(), OLD)
            .await?;
        assert!(outcome.is_err(), "the scripted verify fails");
        self.write(&port).await
    }

    async fn write(&self, port: &str) -> Result<DeploymentResult> {
        let firmware = self.firmware();
        self.deployer
            .deploy(self.tmp.path(), "default", firmware.as_path(), Some(port))
            .await
    }

    /// `(subcommand, port)` of every esptool run, in order.
    fn runs(&self) -> Vec<(String, String)> {
        let log = std::fs::read_to_string(self.tmp.path().join("argv.log")).unwrap_or_default();
        log.lines()
            .map(|line| {
                let args: Vec<&str> = line.split(' ').collect();
                let port = args.iter().position(|a| *a == "--port").unwrap() + 1;
                let command = ["verify-flash", "flash-id", "write-flash"]
                    .into_iter()
                    .find(|c| args.contains(c))
                    .unwrap();
                (command.to_string(), args[port].to_string())
            })
            .collect()
    }
}

fn runs(expected: &[(&str, &str)]) -> Vec<(String, String)> {
    expected
        .iter()
        .map(|(command, port)| (command.to_string(), port.to_string()))
        .collect()
}

fn scripted_esptool_runs_here() -> bool {
    !fbuild_core::platform::host::is_windows()
}

#[tokio::test]
async fn write_waits_for_a_board_that_dropped_during_verify() {
    if !scripted_esptool_runs_here() {
        return;
    }
    let bench = Bench::new("verify-flash", vec![tty(OLD, BOARD)]);
    let result = bench.verify_then_write().await.unwrap();
    assert!(result.success, "{}", result.message);
    assert_eq!(result.port.as_deref(), Some(OLD));
    assert_eq!(
        bench.runs(),
        runs(&[
            ("verify-flash", OLD),
            ("flash-id", OLD),
            ("write-flash", OLD)
        ])
    );
}

#[tokio::test]
async fn write_follows_the_board_and_not_the_port_name() {
    if !scripted_esptool_runs_here() {
        return;
    }
    let bench = Bench::new("verify-flash", vec![tty(OLD, OTHER), tty(NEW, BOARD)]);
    let result = bench.verify_then_write().await.unwrap();
    assert!(result.success, "{}", result.message);
    assert_eq!(result.port.as_deref(), Some(NEW));
    assert_eq!(
        bench.runs(),
        runs(&[
            ("verify-flash", OLD),
            ("flash-id", NEW),
            ("write-flash", NEW)
        ])
    );
}

#[tokio::test]
async fn nothing_is_written_when_only_another_board_is_left() {
    if !scripted_esptool_runs_here() {
        return;
    }
    let bench = Bench::new("verify-flash", vec![tty(OLD, OTHER)]);
    let error = bench.verify_then_write().await.unwrap_err().to_string();
    assert!(error.contains("80F1B2000001"), "{error}");
    assert!(error.contains(OLD), "{error}");
    assert_eq!(bench.runs(), runs(&[("verify-flash", OLD)]));
}

#[tokio::test]
async fn write_follows_a_board_that_dropped_during_the_flash_size_probe() {
    if !scripted_esptool_runs_here() {
        return;
    }
    let bench = Bench::new("flash-id", vec![tty(OLD, OTHER), tty(NEW, BOARD)]);
    let result = bench.write(OLD).await.unwrap();
    assert!(result.success, "{}", result.message);
    assert_eq!(result.port.as_deref(), Some(NEW));
    assert_eq!(
        bench.runs(),
        runs(&[("flash-id", OLD), ("write-flash", NEW)])
    );
}

/// The port name can change hands between the verify and the write calls too.
#[tokio::test]
async fn the_board_is_remembered_from_verify_to_write() {
    if !scripted_esptool_runs_here() {
        return;
    }
    let mut bench = Bench::new("verify-flash", vec![tty(OLD, BOARD)]);
    let firmware = bench.firmware();
    let (_, port) = bench
        .deployer
        .verify_and_follow(firmware.as_path(), OLD)
        .await
        .unwrap();
    assert_eq!(port, OLD);

    bench.deployer.port_host.list = Arc::new(|| Ok(vec![tty(OLD, OTHER), tty(NEW, BOARD)]));
    let result = bench.write(&port).await.unwrap();
    assert_eq!(result.port.as_deref(), Some(NEW));
    assert_eq!(
        bench.runs(),
        runs(&[
            ("verify-flash", OLD),
            ("flash-id", NEW),
            ("write-flash", NEW)
        ])
    );
}

/// The one existing write retry (a write that cannot attach to the probe's
/// bootloader) must not go to a stale port either.
#[tokio::test]
async fn handover_retry_follows_the_board() {
    if !scripted_esptool_runs_here() {
        return;
    }
    let bench = Bench::new("write-flash", vec![tty(OLD, OTHER), tty(NEW, BOARD)]);
    let result = bench.write(OLD).await.unwrap();
    assert!(result.success, "{}", result.message);
    assert_eq!(result.port.as_deref(), Some(NEW));
    assert_eq!(
        bench.runs(),
        runs(&[
            ("flash-id", OLD),
            ("write-flash", OLD),
            ("write-flash", NEW)
        ])
    );
}

/// A bridge serial is not unique, so it must never move a deploy to another
/// port; such a port is used as requested, without waiting.
#[tokio::test]
async fn a_bridge_port_is_never_followed() {
    let calls = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&calls);
    let host = PortHost {
        list: Arc::new(move || {
            Ok(if counted.fetch_add(1, Ordering::SeqCst) == 0 {
                vec![tty(OLD, "0001")]
            } else {
                vec![tty(NEW, "0001")]
            })
        }),
        opens: Arc::new(|_| true),
        deadline: Duration::from_secs(60),
        board: Arc::default(),
    };
    let mut board = BoardPort::identify(host, OLD).await.unwrap();
    board.follow().await.unwrap();
    assert_eq!(board.port(), OLD);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

/// Opening the port moves DTR/RTS, so a board that never left must not be
/// probed; one that came back is ready only once its node opens.
#[tokio::test]
async fn only_a_returned_port_is_probed_and_it_must_open() {
    let bus = Arc::new(Mutex::new(vec![tty(OLD, BOARD)]));
    let probes = Arc::new(AtomicUsize::new(0));
    let (listed, counted) = (Arc::clone(&bus), Arc::clone(&probes));
    let host = PortHost {
        list: Arc::new(move || Ok(listed.lock().unwrap().clone())),
        opens: Arc::new(move |_| counted.fetch_add(1, Ordering::SeqCst) >= 2),
        deadline: Duration::from_secs(60),
        board: Arc::default(),
    };
    let mut board = BoardPort::identify(host, OLD).await.unwrap();
    board.follow().await.unwrap();
    assert_eq!(probes.load(Ordering::SeqCst), 0);

    *bus.lock().unwrap() = vec![tty(NEW, BOARD)];
    board.follow().await.unwrap();
    assert_eq!(board.port(), NEW);
    assert_eq!(probes.load(Ordering::SeqCst), 3);
}

#[tokio::test]
async fn a_board_with_several_new_ports_is_ambiguous() {
    let calls = AtomicUsize::new(0);
    let host = PortHost {
        list: Arc::new(move || {
            Ok(if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                vec![tty(OLD, BOARD)]
            } else {
                vec![tty(NEW, BOARD), tty("/dev/ttyFAKE2", BOARD)]
            })
        }),
        opens: Arc::new(|_| true),
        deadline: Duration::ZERO,
        board: Arc::default(),
    };
    let mut board = BoardPort::identify(host, OLD).await.unwrap();
    assert!(board.follow().await.is_err());
    assert!(Path::new(board.port()) == Path::new(OLD));
}
