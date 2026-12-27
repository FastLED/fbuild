//! Blessed cross-platform serial-port enumeration for fbuild.
//!
//! Enumeration mechanics live behind
//! [`fbuild_core::platform::device::available_serial_ports`] — on Windows that
//! is a SetupAPI fork which (unlike upstream `serialport`) lists serial ports
//! whose PnP devnode reports a **non-OK problem status** (`CM_PROB_*`,
//! phantom, composite `MI_00` interfaces); elsewhere it delegates straight to
//! [`serialport::available_ports`]. This module keeps only the caller-facing
//! policy layer: flattening host observations into [`PortHealth`], and the
//! Linux sysfs health enrichment.
//!
//! ## Why fbuild forks the Windows enumeration
//!
//! `serialport` 4.9's `available_ports()` skips any devnode where
//! `CM_Get_DevNode_Status` reports a problem code other than `0`
//! (`windows/enumerate.rs`: `if port_device.problem() != Some(0) { continue }`).
//! PJRC/Teensy (VID `16C0`) serial functions enumerate on Windows as
//! composite `MI_00` interfaces that commonly report `Status = Unknown`, so
//! upstream drops **every** Teensy COM port — a physically-attached Teensy is
//! invisible to `fbuild port scan` and to the deploy port-discovery snapshot.
//! FastLED/fbuild#962. The fork lives at
//! `crates/fbuild-core/src/platform/windows/device.rs` (MIT/Apache-2.0,
//! upstream serialport) with the single behavioural change of **not filtering
//! on the problem code**, plus population of the composite-interface index
//! (`MI_xx`) so callers can disambiguate a Teensy's Serial vs Serial+MIDI
//! functions.

use fbuild_core::path::NormalizedPath;
use fbuild_core::platform::device::{DevNodeObservation, SerialPortFacts, SerialPortTypeFacts};
use std::path::Path;

// The neutral fact records keep their historical caller-facing paths
// (`fbuild_serial::ports::UsbProblemDevice` etc.) — fbuild-deploy and the
// CLI construct them through this module.
pub use fbuild_core::platform::device::is_picotool_reset_compatible_id;
pub use fbuild_core::platform::device::{UsbProblemDevice, UsbResetInterface};

/// Current host health for an enumerated serial endpoint.
///
/// Windows distinguishes a devnode that is present and healthy from a
/// present-but-problematic devnode and a historical phantom record.  Those are
/// facts about the endpoint, not selection policy: callers may keep an
/// unhealthy record for diagnostics while rejecting it for deployment.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PortHealth {
    /// The devnode is in the live tree and Config Manager reports no problem.
    HealthyPresent,
    /// The devnode is present but Config Manager returned a non-zero problem.
    PresentProblem {
        problem_code: u32,
        status: Option<u32>,
    },
    /// The devnode is retained by Windows history but is not in the live tree.
    Phantom {
        problem_code: Option<u32>,
        status: Option<u32>,
    },
    /// The host cannot provide equivalent health data (normal off Windows).
    Unknown,
}

impl PortHealth {
    /// True only for states that positively prove the endpoint is unhealthy.
    pub fn is_known_unhealthy(&self) -> bool {
        matches!(self, Self::PresentProblem { .. } | Self::Phantom { .. })
    }

    /// Stable lowercase label for diagnostics and machine-readable callers.
    pub fn label(&self) -> &'static str {
        match self {
            Self::HealthyPresent => "healthy",
            Self::PresentProblem { .. } => "present-problem",
            Self::Phantom { .. } => "phantom",
            Self::Unknown => "unknown",
        }
    }

    /// Whether the endpoint is in the live device tree.
    ///
    /// `Some(false)` is the case worth spelling out: a `Phantom` record is
    /// hardware that is **not attached**, not hardware that is broken. Those
    /// need opposite responses — "plug it in" versus "recover it" — and
    /// conflating them cost a full investigation in FastLED/FastLED#3864.
    /// `None` means the host cannot say (normal off Windows).
    pub fn is_present(&self) -> Option<bool> {
        match self {
            Self::HealthyPresent | Self::PresentProblem { .. } => Some(true),
            Self::Phantom { .. } => Some(false),
            Self::Unknown => None,
        }
    }

    /// Config Manager problem code when the operating system supplied one.
    pub fn problem_code(&self) -> Option<u32> {
        match self {
            Self::PresentProblem { problem_code, .. } => Some(*problem_code),
            Self::Phantom { problem_code, .. } => *problem_code,
            Self::HealthyPresent | Self::Unknown => None,
        }
    }
}

