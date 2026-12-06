//! Platform-neutral Linux `sysfs` USB topology/health parsing.
//!
//! `/sys/bus/usb/devices` exposes USB devices as a flat directory of
//! symlinks whose *names* encode bus topology (`"1-1"` is a device on root
//! port 1 of bus 1; `"1-1.4"` is a device on port 4 of the hub at
//! `"1-1"`). Each device directory nests its USB interfaces as real
//! subdirectories (Linux additionally names those `"<device>:<cfg>.<iface>"`
//! and colon-symlinks them at the top level too, but this module never
//! parses that name — see `scan_device_interfaces` for why; it is private, so
//! this is deliberately not an intra-doc link). This module
//! walks that shape and turns it into the same kind of facts Windows gets
//! from SetupAPI/CfgMgr32 (see the facade's Windows implementation,
//! `fbuild_core::platform::windows::device`) — but it never touches a live
//! filesystem itself. Every parsing function takes a `root: &Path`, so the
//! whole module is exercised with fixture trees built under a
//! `tempfile::TempDir` on any host OS, including this Windows dev box
//! (directory names containing `:` are not legal on Windows, which is
//! exactly why interface directories are identified structurally instead
//! of by name).
//!
//! The one host boundary is `live_root`, which asks
//! [`fbuild_core::platform::device::live_sysfs_usb_root`] whether this OS has
//! a live sysfs USB topology at all — everything else here is pure parsing
//! and runs (and is tested) everywhere.
//!
//! ## Design choices (FastLED/fbuild#1091)
//!
//! - **#1149 invariant preserved**: a device/tty is only ever classified as
//!   healthy or a problem when sysfs gives a *concrete* signal. Anything
//!   ambiguous (missing attribute files, a tty we can't map back to a
//!   device, a malformed directory) stays [`crate::ports::PortHealth::Unknown`]
//!   — never fabricated.
//! - **No fake Windows problem codes.** `PortHealth::PresentProblem`'s
//!   `problem_code` is a bare `u32` with no cross-platform meaning, so this
//!   module defines its own small, documented, Linux-only convention (the
//!   `LINUX_PROBLEM_*` constants below) rather than inventing a `CM_PROB_*`
//!   value that never came from Config Manager. `status` is always `None`
//!   on Linux — that field is a raw Windows `CM_Get_DevNode_Status` word.
//! - **`UsbProblemDevice` is not reused for Linux diagnostics.** Its shape
//!   (`device_class` = a Windows setup class, `instance_id` = a PnP
//!   instance path) doesn't have an honest Linux equivalent. Rather than
//!   stuff sysfs facts into Windows-shaped fields, Linux gets its own
//!   [`LinuxUsbProblemDevice`] summary type, consumed only for diagnostics
//!   (`fbuild port scan` / future CLI surfacing), not for the
//!   `PortHealth` selection path. `ports::present_usb_problem_devices()`
//!   stays an empty `Vec` on Linux for that reason; see
//!   [`crate::ports::present_usb_problem_devices_linux`] for the sibling.
//!
//! ## macOS
//!
//! macOS exposes none of this via sysfs — the IOKit equivalent
//! (`IORegistryEntry` walking `IOUSBHostDevice`/`IOUSBHostInterface`) is a
//! distinct implementation that needs a Mac host to write and validate
//! against. Out of scope here; macOS stays `PortHealth::Unknown` /
//! `present_usb_problem_devices() == []`, which is the correct
//! never-fabricate behavior in the meantime (FastLED/fbuild#1091).

use fbuild_core::path::NormalizedPath;
use std::collections::HashMap;
use std::fs;
use std::path::Path;

use crate::ports::PortHealth;

/// Default live sysfs USB topology root on Linux.
pub const DEFAULT_SYSFS_USB_ROOT: &str = "/sys/bus/usb/devices";

/// Device `authorized` attribute reads `0`: the kernel refused to
/// authorize/power the device (`usbcore.authorized_default=0`,
/// `deauthorize` via `usbguard`, etc). This is a concrete, unambiguous
/// fault signal.
pub const LINUX_PROBLEM_UNAUTHORIZED: u32 = 1;
/// Device `bConfigurationValue` reads `0`: the device is present but has no
/// active USB configuration (enumeration stalled before `SET_CONFIGURATION`
/// completed).
pub const LINUX_PROBLEM_UNCONFIGURED: u32 = 2;
/// A CDC Communications (`bInterfaceClass == 0x02`) or CDC Data
/// (`bInterfaceClass == 0x0a`) interface exists on the device but has no
/// `driver` symlink bound — the classic "device enumerated but
/// `cdc_acm`/`cdc_data` never attached" failure that leaves no `/dev/ttyACMx`.
pub const LINUX_PROBLEM_DRIVERLESS_CDC_INTERFACE: u32 = 3;

