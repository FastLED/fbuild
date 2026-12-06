//! `--port ser=<USB serial>`: pick a device by its stable USB serial number
//! instead of an enumeration-order node path (FastLED/fbuild#1428).
//!
//! Node paths (`/dev/ttyACM2`, `COM17`) are assigned by enumeration order, so a
//! device that re-enumerates silently moves, and two boards that swap numbers
//! make a hardcoded path flash the wrong one. A serial selector is resolved
//! against the ports visible *right now*, immediately before use, and never
//! falls back to "the node that used to have it".

use crate::ports::{DetectedPort, available_ports};
use fbuild_core::FbuildError;

/// Prefix that marks a `--port` value as a USB serial selector.
pub const SERIAL_SELECTOR_PREFIX: &str = "ser=";

/// The serial in a `ser=<serial>` selector, or `None` for an ordinary port
/// name (which is passed through untouched).
pub fn serial_selector(port: &str) -> Option<&str> {
    let head = port.get(..SERIAL_SELECTOR_PREFIX.len())?;
    head.eq_ignore_ascii_case(SERIAL_SELECTOR_PREFIX)
        .then(|| &port[SERIAL_SELECTOR_PREFIX.len()..])
}

/// Resolve `serial` to exactly one live port name among `ports`.
///
/// Fails when no selectable device carries the serial (naming it, plus the
/// serials that *are* attached) or when several do (listing every node). A
/// port whose health is known-bad (Windows problem/phantom devnodes) is never
/// selectable, matching the other port pickers.
pub fn resolve_serial(serial: &str, ports: &[DetectedPort]) -> fbuild_core::Result<String> {
    let usb_serial = |port: &DetectedPort| match &port.info.port_type {
        serialport::SerialPortType::UsbPort(usb) => usb.serial_number.clone(),
        _ => None,
    };
    let matches: Vec<&DetectedPort> = ports
        .iter()
        .filter(|port| !port.health.is_known_unhealthy())
        .filter(|port| usb_serial(port).is_some_and(|s| s.eq_ignore_ascii_case(serial)))
        .collect();
    match matches.as_slice() {
        [one] => Ok(one.info.port_name.clone()),
        [] => {
            let mut attached: Vec<String> = ports
                .iter()
                // A historical (phantom) record is not an attached device.
                .filter(|port| port.health.is_present() != Some(false))
                .filter_map(|port| {
                    usb_serial(port).map(|s| format!("{} ({})", s, port.info.port_name))
                })
                .collect();
            attached.sort();
            let attached = if attached.is_empty() {
                "none".to_string()
            } else {
                attached.join(", ")
            };
            Err(FbuildError::SerialError(format!(
                "no attached USB serial device has serial '{serial}' (attached USB serials: {attached}); \
                 refusing to fall back to another port"
            )))
        }
        many => {
            let nodes: Vec<&str> = many.iter().map(|p| p.info.port_name.as_str()).collect();
            Err(FbuildError::SerialError(format!(
                "USB serial '{serial}' matches {} ports ({}); pass an explicit port path",
                many.len(),
                nodes.join(", ")
            )))
        }
    }
}

/// Resolve a `--port` argument: a `ser=<serial>` selector becomes the node
/// path of the device carrying that serial (enumerated now); anything else,
/// including `None`, is returned unchanged without touching the port list.
pub fn resolve_port_arg(port: Option<String>) -> fbuild_core::Result<Option<String>> {
    let Some(serial) = port.as_deref().and_then(serial_selector) else {
        return Ok(port);
    };
    // Linux fast path (FastLED/fbuild#2260): the full enumeration asks
    // libudev for every USB device's product/manufacturer string descriptors,
    // and one slowly-answering device stalls it for seconds. Resolving from a
    // metadata-only sysfs walk needs none of them. Only an unambiguous,
    // healthy match short-circuits, so every other outcome — no match,
    // ambiguous, known-unhealthy, no sysfs — falls through to the full
    // enumeration and reports exactly as it did before.
    if let Some(root) = crate::sysfs_usb::live_root() {
        if let Some(resolved) = resolve_serial_via_sysfs(&root, serial) {
            tracing::debug!("port_selector: resolved ser={serial} to {resolved} via sysfs");
            return Ok(Some(resolved));
        }
    }
    let ports = available_ports()
        .map_err(|e| FbuildError::SerialError(format!("failed to enumerate serial ports: {e}")))?;
    resolve_serial(serial, &ports).map(Some)
}