/// A serial endpoint plus the host facts needed to decide whether it is safe
/// to select.  [`Self::info`] retains the upstream `serialport` shape for
/// callers that only need USB identity or a port name.
#[derive(Clone, Debug)]
pub struct DetectedPort {
    pub info: serialport::SerialPortInfo,
    pub health: PortHealth,
    /// Canonical Plug and Play device instance ID when the host exposes one.
    pub instance_id: Option<String>,
    /// Immediate parent device instance ID when the host exposes one.
    pub parent_instance_id: Option<String>,
    /// Full USB ancestor chain, nearest first, when the host exposes one.
    ///
    /// The immediate parent of a composite device is the device itself, not a
    /// hub — anything reasoning about hub-level policy (power management,
    /// topology) needs the whole chain, not just one hop.
    pub ancestor_instance_ids: Vec<String>,
    /// Windows physical USB location paths. Empty when unavailable. These are
    /// identity history only and never make a phantom endpoint selectable.
    pub location_paths: Vec<String>,
}

impl DetectedPort {
    pub fn unknown(info: serialport::SerialPortInfo) -> Self {
        Self {
            info,
            health: PortHealth::Unknown,
            instance_id: None,
            parent_instance_id: None,
            ancestor_instance_ids: Vec::new(),
            location_paths: Vec::new(),
        }
    }

    /// A synthetic **USB** endpoint, for tests and fixtures.
    ///
    /// A `serialport::*` reference outside `crates/fbuild-serial/` is denied by
    /// the `ban_direct_serialport` dylint (test code included), so a downstream
    /// crate cannot build a `DetectedPort` to test port selection with. This is
    /// the sanctioned fixture constructor; it never opens a handle. Not for
    /// production code — real endpoints come from `available_ports()`.
    #[doc(hidden)]
    pub fn synthetic_usb(port_name: &str, vid: u16, pid: u16, serial: Option<&str>) -> Self {
        Self::unknown(serialport::SerialPortInfo {
            port_name: port_name.to_string(),
            port_type: serialport::SerialPortType::UsbPort(serialport::UsbPortInfo {
                vid,
                pid,
                serial_number: serial.map(str::to_string),
                manufacturer: None,
                product: None,
                interface: None,
            }),
        })
    }

    /// A synthetic **non-USB** endpoint (a host UART or a pty), for tests.
    /// See [`Self::synthetic_usb`] for why this lives here.
    #[doc(hidden)]
    pub fn synthetic_non_usb(port_name: &str) -> Self {
        Self::unknown(serialport::SerialPortInfo {
            port_name: port_name.to_string(),
            port_type: serialport::SerialPortType::Unknown,
        })
    }
}

fn classify_port_health(observation: DevNodeObservation) -> PortHealth {
    match observation {
        DevNodeObservation::Present {
            status: _,
            problem_code: 0,
        } => PortHealth::HealthyPresent,
        DevNodeObservation::Present {
            status,
            problem_code,
        } => PortHealth::PresentProblem {
            problem_code,
            status: Some(status),
        },
        DevNodeObservation::Phantom => PortHealth::Phantom {
            problem_code: None,
            status: None,
        },
        DevNodeObservation::Unknown => PortHealth::Unknown,
    }
}

fn health_for_endpoint(observation: DevNodeObservation, is_usb: bool) -> PortHealth {
    if is_usb {
        classify_port_health(observation)
    } else {
        // A PnP status for a UART, Bluetooth, or other non-USB endpoint is
        // not equivalent to the USB health contract consumers use for deploy
        // selection. Preserve the cross-platform `Unknown` behavior instead.
        PortHealth::Unknown
    }
}