const CDC_COMMUNICATIONS_CLASS: u8 = 0x02;
const CDC_DATA_CLASS: u8 = 0x0a;

/// One USB interface directory (`"<device>:<config>.<interface>"`).
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct UsbInterfaceNode {
    /// sysfs directory name, e.g. `"1-1.4:1.0"`.
    pub dir_name: String,
    /// The owning device's directory name, e.g. `"1-1.4"`.
    pub device_dir_name: String,
    /// `bInterfaceClass`, parsed as hex (sysfs stores it as e.g. `"02"`).
    pub class: Option<u8>,
    /// Whether a `driver` symlink exists in the interface directory.
    pub driver_bound: bool,
    /// tty device names (e.g. `"ttyACM0"`) associated with this interface,
    /// from either a `tty/ttyACMx` subdirectory or (older kernels) a
    /// `ttyACMx` directory directly under the interface.
    pub tty_names: Vec<String>,
}

/// One USB device directory (`"<bus>-<port>[.<port>...]"` or `"usbN"` for a
/// root hub).
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct UsbDeviceNode {
    /// sysfs directory name, e.g. `"1-1.4"`.
    pub dir_name: String,
    pub busnum: Option<u32>,
    pub devnum: Option<u32>,
    pub vendor_id: Option<u16>,
    pub product_id: Option<u16>,
    pub serial: Option<String>,
    pub product: Option<String>,
    pub manufacturer: Option<String>,
    /// `authorized` attribute: `Some(true)` = `1`, `Some(false)` = `0`,
    /// `None` if the attribute file is absent (root hubs and some virtual
    /// devices never expose it).
    pub authorized: Option<bool>,
    /// `bConfigurationValue`; `Some(0)` means "enumerated but unconfigured".
    pub configuration_value: Option<u32>,
    /// Immediate parent device directory name, derived purely from the
    /// directory-name topology (no live syscalls). `None` for root hubs.
    pub parent_dir_name: Option<String>,
    /// `Some(true)` when the directory-name port path has 2+ segments,
    /// meaning at least one hub sits between this device and the root hub.
    /// `Some(false)` when it is directly on a root hub port. Mirrors the
    /// semantics of `classify_usb_ancestry` in the facade's Windows
    /// implementation:
    /// "is there a USB device ancestor before the root hub". Root hub
    /// entries (`"usbN"`) themselves get `None` — the question doesn't
    /// apply to the hub itself.
    pub behind_external_hub: Option<bool>,
    pub interfaces: Vec<UsbInterfaceNode>,
}

impl UsbDeviceNode {
    /// All tty names exposed by any interface on this device.
    pub fn tty_names(&self) -> impl Iterator<Item = &str> {
        self.interfaces
            .iter()
            .flat_map(|iface| iface.tty_names.iter().map(String::as_str))
    }

    /// Concrete, sysfs-observable fault signals for this device, each
    /// tagged with the `LINUX_PROBLEM_*` code and a short human reason.
    /// Empty means "no observed fault" — NOT "known healthy"; callers that
    /// need a positive healthy signal should also check
    /// [`Self::has_bound_tty_interface`].
    fn faults(&self) -> Vec<(u32, &'static str)> {
        let mut faults = Vec::new();
        if self.authorized == Some(false) {
            faults.push((LINUX_PROBLEM_UNAUTHORIZED, "device is unauthorized"));
        }
        if self.configuration_value == Some(0) {
            faults.push((
                LINUX_PROBLEM_UNCONFIGURED,
                "device has no active USB configuration",
            ));
        }
        if self.interfaces.iter().any(|iface| {
            !iface.driver_bound
                && matches!(
                    iface.class,
                    Some(CDC_COMMUNICATIONS_CLASS) | Some(CDC_DATA_CLASS)
                )
        }) {
            faults.push((
                LINUX_PROBLEM_DRIVERLESS_CDC_INTERFACE,
                "CDC interface has no bound driver",
            ));
        }
        faults
    }

