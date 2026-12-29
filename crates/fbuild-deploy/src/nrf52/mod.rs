//! Nordic nRF52 firmware deployer (Adafruit / Seeed UF2 + Serial DFU bootloader).
//!
//! Supports:
//! 1. Explicit `UF2=<path>` mass-storage deploy (recovery from UF2 bootloader).
//! 2. Already-mounted nRF52 UF2 volume when no runtime CDC port is present.
//! 3. Standard Arduino/Seeed 1200-bps CDC touch -> Nordic Legacy Serial DFU
//!    (native Rust, zero external `adafruit-nrfutil` dependency), with fallback
//!    to UF2 mass-storage if the bootloader exposes a UF2 volume.
//! 4. Post-flash application CDC port reacquisition matched by USB serial number.

pub mod ihex;
pub mod serial_dfu;
pub mod uf2_volume;

use crate::{DeployOutcome, Deployer, DeploymentResult};
use fbuild_core::path::NormalizedPath;
use fbuild_core::platform::device::{SerialPortFacts, SerialPortTypeFacts};
use fbuild_core::usb::profiles::{self, UsbDeviceRole};
use fbuild_core::{FbuildError, Result};
use std::collections::BTreeSet;
use std::path::Path;
use std::time::{Duration, Instant};

const DEFAULT_BOOTLOADER_TIMEOUT: Duration = Duration::from_secs(15);
const DEFAULT_POST_DEPLOY_TIMEOUT: Duration = Duration::from_secs(15);
const SERIAL_DFU_BAUD: u32 = 115_200;

/// Nordic nRF52840 deployer implementing [`Deployer`].
pub struct Nrf52Deployer {
    bootloader_timeout: Duration,
    post_deploy_timeout: Duration,
    family_id: u32,
}

impl Default for Nrf52Deployer {
    fn default() -> Self {
        Self::new(DEFAULT_BOOTLOADER_TIMEOUT, DEFAULT_POST_DEPLOY_TIMEOUT)
    }
}

impl Nrf52Deployer {
    pub fn new(bootloader_timeout: Duration, post_deploy_timeout: Duration) -> Self {
        Self {
            bootloader_timeout,
            post_deploy_timeout,
            family_id: ihex::NRF52840_FAMILY_ID,
        }
    }
}

fn port_usb_identity(facts: &SerialPortFacts) -> Option<(u16, u16, Option<&str>)> {
    match &facts.port_type {
        SerialPortTypeFacts::Usb(usb) => Some((usb.vid, usb.pid, usb.serial_number.as_deref())),
        SerialPortTypeFacts::Unknown => None,
    }
}

fn is_nrf52_bootloader_identity(vid: u16, pid: u16) -> bool {
    profiles::profiles_for(vid, pid).iter().any(|p| {
        p.platform.as_deref() == Some("nordicnrf52")
            && matches!(
                p.role,
                UsbDeviceRole::BootloaderUf2 | UsbDeviceRole::BootloaderDfu
            )
    })
}

fn is_nrf52_runtime_identity(vid: u16, pid: u16) -> bool {
    profiles::profiles_for(vid, pid).iter().any(|p| {
        p.platform.as_deref() == Some("nordicnrf52") && p.role == UsbDeviceRole::RuntimeCdc
    })
}

/// Trigger Adafruit/Seeed TinyUSB 1200-bps bootloader entry.
///
/// `Adafruit_USBD_CDC::tud_cdc_line_state_cb` checks `bit_rate == 1200` on the
/// `!dtr` edge, so baud MUST be set to 1200 before deasserting DTR.
fn touch_1200bps_nrf52(port: &str) -> Result<()> {
    match serialport::new(port, 1200)
        .timeout(Duration::from_secs(2))
        .open()
    {
        Ok(mut serial) => {
            let _ = serial.set_baud_rate(1200);
            let _ = serial.write_data_terminal_ready(true);
            fbuild_core::time::sleep_blocking(Duration::from_millis(100));
            let _ = serial.write_data_terminal_ready(false);
            fbuild_core::time::sleep_blocking(Duration::from_millis(50));
            Ok(())
        }
        Err(e) if e.kind() == serialport::ErrorKind::NoDevice => Ok(()),
        Err(e) => Err(FbuildError::SerialError(format!(
            "failed to trigger nRF52 1200-bps reset on {port}: {e}"
        ))),
    }
}