/// Map neutral host facts back onto the upstream `serialport` shape that
/// [`DetectedPort`] exposes to callers.
fn port_info_from_facts(facts: &SerialPortFacts) -> serialport::SerialPortInfo {
    let port_type = match &facts.port_type {
        SerialPortTypeFacts::Usb(usb) => {
            serialport::SerialPortType::UsbPort(serialport::UsbPortInfo {
                vid: usb.vid,
                pid: usb.pid,
                serial_number: usb.serial_number.clone(),
                manufacturer: usb.manufacturer.clone(),
                product: usb.product.clone(),
                interface: usb.interface,
            })
        }
        // PCI/Bluetooth endpoints carry no facts on any host today.
        SerialPortTypeFacts::Unknown => serialport::SerialPortType::Unknown,
    };
    serialport::SerialPortInfo {
        port_name: facts.port_name.clone(),
        port_type,
    }
}

/// Enumerate every serial port currently visible to the OS.
///
/// Unlike [`serialport::available_ports`], on Windows this includes ports
/// whose devnode status is not "OK" (the Teensy / composite-device case) and
/// preserves that health in the returned record. On Linux, ports backed by a
/// USB tty are additionally enriched with [`PortHealth`] from `sysfs` when
/// `sysfs` gives a concrete healthy/problem signal (see
/// [`crate::sysfs_usb`]); anything ambiguous is left at the default
/// `PortHealth::Unknown`, matching current (pre-#1091) behavior. macOS is
/// unchanged (`Unknown`) — see the module doc comment on `sysfs_usb` for why.
pub fn available_ports() -> serialport::Result<Vec<DetectedPort>> {
    // `serialport::Error: From<std::io::Error>` carries the OS error through.
    let facts = fbuild_core::platform::device::available_serial_ports()?;
    let ports: Vec<DetectedPort> = facts
        .iter()
        .map(|facts| {
            let is_usb = matches!(facts.port_type, SerialPortTypeFacts::Usb(_));
            DetectedPort {
                info: port_info_from_facts(facts),
                health: health_for_endpoint(facts.observation, is_usb),
                instance_id: facts.instance_id.clone(),
                parent_instance_id: facts.parent_instance_id.clone(),
                ancestor_instance_ids: facts.ancestor_instance_ids.clone(),
                location_paths: facts.location_paths.clone(),
            }
        })
        .collect();
    // Sysfs health enrichment self-noops where the host has no live sysfs
    // USB tree (Windows, macOS): every record keeps its enumeration-time
    // health, so one unconditional call serves every host.
    let mut ports = ports;
    enrich_with_sysfs_health(&mut ports);
    Ok(ports)
}

/// Overwrite `PortHealth::Unknown` entries with a concrete sysfs-derived
/// signal, for ports whose name is a `/dev/ttyXXX` device. No-op wherever
/// the host has no live sysfs USB tree; otherwise, ports that sysfs has no
/// opinion about (non-USB ttys, ambiguous state) are left untouched.
fn enrich_with_sysfs_health(ports: &mut [DetectedPort]) {
    let Some(root) = crate::sysfs_usb::live_root() else {
        return;
    };
    enrich_with_sysfs_health_from_root(&root, ports);
}

/// [`enrich_with_sysfs_health`] against an explicit sysfs root, so a fixture
/// tree can pin the wiring (which tree walk feeds `PortHealth`) without a
/// live Linux USB bus.
fn enrich_with_sysfs_health_from_root(root: &NormalizedPath, ports: &mut [DetectedPort]) {
    // One walk for every port, and only over devices that can own a tty.
    // Re-scanning the tree per port turned this into one full
    // string-descriptor read per device *per port*, and any device that
    // answers slowly stalls each of those reads for ~1.8-2.8 s
    // (FastLED/fbuild#2260). The tty-bearing walk skips the string
    // descriptors of hubs and other non-serial functions alike: a device with
    // no tty cannot change a tty's health.
    let devices = crate::sysfs_usb::tty_devices_from_root(root);
    for port in ports.iter_mut() {
        let Some(tty_name) = port.info.port_name.strip_prefix("/dev/") else {
            continue;
        };
        let health = crate::sysfs_usb::health_for_tty(&devices, tty_name);
        if health != PortHealth::Unknown {
            port.health = health;
        }
    }
}