    /// True when at least one interface has a bound driver and exposes a
    /// tty — the concrete "this device backs a usable serial port" signal.
    fn has_bound_tty_interface(&self) -> bool {
        self.interfaces
            .iter()
            .any(|iface| iface.driver_bound && !iface.tty_names.is_empty())
    }
}

/// Best-effort, diagnostics-only summary of a Linux USB device with an
/// observed fault. Deliberately **not** the Windows `UsbProblemDevice`
/// shape — see the module doc comment for why.
#[derive(Clone, Debug, PartialEq)]
pub struct LinuxUsbProblemDevice {
    /// sysfs directory name, e.g. `"1-1.4"`. The closest Linux analog to
    /// Windows' PnP instance id, but it is a topology path, not a stable
    /// device identity (it changes if the device is plugged into a
    /// different port).
    pub sysfs_path: String,
    pub problem_code: u32,
    pub reason: &'static str,
    pub vendor_id: Option<u16>,
    pub product_id: Option<u16>,
    pub product: Option<String>,
    pub behind_external_hub: Option<bool>,
    pub parent_sysfs_path: Option<String>,
}

fn read_attr(dir: &Path, name: &str) -> Option<String> {
    let value = fs::read_to_string(dir.join(name)).ok()?;
    let trimmed = value.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

fn read_hex_u16(dir: &Path, name: &str) -> Option<u16> {
    u16::from_str_radix(&read_attr(dir, name)?, 16).ok()
}

fn read_hex_u8(dir: &Path, name: &str) -> Option<u8> {
    u8::from_str_radix(&read_attr(dir, name)?, 16).ok()
}

fn read_u32(dir: &Path, name: &str) -> Option<u32> {
    read_attr(dir, name)?.parse().ok()
}

fn read_bool_flag(dir: &Path, name: &str) -> Option<bool> {
    match read_attr(dir, name)?.as_str() {
        "1" => Some(true),
        "0" => Some(false),
        _ => None,
    }
}

/// Split a device directory name into `(depth, parent_dir_name)`.
///
/// - `"usb1"` (a root hub): depth `0`, no parent.
/// - `"1-1"` (directly on a root hub port): depth `1`, parent `"usb1"`.
/// - `"1-1.4"`: depth `2`, parent `"1-1"`.
/// - `"1-1.4.2"`: depth `3`, parent `"1-1.4"`.
///
/// Returns `None` for names that don't match the `"<bus>-<port>[.<port>..]"`
/// or `"usb<bus>"` shape (malformed/unexpected entries are skipped by the
/// caller, never guessed at).
fn topology(dir_name: &str) -> Option<(usize, Option<String>)> {
    if let Some(bus) = dir_name.strip_prefix("usb") {
        if !bus.is_empty() && bus.chars().all(|c| c.is_ascii_digit()) {
            return Some((0, None));
        }
        return None;
    }
    let (bus, port_path) = dir_name.split_once('-')?;
    if bus.is_empty() || !bus.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    if port_path.is_empty() {
        return None;
    }
    let segments: Vec<&str> = port_path.split('.').collect();
    if segments
        .iter()
        .any(|seg| seg.is_empty() || !seg.chars().all(|c| c.is_ascii_digit()))
    {
        // Not a plain numeric port path — e.g. a flat interface symlink
        // name like "1-1:1.0" splits into a `port_path` of "1:1.0", whose
        // first segment ("1:1") isn't numeric. Reject rather than
        // misparse it as a device.
        return None;
    }
    let depth = segments.len();
    let parent = if depth == 1 {
        format!("usb{bus}")
    } else {
        format!("{bus}-{}", segments[..depth - 1].join("."))
    };
    Some((depth, Some(parent)))
}

/// On real Linux, USB interface directories are named
/// `"<device>:<cfg>.<iface>"` (a literal colon) and appear both as flat
/// top-level symlinks *and* as real subdirectories nested inside their
/// owning device's directory. Colon is not a legal path character on
/// Windows, so this module deliberately does **not** parse interfaces by
/// name at all — it only ever looks at nested subdirectories of a device
/// directory and identifies an interface *structurally*, by the presence
/// of a `bInterfaceClass` attribute file. This is accurate for a real
/// Linux sysfs tree (interfaces are always nested under their device
/// there) and lets fixture trees on any OS — including Windows — use
/// whatever directory names the local filesystem allows.
fn scan_device_interfaces(device_dir_name: &str, device_dir: &Path) -> Vec<UsbInterfaceNode> {
    let Ok(entries) = fs::read_dir(device_dir) else {
        return Vec::new();
    };
    let mut interfaces = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        if !path.join("bInterfaceClass").is_file() {
            // Not an interface directory (could be "tty", "power",
            // "driver", or an unrelated subdirectory) — skip.
            continue;
        }
        let Some(name) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        interfaces.push(UsbInterfaceNode {
            dir_name: name,
            device_dir_name: device_dir_name.to_string(),
            class: read_hex_u8(&path, "bInterfaceClass"),
            driver_bound: path.join("driver").exists(),
            tty_names: interface_tty_names(&path),
        });
    }
    interfaces
}