#[derive(Debug, Clone)]
enum BootloaderEndpoint {
    SerialDfu(String),
    Uf2Volume(NormalizedPath),
}

fn wait_for_bootloader_endpoint(
    timeout: Duration,
    target_serial: Option<&str>,
    pre_touch_ports: &BTreeSet<String>,
    pre_touch_port: Option<&str>,
    pre_touch_volumes: &BTreeSet<NormalizedPath>,
) -> Option<BootloaderEndpoint> {
    let deadline = Instant::now() + timeout;
    let mut saw_disconnect = pre_touch_port.is_none();

    while Instant::now() < deadline {
        // 1. Check for a newly mounted nRF52 UF2 volume (e.g. GPREGRET=0x57).
        let _ = uf2_volume::try_mount_nrf52_uf2_devices();
        let volumes = uf2_volume::find_nrf52_uf2_volumes(&uf2_volume::volume_roots());
        if let Some(vol) = volumes.into_iter().find(|v| !pre_touch_volumes.contains(v)) {
            return Some(BootloaderEndpoint::Uf2Volume(vol));
        }

        // 2. Check serial ports for the nRF52 bootloader CDC endpoint.
        if let Ok(ports) = fbuild_core::platform::device::available_serial_ports() {
            if let Some(orig) = pre_touch_port {
                if !ports.iter().any(|p| p.port_name == orig) {
                    saw_disconnect = true;
                }
            }
            // 2a. Prefer exact USB serial match with a known nRF52 bootloader profile.
            if let Some(expected_ser) = target_serial {
                if let Some(found) = ports.iter().find(|p| {
                    port_usb_identity(p).is_some_and(|(vid, pid, ser)| {
                        ser == Some(expected_ser) && is_nrf52_bootloader_identity(vid, pid)
                    })
                }) {
                    return Some(BootloaderEndpoint::SerialDfu(found.port_name.clone()));
                }
            }
            // 2b. Accept either the touched port itself OR any newly-appeared port
            // whose VID/PID transitioned to an nRF52 bootloader profile (mbed and
            // Adafruit cores format the nRF52840 USB serial differently, and Linux
            // often reuses the same /dev/ttyACMn node after re-enumeration).
            if let Some(found) = ports.iter().find(|p| {
                let is_target_or_new = pre_touch_port == Some(p.port_name.as_str())
                    || !pre_touch_ports.contains(&p.port_name);
                is_target_or_new
                    && port_usb_identity(p)
                        .is_some_and(|(vid, pid, _)| is_nrf52_bootloader_identity(vid, pid))
            }) {
                return Some(BootloaderEndpoint::SerialDfu(found.port_name.clone()));
            }
            // 2c. Fallback if profile cache is unavailable: same USB serial after disconnect.
            if saw_disconnect {
                if let Some(expected_ser) = target_serial {
                    if let Some(found) = ports.iter().find(|p| {
                        port_usb_identity(p).is_some_and(|(_, _, ser)| ser == Some(expected_ser))
                    }) {
                        return Some(BootloaderEndpoint::SerialDfu(found.port_name.clone()));
                    }
                }
            }
        }

        fbuild_core::time::sleep_blocking(Duration::from_millis(100));
    }
    None
}

fn wait_for_runtime_port(
    timeout: Duration,
    target_serial: Option<&str>,
    pre_flash_ports: &BTreeSet<String>,
    bootloader_port: Option<&str>,
) -> Option<String> {
    // Give the bootloader a moment to reboot and drop its USB enumeration.
    fbuild_core::time::sleep_blocking(Duration::from_millis(400));
    let deadline = Instant::now() + timeout;
    let mut saw_bl_gone = bootloader_port.is_none();

    while Instant::now() < deadline {
        if let Ok(ports) = fbuild_core::platform::device::available_serial_ports() {
            if let Some(bl) = bootloader_port {
                if !ports.iter().any(|p| p.port_name == bl) {
                    saw_bl_gone = true;
                }
            }

            if let Some(expected_ser) = target_serial {
                if let Some(found) = ports.iter().find(|p| {
                    port_usb_identity(p).is_some_and(|(vid, pid, ser)| {
                        ser == Some(expected_ser) && !is_nrf52_bootloader_identity(vid, pid)
                    })
                }) {
                    if probe_port_openable(&found.port_name) {
                        return Some(found.port_name.clone());
                    }
                }
            }

            if let Some(found) = ports.iter().find(|p| {
                let is_target_or_new = bootloader_port == Some(p.port_name.as_str())
                    || !pre_flash_ports.contains(&p.port_name)
                    || target_serial.is_none();
                is_target_or_new
                    && port_usb_identity(p)
                        .is_some_and(|(vid, pid, _)| is_nrf52_runtime_identity(vid, pid))
            }) {
                if probe_port_openable(&found.port_name) {
                    return Some(found.port_name.clone());
                }
            }
            let _ = saw_bl_gone;
        }
        fbuild_core::time::sleep_blocking(Duration::from_millis(150));
    }
    None
}

