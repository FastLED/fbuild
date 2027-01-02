//! Follows one board across the esptool runs of a deploy.
//!
//! A deploy runs several esptool children in a row (verify, flash-id, write).
//! A board on native USB drops off the bus when it resets outside esptool's
//! control, comes back a few hundred milliseconds later, and may get another
//! node name. The next child then failed with "could not open port", or would
//! have talked to whichever board had taken over the old name. Each step
//! therefore asks for the node that carries the board's own USB serial *now*.
//!
//! Only a MAC-shaped serial is followed. That is what Espressif native USB
//! reports, and it is unique. Bridge serials (`0001`, or none) are shared
//! between boards, and a bridge stays enumerated while the chip resets, so
//! those ports are used exactly as requested.

use std::path::Path;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use fbuild_core::{FbuildError, Result};
use fbuild_serial::ports::port_name_matches;
use serialport::SerialPortType;

use super::deployer::Esp32Deployer;
use super::native_usb::{REENUMERATION_DEADLINE, mac_serial};
use super::verify::VerifyOutcome;

/// A serial port name and the USB serial number of the device behind it.
pub(super) type UsbTty = (String, Option<String>);

/// The host operations behind [`BoardPort`]. A struct so tests can replay a
/// re-enumeration without a device.
#[derive(Clone)]
pub(super) struct PortHost {
    pub list: Arc<dyn Fn() -> Result<Vec<UsbTty>> + Send + Sync>,
    pub opens: Arc<dyn Fn(&str) -> bool + Send + Sync>,
    /// How long a board that left the bus gets to come back.
    pub deadline: Duration,
    /// Normalized MAC of the board this deployer first talked to. One deployer
    /// serves one deploy, so verify and write must reach the same board even
    /// if the port name changes hands between the two calls.
    pub board: Arc<OnceLock<String>>,
}

impl PortHost {
    pub(super) fn live() -> Self {
        Self {
            list: Arc::new(live_usb_ttys),
            opens: Arc::new(port_opens),
            deadline: REENUMERATION_DEADLINE,
            board: Arc::default(),
        }
    }

    async fn list(&self) -> Result<Vec<UsbTty>> {
        let list = Arc::clone(&self.list);
        tokio::task::spawn_blocking(move || list())
            .await
            .map_err(|e| FbuildError::SerialError(format!("port enumeration task failed: {e}")))?
    }

    async fn opens(&self, port: &str) -> bool {
        let opens = Arc::clone(&self.opens);
        let port = port.to_string();
        tokio::task::spawn_blocking(move || opens(&port))
            .await
            .unwrap_or(false)
    }
}

fn live_usb_ttys() -> Result<Vec<UsbTty>> {
    // Linux: the metadata-only walk, because the full enumeration can stall
    // for seconds on one slow USB device (FastLED/fbuild#2260).
    let ports = match fbuild_serial::sysfs_usb::live_root() {
        Some(root) => fbuild_serial::ports::serial_selector_candidates(&root),
        None => fbuild_serial::ports::available_ports().map_err(|e| {
            FbuildError::SerialError(format!("failed to enumerate serial ports: {e}"))
        })?,
    };
    Ok(ports
        .into_iter()
        .filter(|p| !p.health.is_known_unhealthy())
        .map(|p| match p.info.port_type {
            SerialPortType::UsbPort(usb) => (p.info.port_name, usb.serial_number),
            _ => (p.info.port_name, None),
        })
        .collect())
}

fn port_opens(port: &str) -> bool {
    serialport::new(port, 115_200)
        .timeout(Duration::from_millis(50))
        .open()
        .is_ok()
}

/// The port of the board being deployed to.
pub(super) struct BoardPort {
    host: PortHost,
    port: String,
    /// Normalized MAC of the board, when its USB serial is one.
    mac: Option<String>,
}