/// The USB serial ttys a `-p ser=<serial>` selector can resolve, from a
/// metadata-only sysfs walk over `root` (FastLED/fbuild#2260).
///
/// [`available_ports`] asks `serialport`, which on Linux walks through
/// libudev and fetches the `product`/`manufacturer` string descriptors of
/// every USB device in the tree — one control transfer each, hubs and
/// non-serial functions included. One device that answers slowly stalls the
/// whole call by the kernel's transfer timeout (measured 1.78 s and 2.75 s,
/// intermittently, on this host), which is the ~2.5 s band `-p ser=` showed
/// while an explicit `-p /dev/ttyACMn` (no enumeration at all) stayed fast.
/// Resolving a serial number needs none of those strings, so the selector
/// resolves against this list instead.
pub fn serial_selector_candidates(root: &Path) -> Vec<DetectedPort> {
    crate::sysfs_usb::serial_ttys_from_root(root)
        .into_iter()
        .map(|facts| DetectedPort {
            info: serialport::SerialPortInfo {
                port_name: format!("/dev/{}", facts.tty),
                port_type: serialport::SerialPortType::UsbPort(serialport::UsbPortInfo {
                    vid: facts.vendor_id.unwrap_or(0),
                    pid: facts.product_id.unwrap_or(0),
                    serial_number: facts.usb_serial,
                    manufacturer: None,
                    product: None,
                    interface: None,
                }),
            },
            health: facts.health,
            instance_id: None,
            parent_instance_id: None,
            ancestor_instance_ids: Vec::new(),
            location_paths: Vec::new(),
        })
        .collect()
}

/// Best-effort enumeration of healthy Pico SDK application reset interfaces.
///
/// Windows exposes the function as the standard Raspberry Pi reset-interface
/// compatible ID. Other hosts currently return an empty list; their normal
/// libusb/picotool path remains unchanged.
pub fn present_usb_reset_interfaces() -> Vec<UsbResetInterface> {
    fbuild_core::platform::device::present_usb_reset_interfaces()
}

/// Ask one exact Pico SDK WinUSB reset interface to enter BOOTSEL mode.
///
/// The interface must come from [`present_usb_reset_interfaces`], which binds
/// the live device path to its USB serial and VID/PID before this request is
/// issued. The board may disconnect before Windows reports completion; that
/// is the normal successful shape of the no-data control transfer, so the
/// deployer confirms success by waiting for the target BOOTSEL transport.
pub fn reset_usb_interface_to_bootsel(interface: &UsbResetInterface) -> std::io::Result<()> {
    fbuild_core::platform::device::reset_usb_interface_to_bootsel(interface)
}

/// Best-effort enumeration of present USB devnodes with a non-zero Windows
/// problem code.  This is empty on non-Windows hosts and never makes a port
/// scan fail merely because host diagnostics are unavailable.
///
/// Linux has an equivalent diagnostic (`sysfs`-derived, not Windows PnP
/// problem codes), but the `UsbProblemDevice` shape doesn't fit it honestly
/// (no PnP instance id, no Windows setup class) — see
/// [`present_usb_problem_devices_linux`] instead. macOS has no equivalent
/// implemented yet (IOKit work is out of scope without a macOS host).
pub fn present_usb_problem_devices() -> Vec<UsbProblemDevice> {
    fbuild_core::platform::device::present_usb_problem_devices()
}

/// Linux sibling of [`present_usb_problem_devices`]: `sysfs`-derived USB
/// devices with a concrete, observed fault (unauthorized, unconfigured, or a
/// CDC interface with no bound driver). Empty on hosts without a live sysfs
/// USB tree (Windows, macOS). Diagnostics only — never used to drive
/// `PortHealth` selection directly (that happens per-tty via
/// [`available_ports`]'s sysfs enrichment).
pub fn present_usb_problem_devices_linux() -> Vec<crate::sysfs_usb::LinuxUsbProblemDevice> {
    match crate::sysfs_usb::live_root() {
        Some(root) => crate::sysfs_usb::linux_usb_problem_devices_from_root(&root),
        None => Vec::new(),
    }
}