/// tty names directly exposed by an interface directory: either a `tty`
/// subdirectory whose entries are the tty names (modern kernels), or (older
/// kernels / some drivers) `ttyACMx`/`ttyUSBx`-named directories directly
/// under the interface.
fn interface_tty_names(iface_dir: &Path) -> Vec<String> {
    let mut names = Vec::new();
    let tty_subdir = iface_dir.join("tty");
    if let Ok(entries) = fs::read_dir(&tty_subdir) {
        for entry in entries.flatten() {
            if let Some(name) = entry.file_name().to_str() {
                names.push(name.to_string());
            }
        }
    }
    if let Ok(entries) = fs::read_dir(iface_dir) {
        for entry in entries.flatten() {
            let Some(name) = entry.file_name().to_str().map(str::to_string) else {
                continue;
            };
            if (name.starts_with("ttyACM") || name.starts_with("ttyUSB")) && !names.contains(&name)
            {
                names.push(name);
            }
        }
    }
    names
}

/// Walk `root` (a `/sys/bus/usb/devices`-shaped directory) and return every
/// device it can parse, with interfaces attached and topology resolved.
///
/// Never panics: unreadable directories, malformed names, and missing
/// attribute files are all treated as "no data" and skipped or left `None`
/// — this is pure, fixture-testable parsing with no live-filesystem
/// assumptions beyond "root exists and is a directory" (if it doesn't,
/// this simply returns an empty `Vec`).
pub fn scan_usb_devices(root: &Path) -> Vec<UsbDeviceNode> {
    scan_devices(root, WalkScope::EveryDevice)
}

/// How much of the tree a walk parses, and whether it reads the human-readable
/// USB string descriptors.
///
/// Both avoidable costs here are per-attribute `read(2)` calls on sysfs, and
/// both are measured on this host (FastLED/fbuild#2260):
///
/// * `product` and `manufacturer` are fetched from the device itself over a
///   control transfer on every read;
/// * while a child is mid-enumeration, reading *any* attribute of an unrelated
///   device on the same bus can block on the USB core's device lock — 1.89,
///   1.99 and 2.30 s of the 2.4-3.0 s `-p ser=` settle were a single
///   `bConfigurationValue` read on a hub that carries no tty at all.
///
/// The `ser=` selector needs neither: it only ever reports devices that expose
/// a tty, so it visits (and reads) those devices alone and skips the string
/// descriptors. Diagnostics keep parsing every device, exactly as before.
#[derive(Clone, Copy, Eq, PartialEq)]
enum WalkScope {
    /// Every device, every attribute — the diagnostics walk.
    EveryDevice,
    /// Only devices that expose a tty interface, without string descriptors —
    /// the `ser=<serial>` selector walk.
    TtyBearing,
}

impl WalkScope {
    fn read_string(self, dir: &Path, name: &str) -> Option<String> {
        match self {
            Self::EveryDevice => read_attr(dir, name),
            Self::TtyBearing => None,
        }
    }
}

/// Whether `device_dir` has any interface that exposes a tty child.
///
/// Pure directory metadata — `readdir` plus `stat` — so asking costs no sysfs
/// attribute `read` and cannot stall on the USB device lock (#2260).
fn device_exposes_a_tty(device_dir: &Path) -> bool {
    let Ok(entries) = fs::read_dir(device_dir) else {
        return false;
    };
    entries.flatten().any(|entry| {
        let path = entry.path();
        // Same interface test as `scan_device_interfaces`, without reading it.
        path.is_dir()
            && path.join("bInterfaceClass").is_file()
            && !interface_tty_names(&path).is_empty()
    })
}