/// Resolve `serial` from a metadata-only sysfs walk over `root`.
///
/// `Some(node)` only for an unambiguous, selectable match; everything else is
/// `None` so the caller keeps the full enumeration path and its diagnostics.
fn resolve_serial_via_sysfs(root: &std::path::Path, serial: &str) -> Option<String> {
    resolve_serial(serial, &crate::ports::serial_selector_candidates(root)).ok()
}

/// Whether `port` is a Unix device node (`/dev/...`) confirmed not to exist.
///
/// Uses [`Path::try_exists`], so an inaccessible parent or a symlink loop is
/// *not* reported as a vanished device; that real error is left for the caller.
///
/// Such a node was assigned by enumeration order and has since disappeared or
/// moved; opening it can only fail. Other names (`COM17`, pty paths that do
/// exist) are not judged here.
pub fn device_node_is_missing(port: &str) -> bool {
    port.starts_with("/dev/") && matches!(std::path::Path::new(port).try_exists(), Ok(false))
}

/// The error for a requested node that no longer exists, in place of the
/// tools' generic "port is busy or doesn't exist" (which reads as a wedged
/// board when nothing is wedged): it names the missing node, lists the USB
/// serial devices attached right now, and points at `ser=` selection
/// (FastLED/fbuild#1428).
pub fn missing_node_message(port: &str, ports: &[DetectedPort]) -> String {
    let mut attached: Vec<String> = ports
        .iter()
        .filter(|p| p.health.is_present() != Some(false))
        .map(|p| match &p.info.port_type {
            serialport::SerialPortType::UsbPort(usb) => match &usb.serial_number {
                Some(serial) => format!("{} (ser={serial})", p.info.port_name),
                None => p.info.port_name.clone(),
            },
            _ => p.info.port_name.clone(),
        })
        .collect();
    attached.sort();
    let attached = if attached.is_empty() {
        "none".to_string()
    } else {
        attached.join(", ")
    };
    format!(
        "serial port {port} no longer exists; the device probably re-enumerated under \
         another name (it is not necessarily wedged). Attached serial ports: {attached}. \
         Select by USB serial with `-p ser=<serial>` to survive renumbering."
    )
}

/// Pick the one serial port a serial-client command should use, from a live
/// enumeration of the ports attached *right now*.
///
/// Shared by `fbuild monitor` and `fbuild debug` so both commands answer the
/// same way (FastLED/fbuild#1144). Two rules are load-bearing:
///
/// * Port *type* is never a filter. A board whose console rides a USB-UART
///   **bridge** (CH340/CP2102/FTDI, `is_cdc == false`) is exactly as
///   debuggable as one with native USB CDC: gdb's `target remote` talks to
///   the node, not to the USB class. `fbuild debug` used to filter to CDC-ACM
///   endpoints and then reported "no serial devices found" on such a board,
///   sending users to hunt a disconnected cable that was connected.
/// * Health *is* a filter. A known-unhealthy endpoint (Windows phantom/problem
///   devnode) is never auto-selected and is refused even when named.
/// * A **USB** endpoint is required for auto-selection. Every Linux host with
///   a southbridge UART enumerates `/dev/ttyS0..3`; counting those made the
///   single-candidate rule unreachable on real desktops (measured on this
///   host: `fbuild debug` answered "multiple serial devices
///   detected (/dev/ttyS2, /dev/ttyS0, /dev/ttyACM0, /dev/ttyS3, /dev/ttyS1,
///   /dev/ttyACM1)"). A board attached over USB is what these commands drive;
///   an explicit `--port` still accepts any node name.
///
/// `purpose` names the command in the messages (`monitor`, `debug`).
pub fn select_attached_port(
    requested: Option<&str>,
    ports: &[DetectedPort],
    purpose: &str,
) -> fbuild_core::Result<String> {
    if let Some(port) = requested {
        if let Some(detected) = ports
            .iter()
            .find(|detected| detected.info.port_name == port)
            .filter(|detected| detected.health.is_known_unhealthy())
        {
            return Err(FbuildError::SerialError(format!(
                "refusing to {purpose} {port}: endpoint health is {}; run `fbuild port scan` for recovery details",
                detected.health.label()
            )));
        }
        return Ok(port.to_string());
    }
    if ports.is_empty() {
        return Err(FbuildError::SerialError(
            "no serial ports detected; specify one with --port".to_string(),
        ));
    }
    let selectable: Vec<&DetectedPort> = ports
        .iter()
        .filter(|port| is_usb_endpoint(port))
        .filter(|port| !port.health.is_known_unhealthy())
        .collect();
    match selectable.as_slice() {
        [one] => Ok(one.info.port_name.clone()),
        [] => {
            let unhealthy: Vec<String> = ports
                .iter()
                .map(|port| {
                    if is_usb_endpoint(port) {
                        format!("{} ({})", port.info.port_name, port.health.label())
                    } else {
                        format!("{} (not a USB endpoint)", port.info.port_name)
                    }
                })
                .collect();
            Err(FbuildError::SerialError(format!(
                "no selectable serial ports detected ({}); run `fbuild port scan` for recovery details",
                unhealthy.join(", ")
            )))
        }
        many => {
            let names: Vec<String> = many.iter().map(|port| describe_port(port)).collect();
            Err(FbuildError::SerialError(format!(
                "multiple serial ports detected ({}); specify one with --port",
                names.join(", ")
            )))
        }
    }
}