/// Whether the OS-listed port `listed` is the one the user named `requested`.
///
/// The OS enumerates device nodes (`/dev/ttyACM0`, `COM17`), while a user may
/// name the same port by a stable alias such as `/dev/serial/by-id/...`. On
/// Linux that alias is a short symlink chain to the device node, so a plain
/// string compare treats a live port as unknown — which silently skipped the
/// ESP32-S2/S3 TinyUSB bootloader touch, the Teensy PJRC classification, the
/// RP2040 topology line and the LPC-Link2 firmware warning
/// (FastLED/fbuild#2644; the ESP32 native transport was the first instance,
/// FastLED/fbuild#2642).
///
/// Windows also has to reconcile the `COM10` the OS lists with the
/// `\\.\COM10` spelling a user may type, which is why the compare is
/// case-insensitive there and exact here: a POSIX path is case-sensitive, and
/// an alias resolves to the very node the OS lists.
///
/// Callers keep `requested` in their user-facing messages — this answers
/// "same port?" only, never "what should I call it?".
#[must_use]
pub fn port_name_matches(listed: &str, requested: &str) -> bool {
    if fbuild_core::platform::host::is_windows() {
        return dos_device_name(listed) == dos_device_name(requested);
    }
    listed == requested || resolved_device_node(listed) == resolved_device_node(requested)
}