impl BoardPort {
    /// The board of this deploy: the one that is on `port` right now, or the
    /// one an earlier step identified, wherever it is by now.
    pub(super) async fn identify(host: PortHost, port: &str) -> Result<Self> {
        if let Some(mac) = host.board.get().cloned() {
            let mut board = Self {
                host,
                port: port.to_string(),
                mac: Some(mac),
            };
            board.follow().await?;
            return Ok(board);
        }
        let mac = match host.list().await {
            Ok(ttys) => ttys
                .into_iter()
                .find(|(name, _)| port_name_matches(name, port))
                .and_then(|(_, serial)| mac_serial(serial.as_deref()?)),
            Err(e) => {
                tracing::warn!(port, "cannot identify the board on this port: {e}");
                None
            }
        };
        if let Some(mac) = &mac {
            let _ = host.board.set(mac.clone());
        }
        Ok(Self {
            host,
            port: port.to_string(),
            mac,
        })
    }

    pub(super) fn port(&self) -> &str {
        &self.port
    }

    /// Point [`Self::port`] at the node the board has now, waiting (bounded)
    /// while it is off the bus. Returns at once when nothing changed.
    pub(super) async fn follow(&mut self) -> Result<()> {
        let Some(mac) = self.mac.as_deref() else {
            return Ok(());
        };
        let started = tokio::time::Instant::now();
        let mut left_the_bus = false;
        loop {
            if let Some(port) = node_of(mac, &self.port, self.host.list().await?) {
                if port == self.port && !left_the_bus {
                    return Ok(());
                }
                // The node can exist before udev has set its permissions.
                if self.host.opens(&port).await {
                    tracing::info!(
                        port = %port,
                        previous = %self.port,
                        waited_ms = started.elapsed().as_millis() as u64,
                        "board {mac} re-enumerated"
                    );
                    self.port = port;
                    return Ok(());
                }
            }
            left_the_bus = true;
            if started.elapsed() >= self.host.deadline {
                return Err(FbuildError::DeployFailed(format!(
                    "the board with USB serial {mac} left {} during the deploy and no usable port \
                     for it came back within {}s; refusing to use another board's port. \
                     Reconnect or reset it, then retry",
                    self.port,
                    self.host.deadline.as_secs()
                )));
            }
            fbuild_core::time::sleep(fbuild_core::time::POLL_100MS).await;
        }
    }
}

/// The node that carries `mac`. Keeps the spelling of `current` when that is
/// still it; `None` when the board is absent or exposes several other nodes.
fn node_of(mac: &str, current: &str, ttys: Vec<UsbTty>) -> Option<String> {
    let mut nodes: Vec<String> = ttys
        .into_iter()
        .filter(|(_, serial)| serial.as_deref().and_then(mac_serial).as_deref() == Some(mac))
        .map(|(name, _)| name)
        .collect();
    if nodes.iter().any(|name| port_name_matches(name, current)) {
        return Some(current.to_string());
    }
    if nodes.len() == 1 { nodes.pop() } else { None }
}

impl Esp32Deployer {
    /// [`Self::try_verify_deployment`], plus the port the board is on
    /// afterwards, which is the one to write to.
    ///
    /// A failed verify can leave the board re-enumerating: it is then gone for
    /// a moment and may return under another name. `Err` means it did not
    /// come back.
    pub async fn verify_and_follow(
        &self,
        firmware_path: &Path,
        port: &str,
    ) -> Result<(Result<VerifyOutcome>, String)> {
        let mut board = BoardPort::identify(self.port_host.clone(), port).await?;
        let outcome = self
            .try_verify_deployment(firmware_path, board.port())
            .await;
        let writes_next = match &outcome {
            Ok(VerifyOutcome::Match { .. }) => false,
            Ok(VerifyOutcome::Mismatch { .. }) => true,
            Err(e) => !e.is_port_still_held(),
        };
        if writes_next {
            if let Err(lost) = board.follow().await {
                if let Err(verify) = &outcome {
                    tracing::warn!(
                        port,
                        "verify-flash failed before the board was lost: {verify}"
                    );
                }
                return Err(lost);
            }
        }
        Ok((outcome, board.port().to_string()))
    }
}
