//! Find the board again after the one-shot PnP recovery helper ran
//! (FastLED/fbuild#1152, #1331), or after it re-enumerated in the middle of a
//! deploy (FastLED/fbuild#2813).

use std::time::{Duration, Instant};

/// A serial port name and the USB serial number of the device behind it.
pub type UsbTty = (String, Option<String>);

/// Every serial port that is not known to be unhealthy, enumerated now.
pub fn present_usb_ttys() -> fbuild_core::Result<Vec<UsbTty>> {
    // Linux: the metadata-only walk, because the full enumeration can stall
    // for seconds on one slow USB device (FastLED/fbuild#2260).
    let ports = match crate::sysfs_usb::live_root() {
        Some(root) => crate::ports::serial_selector_candidates(&root),
        None => crate::ports::available_ports().map_err(|e| {
            fbuild_core::FbuildError::SerialError(format!("failed to enumerate serial ports: {e}"))
        })?,
    };
    Ok(ports
        .into_iter()
        .filter(|port| !port.health.is_known_unhealthy())
        .map(|port| match port.info.port_type {
            serialport::SerialPortType::UsbPort(usb) => (port.info.port_name, usb.serial_number),
            _ => (port.info.port_name, None),
        })
        .collect())
}

/// Whether `port` can be opened right now. Blocking, and opening moves
/// DTR/RTS, so only ask about a port nothing is talking to.
pub fn port_opens(port: &str) -> bool {
    serialport::new(port, 115_200)
        .timeout(Duration::from_millis(50))
        .open()
        .is_ok()
}

/// Bounded post-recovery rescan (FastLED/fbuild#1152): fresh enumerations
/// only, health-eligible records only, and a bounded open probe before any
/// name is reported. Stale COM names and prior scan facts are never reused.
pub async fn reacquire_recovered_port(
    request: &fbuild_core::usb::UsbRecoveryRequest,
) -> Option<String> {
    const REACQUIRE_WINDOW: Duration = Duration::from_secs(10);
    const REACQUIRE_POLL: Duration = Duration::from_millis(500);
    let started = Instant::now();
    while started.elapsed() < REACQUIRE_WINDOW {
        let request = request.clone();
        let found = tokio::task::spawn_blocking(move || {
            let ports = crate::ports::available_ports().ok()?;
            ports
                .into_iter()
                .filter(|port| !port.health.is_known_unhealthy())
                .filter(|port| is_recovered_endpoint(&request, port))
                .find_map(|port| {
                    serialport::new(&port.info.port_name, 115_200)
                        .timeout(Duration::from_millis(250))
                        .open()
                        .ok()
                        .map(|_| port.info.port_name)
                })
        })
        .await
        .ok()
        .flatten();
        if found.is_some() {
            return found;
        }
        tokio::time::sleep(REACQUIRE_POLL).await;
    }
    None
}

/// Whether `port` is the board the recovery request was about.
///
/// A location-bound request names the descriptor-failure identity
/// (`VID_0000&PID_0002`), which no recovered board enumerates as. Its physical
/// port is then the only identity that survives (FastLED/fbuild#1331).
fn is_recovered_endpoint(
    request: &fbuild_core::usb::UsbRecoveryRequest,
    port: &crate::ports::DetectedPort,
) -> bool {
    use fbuild_core::usb::normalize_physical_location;

    let serialport::SerialPortType::UsbPort(usb) = &port.info.port_type else {
        return false;
    };
    if request.descriptor_failure_at_location {
        let expected = request
            .expected_location_path
            .as_deref()
            .and_then(normalize_physical_location);
        return expected.is_some()
            && port
                .location_paths
                .iter()
                .any(|path| normalize_physical_location(path) == expected);
    }
    match request.expected_serial.as_deref() {
        Some(serial) => usb.serial_number.as_deref() == Some(serial),
        None => (usb.vid, usb.pid) == (request.expected_vid, request.expected_pid),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn usb_port_at(vid: u16, pid: u16, location: &str) -> crate::ports::DetectedPort {
        crate::ports::DetectedPort {
            info: serialport::SerialPortInfo {
                port_name: "COM18".to_string(),
                port_type: serialport::SerialPortType::UsbPort(serialport::UsbPortInfo {
                    vid,
                    pid,
                    serial_number: Some("2DCB876B587EA334".to_string()),
                    manufacturer: None,
                    product: None,
                    interface: None,
                }),
            },
            health: crate::ports::PortHealth::HealthyPresent,
            instance_id: None,
            parent_instance_id: None,
            ancestor_instance_ids: Vec::new(),
            location_paths: vec![location.to_string()],
        }
    }

    fn recovery_request() -> fbuild_core::usb::UsbRecoveryRequest {
        fbuild_core::usb::UsbRecoveryRequest {
            operation_id: "deploy-1331".to_string(),
            instance_id: "USB\\VID_0000&PID_0002\\6&3AF0F9CE&0&14".to_string(),
            expected_class: "USB".to_string(),
            parent_instance_id: Some("USB\\ROOT_HUB30\\5&23F8E3F5&0&0".to_string()),
            expected_vid: 0,
            expected_pid: 2,
            expected_serial: None,
            descriptor_failure_at_location: true,
            expected_location_path: Some("PCIROOT(0)#PCI(1400)#USBROOT(0)#USB(14)".to_string()),
            problem_code: Some(43),
            flash_completed: true,
        }
    }

    /// The recovered board never enumerates as the failure identity the
    /// request names, so its physical port has to identify it (#1331).
    #[test]
    fn a_descriptor_failure_is_reacquired_at_its_physical_port() {
        let request = recovery_request();
        let here = "PCIROOT(0)#PCI(1400)#USBROOT(0)#USB(14)#USBMI(0)";
        let elsewhere = "PCIROOT(0)#PCI(1400)#USBROOT(0)#USB(3)#USBMI(0)";
        assert!(is_recovered_endpoint(
            &request,
            &usb_port_at(0x2E8A, 0xF00F, here)
        ));
        assert!(!is_recovered_endpoint(
            &request,
            &usb_port_at(0x2E8A, 0xF00F, elsewhere)
        ));
        let unlocated = fbuild_core::usb::UsbRecoveryRequest {
            expected_location_path: None,
            ..request
        };
        assert!(!is_recovered_endpoint(
            &unlocated,
            &usb_port_at(0x2E8A, 0xF00F, "not-a-location")
        ));
    }
}