fn probe_port_openable(port: &str) -> bool {
    serialport::new(port, 115_200)
        .timeout(Duration::from_millis(100))
        .open()
        .is_ok()
}

fn load_firmware_image(firmware_path: &Path) -> Result<ihex::ParsedHexImage> {
    let raw = std::fs::read(firmware_path).map_err(|e| {
        FbuildError::DeployFailed(format!(
            "failed to read nRF52 firmware {}: {e}",
            firmware_path.display()
        ))
    })?;
    let ext = firmware_path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase);
    match ext.as_deref() {
        Some("hex" | "ihex") => ihex::parse_intel_hex(&raw),
        _ => Err(FbuildError::DeployFailed(format!(
            "unsupported nRF52 firmware format {} (expected .hex)",
            firmware_path.display()
        ))),
    }
}

fn flash_uf2_endpoint(
    image: &ihex::ParsedHexImage,
    vol: &Path,
    family_id: u32,
    post_deploy_timeout: Duration,
    target_serial: Option<&str>,
    pre_ports: &BTreeSet<String>,
) -> Result<DeploymentResult> {
    let uf2 = ihex::encode_binary_to_uf2(&image.bytes, image.base_address, family_id)?;
    let dest = uf2_volume::write_uf2_to_volume(&uf2, vol)?;
    let runtime_port = wait_for_runtime_port(post_deploy_timeout, target_serial, pre_ports, None);
    Ok(DeploymentResult {
        success: true,
        message: format!(
            "flashed {} bytes via nRF52 UF2 ({})",
            image.bytes.len(),
            dest.display()
        ),
        port: runtime_port,
        stdout: format!("wrote {} bytes UF2 to {}", uf2.len(), dest.display()),
        stderr: String::new(),
        outcome: DeployOutcome::FullFlash,
    })
}

fn flash_serial_dfu_endpoint(
    image: &ihex::ParsedHexImage,
    dfu_port: &str,
    post_deploy_timeout: Duration,
    target_serial: Option<&str>,
    pre_ports: &BTreeSet<String>,
) -> Result<DeploymentResult> {
    tracing::info!(
        port = %dfu_port,
        bytes = image.bytes.len(),
        base = format_args!("0x{:08x}", image.base_address),
        "flashing nRF52 via Nordic Legacy Serial DFU"
    );
    fbuild_core::time::sleep_blocking(Duration::from_millis(300));
    let mut serial = serialport::new(dfu_port, SERIAL_DFU_BAUD)
        .timeout(Duration::from_millis(250))
        .open()
        .map_err(|e| {
            FbuildError::DeployFailed(format!("failed to open nRF52 DFU port {dfu_port}: {e}"))
        })?;
    let _ = serial.write_data_terminal_ready(true);
    serial_dfu::flash_app_over_serial_dfu(
        &mut *serial,
        &image.bytes,
        serial_dfu::SerialDfuTiming::default(),
    )?;
    drop(serial);

    let runtime_port = wait_for_runtime_port(
        post_deploy_timeout,
        target_serial,
        pre_ports,
        Some(dfu_port),
    );
    Ok(DeploymentResult {
        success: true,
        message: format!(
            "flashed {} bytes via nRF52 Serial DFU on {dfu_port}",
            image.bytes.len()
        ),
        port: runtime_port,
        stdout: format!(
            "flashed {} bytes (base 0x{:08x}) via Nordic Legacy Serial DFU",
            image.bytes.len(),
            image.base_address
        ),
        stderr: String::new(),
        outcome: DeployOutcome::FullFlash,
    })
}