/// Whether this endpoint is a USB device (native CDC or a USB-UART bridge).
/// Platform UARTs and Bluetooth serials are not auto-selectable.
fn is_usb_endpoint(port: &DetectedPort) -> bool {
    matches!(port.info.port_type, serialport::SerialPortType::UsbPort(_))
}

/// `node (ser=<usb serial>)` for a port: the `ser=` hint is what makes a
/// multi-board host pickable without guessing which node number a board
/// landed on after re-enumeration.
fn describe_port(port: &DetectedPort) -> String {
    match &port.info.port_type {
        serialport::SerialPortType::UsbPort(usb) => match &usb.serial_number {
            Some(serial) => format!("{} (ser={serial})", port.info.port_name),
            None => port.info.port_name.clone(),
        },
        _ => port.info.port_name.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ports::PortHealth;

    fn usb(name: &str, serial: Option<&str>, health: PortHealth) -> DetectedPort {
        let mut port = DetectedPort::unknown(serialport::SerialPortInfo {
            port_name: name.to_string(),
            port_type: serialport::SerialPortType::UsbPort(serialport::UsbPortInfo {
                vid: 0x303a,
                pid: 0x1001,
                serial_number: serial.map(str::to_string),
                manufacturer: None,
                product: None,
                interface: None,
            }),
        });
        port.health = health;
        port
    }

    #[test]
    fn only_ser_prefixed_values_are_selectors() {
        assert_eq!(serial_selector("ser=ABC123"), Some("ABC123"));
        assert_eq!(
            serial_selector("SER=8C:BF:EA:CF:87:B4"),
            Some("8C:BF:EA:CF:87:B4")
        );
        assert_eq!(serial_selector("/dev/ttyACM2"), None);
        assert_eq!(serial_selector("COM17"), None);
        assert_eq!(serial_selector("se"), None);
    }

    #[test]
    fn resolves_to_the_node_currently_carrying_the_serial() {
        let ports = [
            usb(
                "/dev/ttyACM0",
                Some("2DCB876B587EA334"),
                PortHealth::Unknown,
            ),
            usb(
                "/dev/ttyACM1",
                Some("8C:BF:EA:CF:87:B4"),
                PortHealth::Unknown,
            ),
        ];
        assert_eq!(
            resolve_serial("8c:bf:ea:cf:87:b4", &ports).unwrap(),
            "/dev/ttyACM1"
        );
        // The same board after it re-enumerates as another node.
        let moved = [usb(
            "/dev/ttyACM2",
            Some("8C:BF:EA:CF:87:B4"),
            PortHealth::Unknown,
        )];
        assert_eq!(
            resolve_serial("8C:BF:EA:CF:87:B4", &moved).unwrap(),
            "/dev/ttyACM2"
        );
    }

    #[test]
    fn missing_serial_fails_naming_it_and_the_attached_ones() {
        let ports = [usb("/dev/ttyACM0", Some("AAAA"), PortHealth::Unknown)];
        let err = resolve_serial("BBBB", &ports).unwrap_err().to_string();
        assert!(err.contains("BBBB"), "{err}");
        assert!(err.contains("AAAA (/dev/ttyACM0)"), "{err}");
        assert!(err.contains("refusing to fall back"), "{err}");
    }

    #[test]
    fn attached_list_omits_phantom_records() {
        let phantom = PortHealth::Phantom {
            problem_code: None,
            status: None,
        };
        let ports = [
            usb("COM9", Some("GHOST"), phantom),
            usb("COM3", Some("LIVE"), PortHealth::Unknown),
        ];
        let err = resolve_serial("NOPE", &ports).unwrap_err().to_string();
        assert!(err.contains("LIVE (COM3)"), "{err}");
        assert!(!err.contains("GHOST"), "phantom listed as attached: {err}");
    }

    #[test]
    fn missing_node_message_names_the_node_and_the_serials_to_use_instead() {
        let ports = [usb("/dev/ttyACM1", Some("8C:BF"), PortHealth::Unknown)];
        let msg = missing_node_message("/dev/ttyACM2", &ports);
        assert!(msg.contains("/dev/ttyACM2 no longer exists"), "{msg}");
        assert!(msg.contains("/dev/ttyACM1 (ser=8C:BF)"), "{msg}");
        assert!(msg.contains("-p ser="), "{msg}");
        assert!(
            !msg.contains("busy"),
            "must not repeat the misleading wording: {msg}"
        );
        assert!(missing_node_message("/dev/ttyACM2", &[]).contains("none"));
    }

    #[test]
    fn only_absent_dev_nodes_are_reported_missing() {
        assert!(device_node_is_missing(
            "/dev/ttyACM_definitely_not_here_1428"
        ));
        assert!(
            !device_node_is_missing("COM17"),
            "Windows names are not judged"
        );
    }

    #[test]
    fn ambiguous_serial_fails_listing_every_node() {
        let ports = [
            usb("/dev/ttyACM0", Some("DUP"), PortHealth::Unknown),
            usb("/dev/ttyACM1", Some("DUP"), PortHealth::Unknown),
        ];
        let err = resolve_serial("DUP", &ports).unwrap_err().to_string();
        assert!(
            err.contains("/dev/ttyACM0") && err.contains("/dev/ttyACM1"),
            "{err}"
        );
    }

    #[test]
    fn known_unhealthy_and_non_usb_ports_are_never_selected() {
        let phantom = PortHealth::Phantom {
            problem_code: None,
            status: None,
        };
        let ports = [
            usb("COM9", Some("GHOST"), phantom),
            usb("COM3", None, PortHealth::Unknown),
        ];
        assert!(resolve_serial("GHOST", &ports).is_err());
    }

    #[test]
    fn plain_port_arguments_pass_through_without_enumeration() {
        assert_eq!(resolve_port_arg(None).unwrap(), None);
        assert_eq!(
            resolve_port_arg(Some("/dev/ttyACM2".to_string())).unwrap(),
            Some("/dev/ttyACM2".to_string())
        );
    }
    #[test]
    fn a_bridge_endpoint_is_as_selectable_as_a_cdc_one() {
        // Port *type* is never a filter: gdb/monitor open the node, not the
        // USB class. A CH340-style bridge (0x1a86:0x7523) is the case that
        // used to be reported as "no serial devices found" (#1144).
        let ports = [usb("/dev/ttyUSB0", Some("BRIDGE01"), PortHealth::Unknown)];
        assert_eq!(
            select_attached_port(None, &ports, "debug").unwrap(),
            "/dev/ttyUSB0"
        );
    }

    #[test]
    fn multiple_ports_are_listed_with_their_usb_serials() {
        let ports = [
            usb(
                "/dev/ttyACM1",
                Some("8C:BF:EA:CF:87:B4"),
                PortHealth::Unknown,
            ),
            usb("/dev/ttyUSB0", Some("BRIDGE01"), PortHealth::Unknown),
        ];
        let err = select_attached_port(None, &ports, "debug")
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("/dev/ttyACM1 (ser=8C:BF:EA:CF:87:B4)"),
            "{err}"
        );
        assert!(err.contains("/dev/ttyUSB0 (ser=BRIDGE01)"), "{err}");
        assert!(err.contains("specify one with --port"), "{err}");
    }

    #[test]
    fn explicit_port_is_refused_when_unhealthy_and_names_the_command() {
        let phantom = PortHealth::Phantom {
            problem_code: Some(45),
            status: Some(0),
        };
        let ports = [usb("COM12", None, phantom)];
        let err = select_attached_port(Some("COM12"), &ports, "debug")
            .unwrap_err()
            .to_string();
        assert!(err.contains("refusing to debug COM12"), "{err}");
        assert!(err.contains("endpoint health is"), "{err}");
        // A healthy explicit port passes straight through.
        let healthy = [usb("COM3", None, PortHealth::Unknown)];
        assert_eq!(
            select_attached_port(Some("COM3"), &healthy, "monitor").unwrap(),
            "COM3"
        );
    }

    #[test]
    fn one_healthy_endpoint_is_selected_among_unhealthy_records() {
        let phantom = PortHealth::Phantom {
            problem_code: None,
            status: None,
        };
        let ports = [
            usb("COM9", Some("GHOST"), phantom),
            usb("COM3", Some("LIVE"), PortHealth::Unknown),
        ];
        assert_eq!(
            select_attached_port(None, &ports, "monitor").unwrap(),
            "COM3"
        );
    }

    fn uart(name: &str) -> DetectedPort {
        DetectedPort::unknown(serialport::SerialPortInfo {
            port_name: name.to_string(),
            port_type: serialport::SerialPortType::Unknown,
        })
    }

    #[test]
    fn motherboard_uarts_never_make_the_selection_ambiguous() {
        // Every Linux host with a southbridge UART enumerates /dev/ttyS0..3.
        // Measured 2026-12-01 on the steward host: they were counted as
        // candidates and made auto-selection impossible with one board
        // attached.
        let ports = [
            uart("/dev/ttyS0"),
            uart("/dev/ttyS1"),
            uart("/dev/ttyS2"),
            uart("/dev/ttyS3"),
            usb(
                "/dev/ttyACM1",
                Some("8C:BF:EA:CF:87:B4"),
                PortHealth::Unknown,
            ),
        ];
        assert_eq!(
            select_attached_port(None, &ports, "debug").unwrap(),
            "/dev/ttyACM1"
        );
    }

    #[test]
    fn only_non_usb_ports_says_so() {
        let ports = [uart("/dev/ttyS0"), uart("/dev/ttyS1")];
        let err = select_attached_port(None, &ports, "monitor")
            .unwrap_err()
            .to_string();
        assert!(err.contains("/dev/ttyS0 (not a USB endpoint)"), "{err}");
        assert!(err.contains("no selectable serial ports"), "{err}");
    }

    #[test]
    fn empty_enumeration_names_the_override() {
        let err = select_attached_port(None, &[], "debug")
            .unwrap_err()
            .to_string();
        assert!(err.contains("no serial ports detected"), "{err}");
        assert!(err.contains("--port"), "{err}");
    }

    // ---- #2260: sysfs fast path -----------------------------------------

    fn write_attr(path: &std::path::Path, value: &str) {
        std::fs::write(path, value).expect("write fixture attribute");
    }

    /// `name` = a `/sys/bus/usb/devices`-style directory such as `1-1.2`.
    fn sysfs_tty_device(root: &std::path::Path, name: &str, serial: &str, tty: &str) {
        let device = root.join(name);
        std::fs::create_dir_all(&device).expect("mkdir device");
        write_attr(&device.join("idVendor"), "303a");
        write_attr(&device.join("idProduct"), "1001");
        write_attr(&device.join("serial"), serial);
        write_attr(&device.join("bConfigurationValue"), "1");
        write_attr(&device.join("authorized"), "1");
        // Real sysfs names this `<device>:1.0`; colons are illegal on Windows
        // and the walker finds interfaces by `bInterfaceClass`, not by name.
        let iface = device.join("iface-1.0");
        std::fs::create_dir_all(iface.join("driver")).expect("mkdir driver");
        std::fs::create_dir_all(iface.join("tty").join(tty)).expect("mkdir tty");
        write_attr(&iface.join("bInterfaceClass"), "02");
    }

    #[test]
    fn sysfs_fast_path_resolves_a_serial_to_its_tty_node() {
        let root = tempfile::TempDir::new().expect("tempdir");
        sysfs_tty_device(root.path(), "1-1.2", "8C:BF:EA:CF:87:B4", "ttyACM1");

        // No `product`/`manufacturer` attribute exists in this fixture.
        assert_eq!(
            resolve_serial_via_sysfs(root.path(), "8c:bf:ea:cf:87:b4").as_deref(),
            Some("/dev/ttyACM1")
        );
        // Anything unresolved falls through to the full enumeration.
        assert_eq!(resolve_serial_via_sysfs(root.path(), "nope"), None);
        let empty = tempfile::TempDir::new().expect("tempdir");
        assert_eq!(
            resolve_serial_via_sysfs(empty.path(), "8C:BF:EA:CF:87:B4"),
            None
        );
    }

    #[test]
    fn sysfs_fast_path_declines_an_ambiguous_or_unhealthy_endpoint() {
        let duplicate = tempfile::TempDir::new().expect("tempdir");
        sysfs_tty_device(duplicate.path(), "1-1.2", "DUP", "ttyACM1");
        sysfs_tty_device(duplicate.path(), "1-1.3", "DUP", "ttyACM2");
        assert_eq!(resolve_serial_via_sysfs(duplicate.path(), "DUP"), None);

        let unhealthy = tempfile::TempDir::new().expect("tempdir");
        sysfs_tty_device(unhealthy.path(), "1-1.2", "SN-1", "ttyACM1");
        write_attr(&unhealthy.path().join("1-1.2").join("authorized"), "0");
        assert_eq!(resolve_serial_via_sysfs(unhealthy.path(), "SN-1"), None);
    }
}