/// Shared walk behind [`scan_usb_devices`] and [`serial_ttys_from_root`].
fn scan_devices(root: &Path, scope: WalkScope) -> Vec<UsbDeviceNode> {
    let Ok(entries) = fs::read_dir(root) else {
        return Vec::new();
    };

    let mut device_dirs: Vec<(String, NormalizedPath)> = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let Some(name) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        // Flat top-level interface symlinks (real Linux name: e.g.
        // `"1-1:1.0"`) are never treated as devices — `topology()` already
        // rejects their non-numeric port-path segment, but skip them
        // up-front too so a colon-containing name never becomes a
        // `HashMap` key. Interfaces are only ever discovered by nesting
        // (see `scan_device_interfaces`), never by this top-level name.
        if name.contains(':') {
            continue;
        }
        device_dirs.push((name, path.into()));
    }

    let mut devices: HashMap<String, UsbDeviceNode> = HashMap::new();
    for (dir_name, dir) in &device_dirs {
        let Some((depth, parent_dir_name)) = topology(dir_name) else {
            continue;
        };
        let behind_external_hub = if depth == 0 { None } else { Some(depth >= 2) };
        if scope == WalkScope::TtyBearing && !device_exposes_a_tty(dir) {
            // The selector cannot report this device, so do not touch it: its
            // attribute reads are the stall (#2260), and one of them can cost
            // seconds while a sibling child re-enumerates. The check itself is
            // pure `readdir` + `stat`, never a sysfs `read`.
            continue;
        }
        let interfaces = scan_device_interfaces(dir_name, dir);
        // `serial` is a USB string descriptor too, but a selector walk only
        // reaches a device that already exposes a tty, and diagnostics want it
        // for every device — so it is always read here.
        let serial = read_attr(dir, "serial");
        devices.insert(
            dir_name.clone(),
            UsbDeviceNode {
                dir_name: dir_name.clone(),
                busnum: read_u32(dir, "busnum"),
                devnum: read_u32(dir, "devnum"),
                vendor_id: read_hex_u16(dir, "idVendor"),
                product_id: read_hex_u16(dir, "idProduct"),
                serial,
                product: scope.read_string(dir, "product"),
                manufacturer: scope.read_string(dir, "manufacturer"),
                authorized: read_bool_flag(dir, "authorized"),
                configuration_value: read_u32(dir, "bConfigurationValue"),
                parent_dir_name,
                behind_external_hub,
                interfaces,
            },
        );
    }

    let mut result: Vec<UsbDeviceNode> = devices.into_values().collect();
    result.sort_by(|a, b| a.dir_name.cmp(&b.dir_name));
    result
}

/// Diagnostics-only: every device under `root` with at least one concrete
/// sysfs fault signal (see the `LINUX_PROBLEM_*` constants). A device with
/// multiple faults appears once per fault.
pub fn linux_usb_problem_devices_from_root(root: &Path) -> Vec<LinuxUsbProblemDevice> {
    let devices = scan_usb_devices(root);
    let mut problems = Vec::new();
    for device in &devices {
        for (problem_code, reason) in device.faults() {
            problems.push(LinuxUsbProblemDevice {
                sysfs_path: device.dir_name.clone(),
                problem_code,
                reason,
                vendor_id: device.vendor_id,
                product_id: device.product_id,
                product: device.product.clone(),
                behind_external_hub: device.behind_external_hub,
                parent_sysfs_path: device.parent_dir_name.clone(),
            });
        }
    }
    problems
}

/// Classify the health of a single tty device name (e.g. `"ttyACM0"`,
/// *not* `"/dev/ttyACM0"`) against the devices found under `root`.
///
/// Per the #1149 invariant: only returns `HealthyPresent` /
/// `PresentProblem` when a device under `root` concretely owns that tty.
/// If no device claims the tty (not found, or found but neither a bound
/// tty interface nor a fault — e.g. a non-USB tty), returns `Unknown`
/// rather than guessing.
pub fn health_for_tty_from_root(root: &Path, tty_name: &str) -> PortHealth {
    health_for_tty(&scan_usb_devices(root), tty_name)
}