/// A Windows port name with the `\\\\.\\` CreateFile prefix and `COM` casing folded
/// away, so the enumerated `COM10` and the typed `\\\\.\\com10` compare equal.
fn dos_device_name(name: &str) -> String {
    name.trim_start_matches(r"\\.\").to_ascii_lowercase()
}

/// The device node a port name resolves to.
///
/// A udev alias is one relative link (`../../ttyACM0`); chains are rare, so
/// the hop cap only has to make a symlink loop harmless. Anything unreadable
/// (a plain node, an unplugged device, Windows) resolves to the name itself,
/// which leaves [`port_name_matches`] with its literal compare.
fn resolved_device_node(name: &str) -> NormalizedPath {
    const MAX_HOPS: usize = 8;
    let mut node = NormalizedPath::new(name);
    for _ in 0..MAX_HOPS {
        let Ok(target) = std::fs::read_link(node.as_path()) else {
            break;
        };
        let joined = match node.as_path().parent() {
            Some(dir) => dir.join(target),
            None => target,
        };
        // `NormalizedPath::new` folds the `..` hops the link adds, so the alias
        // and the node it names land on one representation.
        let next = NormalizedPath::new(joined);
        if next == node {
            break;
        }
        node = next;
    }
    node
}

#[cfg(test)]
mod health_tests {
    use super::*;

    /// A phantom record is hardware that is **not attached**, not hardware
    /// that is faulty. Those need opposite responses, and conflating them
    /// cost a full investigation in FastLED/FastLED#3864.
    #[test]
    fn presence_separates_absent_hardware_from_faulty_hardware() {
        assert_eq!(PortHealth::HealthyPresent.is_present(), Some(true));
        // Present but faulty: still attached — recovery is meaningful here.
        assert_eq!(
            PortHealth::PresentProblem {
                problem_code: 43,
                status: None,
            }
            .is_present(),
            Some(true)
        );
        // Phantom: NOT attached — the remedy is "plug it in", never "recover it".
        assert_eq!(
            PortHealth::Phantom {
                problem_code: None,
                status: None,
            }
            .is_present(),
            Some(false)
        );
        // Off Windows the host cannot say; must not be reported as absent.
        assert_eq!(PortHealth::Unknown.is_present(), None);
    }

    /// `is_known_unhealthy` lumps phantom in with present-problem for deploy
    /// selection, which is correct for *selection* but must not be read as a
    /// presence signal. Pin that the two questions stay distinct.
    #[test]
    fn presence_is_not_the_same_question_as_selectability() {
        let phantom = PortHealth::Phantom {
            problem_code: None,
            status: None,
        };
        let faulty = PortHealth::PresentProblem {
            problem_code: 43,
            status: None,
        };
        assert!(phantom.is_known_unhealthy() && faulty.is_known_unhealthy());
        assert_ne!(phantom.is_present(), faulty.is_present());
    }

    #[test]
    fn classifies_healthy_problem_phantom_and_unknown_endpoints() {
        assert_eq!(
            classify_port_health(DevNodeObservation::Present {
                status: 0,
                problem_code: 0,
            }),
            PortHealth::HealthyPresent
        );
        assert_eq!(
            classify_port_health(DevNodeObservation::Present {
                status: 0x1234,
                problem_code: 31,
            }),
            PortHealth::PresentProblem {
                problem_code: 31,
                status: Some(0x1234),
            }
        );
        assert_eq!(
            classify_port_health(DevNodeObservation::Phantom),
            PortHealth::Phantom {
                problem_code: None,
                status: None,
            }
        );
        assert_eq!(
            classify_port_health(DevNodeObservation::Unknown),
            PortHealth::Unknown
        );
        assert_eq!(
            health_for_endpoint(
                DevNodeObservation::Present {
                    status: 0,
                    problem_code: 31,
                },
                false,
            ),
            PortHealth::Unknown
        );
    }

    #[test]
    fn only_problem_and_phantom_states_are_known_unhealthy() {
        assert!(!PortHealth::HealthyPresent.is_known_unhealthy());
        assert!(!PortHealth::Unknown.is_known_unhealthy());
        assert!(
            PortHealth::PresentProblem {
                problem_code: 43,
                status: Some(0),
            }
            .is_known_unhealthy()
        );
        assert!(
            PortHealth::Phantom {
                problem_code: None,
                status: None,
            }
            .is_known_unhealthy()
        );
    }

    #[test]
    fn recognizes_only_the_pico_sdk_reset_interface_protocol() {
        use fbuild_core::platform::device::is_picotool_reset_compatible_id;
        assert!(is_picotool_reset_compatible_id(
            "usb\\class_FF&subclass_00&prot_01"
        ));
        assert!(!is_picotool_reset_compatible_id(
            "USB\\Class_02&SubClass_02&Prot_01"
        ));
        assert!(!is_picotool_reset_compatible_id(
            "USB\\Class_ff&SubClass_00"
        ));
    }

    /// The enrichment walk must answer from the tty-bearing devices only: a
    /// ttyless hub's string descriptors are never needed, and reading them is
    /// what stalls a port scan for seconds (FastLED/fbuild#2260).
    #[test]
    fn sysfs_enrichment_converts_a_unknown_tty_to_the_fixture_trees_health() {
        let root = tempfile::TempDir::new().expect("tempdir");
        let root_path = NormalizedPath::from(root.path().to_path_buf());
        // Healthy CDC device with a bound driver and a tty.
        let device = root.path().join("1-1.2");
        std::fs::create_dir_all(&device).expect("mkdir device");
        std::fs::write(device.join("idVendor"), "303a").expect("attr");
        std::fs::write(device.join("idProduct"), "1001").expect("attr");
        std::fs::write(device.join("busnum"), "1").expect("attr");
        std::fs::write(device.join("devnum"), "5").expect("attr");
        std::fs::write(device.join("bConfigurationValue"), "1").expect("attr");
        std::fs::write(device.join("authorized"), "1").expect("attr");
        std::fs::write(device.join("serial"), "SN-1").expect("attr");
        let iface = device.join("iface-1.0");
        std::fs::create_dir_all(iface.join("driver")).expect("mkdir driver");
        std::fs::create_dir_all(iface.join("tty").join("ttyACM1")).expect("mkdir tty");
        std::fs::write(iface.join("bInterfaceClass"), "02").expect("attr");
        // A ttyless hub carrying a product string nobody needs to read.
        let hub = root.path().join("1-1.3");
        std::fs::create_dir_all(&hub).expect("mkdir hub");
        std::fs::write(hub.join("idVendor"), "05e3").expect("attr");
        std::fs::write(hub.join("idProduct"), "0610").expect("attr");
        std::fs::write(hub.join("bConfigurationValue"), "1").expect("attr");
        std::fs::write(hub.join("authorized"), "1").expect("attr");
        std::fs::write(hub.join("product"), "USB2.0 Hub").expect("attr");

        let mut ports = vec![
            DetectedPort::synthetic_usb("/dev/ttyACM1", 0x303a, 0x1001, Some("SN-1")),
            DetectedPort::synthetic_usb("/dev/ttyACM7", 0x303a, 0x1001, Some("SN-7")),
        ];
        enrich_with_sysfs_health_from_root(&root_path, &mut ports);

        assert_eq!(ports[0].health, PortHealth::HealthyPresent);
        // A tty sysfs has no device for stays Unknown, never invented.
        assert_eq!(ports[1].health, PortHealth::Unknown);
    }
}

#[cfg(test)]
mod name_match_tests {
    use super::*;

    /// The Windows spelling rules are pure string logic, so they are pinned on
    /// every host, not only where the platform branch runs.
    #[test]
    fn windows_port_names_fold_the_dos_prefix_and_case() {
        let same = |a: &str, b: &str| dos_device_name(a) == dos_device_name(b);
        assert!(same("COM10", "COM10"));
        assert!(same("COM10", "com10"));
        assert!(same(r"\\.\COM10", "COM10"));
        assert!(same("COM10", r"\\.\COM10"));
        assert!(same(r"\\.\COM10", r"\\.\com10"));
        assert!(!same("COM10", "COM11"));
        // POSIX paths pass through untouched.
        assert!(same("/dev/ttyUSB0", "/dev/ttyUSB0"));
    }

    #[test]
    fn a_listed_node_matches_the_name_the_user_gave_it() {
        assert!(port_name_matches("/dev/ttyACM0", "/dev/ttyACM0"));
        assert!(!port_name_matches("/dev/ttyACM0", "/dev/ttyACM1"));
    }

    /// `/dev/serial/by-id/...` is a symlink chain to the device node the OS
    /// lists. Every deploy path that compares names has to recognise it, or a
    /// live board reads as absent (FastLED/fbuild#2644).
    #[test]
    fn an_alias_matches_the_node_it_resolves_to() {
        if fbuild_core::platform::host::is_windows() {
            return; // no such aliases, and creating a symlink needs extra rights
        }
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let by_id = root.join("serial/by-id");
        std::fs::create_dir_all(&by_id).unwrap();
        let node = root.join("ttyACM0");
        std::fs::write(&node, "").unwrap();
        let alias = by_id.join("usb-Espressif_USB_JTAG-if00");
        fbuild_core::platform::fs::symlink_file(std::path::Path::new("../../ttyACM0"), &alias)
            .unwrap();
        // One link can name another, so resolution cannot stop at hop one.
        let chained = by_id.join("usb-Espressif_USB_JTAG-if00-usb-0:1.2:1.0");
        fbuild_core::platform::fs::symlink_file(
            std::path::Path::new("usb-Espressif_USB_JTAG-if00"),
            &chained,
        )
        .unwrap();
        // A link that names itself must not spin.
        let looped = by_id.join("loop");
        fbuild_core::platform::fs::symlink_file(std::path::Path::new("loop"), &looped).unwrap();

        let shown = |path: &std::path::Path| path.to_string_lossy().to_string();
        assert!(port_name_matches(&shown(&node), &shown(&alias)));
        assert!(port_name_matches(&shown(&alias), &shown(&node)));
        assert!(port_name_matches(&shown(&node), &shown(&chained)));
        // A name that resolves nowhere is still compared literally.
        assert!(!port_name_matches(
            &shown(&node),
            &shown(&by_id.join("missing"))
        ));
        assert!(!port_name_matches(&shown(&node), &shown(&looped)));
    }
}