fn deploy_blocking(
    firmware_path: &Path,
    port: Option<&str>,
    family_id: u32,
    bootloader_timeout: Duration,
    post_deploy_timeout: Duration,
) -> Result<DeploymentResult> {
    let image = load_firmware_image(firmware_path)?;
    let existing_ports =
        fbuild_core::platform::device::available_serial_ports().unwrap_or_default();
    let pre_ports: BTreeSet<String> = existing_ports.iter().map(|p| p.port_name.clone()).collect();

    // Path 1: Explicit `UF2=<path>` selector (direct UF2 recovery).
    if let Some(vol_path) = port.and_then(uf2_volume::parse_explicit_uf2_selector) {
        return flash_uf2_endpoint(
            &image,
            &vol_path,
            family_id,
            post_deploy_timeout,
            None,
            &pre_ports,
        );
    }

    let pre_volumes: BTreeSet<NormalizedPath> =
        uf2_volume::find_nrf52_uf2_volumes(&uf2_volume::volume_roots())
            .into_iter()
            .collect();
    let selected_facts =
        port.and_then(|name| existing_ports.iter().find(|p| p.port_name == name).cloned());
    let target_serial = selected_facts
        .as_ref()
        .and_then(port_usb_identity)
        .and_then(|(_, _, ser)| ser.map(str::to_string));

    // Path 2: No active serial port, but a unique nRF52 UF2 volume is already mounted.
    if selected_facts.is_none() {
        let _ = uf2_volume::try_mount_nrf52_uf2_devices();
        let mounted = uf2_volume::find_nrf52_uf2_volumes(&uf2_volume::volume_roots());
        if mounted.len() == 1 {
            return flash_uf2_endpoint(
                &image,
                &mounted[0],
                family_id,
                post_deploy_timeout,
                None,
                &pre_ports,
            );
        }
    }

    let already_bootloader = selected_facts
        .as_ref()
        .and_then(port_usb_identity)
        .is_some_and(|(vid, pid, _)| is_nrf52_bootloader_identity(vid, pid));

    // Path 3: Already in bootloader CDC mode vs 1200-bps touch -> bootloader.
    let endpoint = if already_bootloader {
        BootloaderEndpoint::SerialDfu(port.unwrap_or_default().to_string())
    } else {
        let touch_port = port.ok_or_else(|| {
            FbuildError::DeployFailed(
                "no nRF52 serial port or UF2 volume found; connect the board or double-tap reset"
                    .to_string(),
            )
        })?;
        tracing::info!(
            port = touch_port,
            "triggering nRF52 1200-bps bootloader touch"
        );
        touch_1200bps_nrf52(touch_port)?;
        wait_for_bootloader_endpoint(
            bootloader_timeout,
            target_serial.as_deref(),
            &pre_ports,
            Some(touch_port),
            &pre_volumes,
        )
        .ok_or_else(|| {
            FbuildError::DeployFailed(format!(
                "nRF52 bootloader did not appear after 1200-bps touch on {touch_port}; double-tap reset to enter UF2 bootloader"
            ))
        })?
    };

    match endpoint {
        BootloaderEndpoint::Uf2Volume(vol) => flash_uf2_endpoint(
            &image,
            &vol,
            family_id,
            post_deploy_timeout,
            target_serial.as_deref(),
            &pre_ports,
        ),
        BootloaderEndpoint::SerialDfu(dfu_port) => flash_serial_dfu_endpoint(
            &image,
            &dfu_port,
            post_deploy_timeout,
            target_serial.as_deref(),
            &pre_ports,
        ),
    }
}

#[async_trait::async_trait]
impl Deployer for Nrf52Deployer {
    async fn deploy(
        &self,
        _project_dir: &Path,
        _env_name: &str,
        firmware_path: &Path,
        port: Option<&str>,
    ) -> Result<DeploymentResult> {
        let fw = firmware_path.to_path_buf();
        let port_owned = port.map(str::to_string);
        let family_id = self.family_id;
        let bl_timeout = self.bootloader_timeout;
        let post_timeout = self.post_deploy_timeout;

        tokio::task::spawn_blocking(move || {
            deploy_blocking(
                &fw,
                port_owned.as_deref(),
                family_id,
                bl_timeout,
                post_timeout,
            )
        })
        .await
        .map_err(|e| FbuildError::DeployFailed(format!("nRF52 deploy task panicked: {e}")))?
    }

    fn owns_post_flash_port_discovery(&self) -> bool {
        true
    }
}