/// [`health_for_tty_from_root`] against an already-parsed device list, so a
/// caller resolving many ttys walks (and reads) the tree only once.
pub fn health_for_tty(devices: &[UsbDeviceNode], tty_name: &str) -> PortHealth {
    let Some(device) = devices
        .iter()
        .find(|device| device.tty_names().any(|name| name == tty_name))
    else {
        return PortHealth::Unknown;
    };
    health_for_device(device)
}

/// Health of one parsed device, from concrete sysfs signals only: an observed
/// fault is `PresentProblem`, a bound tty interface is `HealthyPresent`, and
/// everything else stays `Unknown` (the #1149 never-fabricate invariant).
fn health_for_device(device: &UsbDeviceNode) -> PortHealth {
    if let Some(&(problem_code, _reason)) = device.faults().first() {
        return PortHealth::PresentProblem {
            problem_code,
            status: None,
        };
    }
    if device.has_bound_tty_interface() {
        return PortHealth::HealthyPresent;
    }
    PortHealth::Unknown
}

/// The walk behind [`serial_ttys_from_root`]: tty-bearing devices only.
fn scan_tty_devices(root: &Path) -> Vec<UsbDeviceNode> {
    scan_devices(root, WalkScope::TtyBearing)
}

/// Devices that expose at least one tty, parsed **without** fetching a USB
/// string descriptor — the walk a port-health question needs.
///
/// [`health_for_tty`] only ever answers about a device that already owns a
/// `/dev` node, so a device with no tty cannot change its answer. Reading
/// `product`/`manufacturer` from every hub on the bus just to classify ttys
/// is what made health enrichment stall for ~0.7-2.3 s intermittently
/// (FastLED/fbuild#2260: a single `product`/`bConfigurationValue` read on a
/// ttyless hub blocks on the USB core's device lock while a sibling
/// re-enumerates). Callers that need every device's strings keep using
/// [`scan_usb_devices`] — that is the diagnostics walk.
pub fn tty_devices_from_root(root: &Path) -> Vec<UsbDeviceNode> {
    scan_tty_devices(root)
}

/// A tty exposed by a USB device, with the facts a `-p ser=<serial>` selector
/// needs to resolve it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct UsbSerialTty {
    /// tty name *without* the `/dev/` prefix, e.g. `"ttyACM1"`.
    pub tty: String,
    /// The owning USB device's `serial` attribute, when it exposes one.
    pub usb_serial: Option<String>,
    pub vendor_id: Option<u16>,
    pub product_id: Option<u16>,
    pub health: PortHealth,
}

/// Every USB-backed tty under `root`, read **without** fetching a USB string
/// descriptor the resolution does not need.
///
/// This is the enumeration behind `fbuild`'s `-p ser=<serial>` resolution on
/// Linux (FastLED/fbuild#2260). The upstream `serialport` walk goes through
/// libudev and reads `product`/`manufacturer` for every USB device in the
/// tree — hubs and non-serial functions included — one control transfer each;
/// a device that answers slowly stalls the whole enumeration by the kernel's
/// transfer timeout (~1.8-2.8 s measured here, intermittently). Resolving a
/// serial number never needs those strings: the tty→device mapping comes from
/// interface directories (pure metadata) and only the serial-bearing device
/// itself is asked for its `serial`.
pub fn serial_ttys_from_root(root: &Path) -> Vec<UsbSerialTty> {
    let mut ttys = Vec::new();
    for device in scan_tty_devices(root) {
        let health = health_for_device(&device);
        for tty in device.tty_names() {
            ttys.push(UsbSerialTty {
                tty: tty.to_string(),
                usb_serial: device.serial.clone(),
                vendor_id: device.vendor_id,
                product_id: device.product_id,
                health: health.clone(),
            });
        }
    }
    ttys.sort_by(|a, b| a.tty.cmp(&b.tty));
    ttys
}

/// Live sysfs root when the host provides one (`Some` only on Linux, where
/// `/sys/bus/usb/devices` exists). Every other function in this module takes
/// an explicit `root` and has no idea what OS it's running on.
pub fn live_root() -> Option<NormalizedPath> {
    fbuild_core::platform::device::live_sysfs_usb_root()
}

#[cfg(test)]
#[path = "sysfs_usb_tests.rs"]
mod tests;
