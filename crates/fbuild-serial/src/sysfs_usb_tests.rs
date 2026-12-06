//! Tests for the sysfs USB walk (`super::*`), split out of
//! `sysfs_usb.rs` to keep that module under the 1000-LOC gate.

use super::*;
use std::fs;
use tempfile::TempDir;

/// Minimal fixture builder for a `/sys/bus/usb/devices`-shaped tree.
struct SysfsFixture {
    root: TempDir,
}

impl SysfsFixture {
    fn new() -> Self {
        Self {
            root: TempDir::new().expect("tempdir"),
        }
    }

    fn root_path(&self) -> &Path {
        self.root.path()
    }

    fn device_dir(&self, name: &str) -> NormalizedPath {
        let dir = self.root.path().join(name);
        fs::create_dir_all(&dir).expect("mkdir device");
        NormalizedPath::from(dir)
    }

    fn write_attr(&self, dir: &Path, name: &str, value: &str) {
        fs::write(dir.join(name), value).expect("write attr");
    }

    /// A root hub, e.g. `usb1`.
    fn root_hub(&self, name: &str, vendor: &str, product: &str) -> NormalizedPath {
        let dir = self.device_dir(name);
        self.write_attr(&dir, "idVendor", vendor);
        self.write_attr(&dir, "idProduct", product);
        self.write_attr(&dir, "busnum", "1");
        self.write_attr(&dir, "devnum", "1");
        self.write_attr(&dir, "bConfigurationValue", "1");
        self.write_attr(&dir, "authorized", "1");
        dir
    }

    /// A plain device directory with common attributes; caller adds
    /// interfaces separately.
    fn device(
        &self,
        name: &str,
        vid: &str,
        pid: &str,
        serial: Option<&str>,
        product: Option<&str>,
    ) -> NormalizedPath {
        let dir = self.device_dir(name);
        self.write_attr(&dir, "idVendor", vid);
        self.write_attr(&dir, "idProduct", pid);
        self.write_attr(&dir, "busnum", "1");
        self.write_attr(&dir, "devnum", "5");
        self.write_attr(&dir, "bConfigurationValue", "1");
        self.write_attr(&dir, "authorized", "1");
        if let Some(serial) = serial {
            self.write_attr(&dir, "serial", serial);
        }
        if let Some(product) = product {
            self.write_attr(&dir, "product", product);
        }
        dir
    }

    /// Add a nested interface subdirectory under `device_name` with a
    /// bound driver and a tty (the healthy CDC ACM case). Interface
    /// directories are identified structurally (presence of
    /// `bInterfaceClass`), not by name, so the fixture name just needs
    /// to be a legal directory name on every OS — real Linux would
    /// call this `"<device>:1.<n>"`, but colons aren't legal on
    /// Windows and the parser never looks at this name.
    fn cdc_control_interface_with_tty(&self, device_name: &str, iface_num: u32, tty: &str) {
        let iface = self
            .root
            .path()
            .join(device_name)
            .join(format!("iface-1.{iface_num}"));
        fs::create_dir_all(&iface).expect("mkdir iface");
        self.write_attr(&iface, "bInterfaceClass", "02");
        fs::create_dir_all(iface.join("driver")).expect("mkdir driver");
        fs::create_dir_all(iface.join("tty").join(tty)).expect("mkdir tty");
    }

    /// CDC interface with no bound driver.
    fn cdc_control_interface_driverless(&self, device_name: &str, iface_num: u32) {
        let iface = self
            .root
            .path()
            .join(device_name)
            .join(format!("iface-1.{iface_num}"));
        fs::create_dir_all(&iface).expect("mkdir iface");
        self.write_attr(&iface, "bInterfaceClass", "02");
    }
}

// ---- healthy CDC device -------------------------------------------

#[test]
fn healthy_cdc_device_with_bound_driver_and_tty_is_healthy_present() {
    let fx = SysfsFixture::new();
    fx.root_hub("usb1", "1d6b", "0002");
    fx.device(
        "1-1",
        "2e8a",
        "000a",
        Some("E1234567890"),
        Some("Board CDC"),
    );
    fx.cdc_control_interface_with_tty("1-1", 0, "ttyACM0");

    let health = health_for_tty_from_root(fx.root_path(), "ttyACM0");
    assert_eq!(health, PortHealth::HealthyPresent);
}

#[test]
fn healthy_device_reports_not_behind_external_hub_when_on_root_port() {
    let fx = SysfsFixture::new();
    fx.root_hub("usb1", "1d6b", "0002");
    fx.device("1-1", "2e8a", "000a", Some("SN1"), Some("Board"));
    fx.cdc_control_interface_with_tty("1-1", 0, "ttyACM0");

    let devices = scan_usb_devices(fx.root_path());
    let device = devices
        .iter()
        .find(|d| d.dir_name == "1-1")
        .expect("device");
    assert_eq!(device.behind_external_hub, Some(false));
    assert_eq!(device.parent_dir_name.as_deref(), Some("usb1"));
}

// ---- topology: behind external hub vs root port -------------------

#[test]
fn device_behind_external_hub_is_classified_correctly() {
    let fx = SysfsFixture::new();
    fx.root_hub("usb1", "1d6b", "0002");
    // "1-1" is an external hub itself (no CDC interface, just present).
    fx.device("1-1", "0424", "2514", None, Some("USB Hub"));
    // "1-1.4" hangs off port 4 of that hub.
    fx.device("1-1.4", "2e8a", "000a", Some("SN2"), Some("Board"));
    fx.cdc_control_interface_with_tty("1-1.4", 0, "ttyACM1");

    let devices = scan_usb_devices(fx.root_path());
    let hub = devices.iter().find(|d| d.dir_name == "1-1").expect("hub");
    assert_eq!(hub.behind_external_hub, Some(false));

    let leaf = devices
        .iter()
        .find(|d| d.dir_name == "1-1.4")
        .expect("leaf");
    assert_eq!(leaf.behind_external_hub, Some(true));
    assert_eq!(leaf.parent_dir_name.as_deref(), Some("1-1"));

    let health = health_for_tty_from_root(fx.root_path(), "ttyACM1");
    assert_eq!(health, PortHealth::HealthyPresent);
}

#[test]
fn root_hub_itself_has_no_behind_external_hub_classification() {
    let fx = SysfsFixture::new();
    fx.root_hub("usb1", "1d6b", "0002");
    let devices = scan_usb_devices(fx.root_path());
    let hub = devices.iter().find(|d| d.dir_name == "usb1").expect("hub");
    assert_eq!(hub.behind_external_hub, None);
    assert_eq!(hub.parent_dir_name, None);
}

// ---- unauthorized device -------------------------------------------

#[test]
fn unauthorized_device_is_a_present_problem() {
    let fx = SysfsFixture::new();
    fx.root_hub("usb1", "1d6b", "0002");
    let dir = fx.device("1-1", "2e8a", "000a", Some("SN3"), Some("Board"));
    fx.write_attr(&dir, "authorized", "0");
    fx.cdc_control_interface_with_tty("1-1", 0, "ttyACM2");

    let health = health_for_tty_from_root(fx.root_path(), "ttyACM2");
    assert_eq!(
        health,
        PortHealth::PresentProblem {
            problem_code: LINUX_PROBLEM_UNAUTHORIZED,
            status: None,
        }
    );

    let problems = linux_usb_problem_devices_from_root(fx.root_path());
    assert!(
        problems
            .iter()
            .any(|p| p.sysfs_path == "1-1" && p.problem_code == LINUX_PROBLEM_UNAUTHORIZED)
    );
}

// ---- unconfigured device --------------------------------------------

#[test]
fn unconfigured_device_is_a_present_problem() {
    let fx = SysfsFixture::new();
    fx.root_hub("usb1", "1d6b", "0002");
    let dir = fx.device("1-1", "2e8a", "000a", Some("SN4"), Some("Board"));
    fx.write_attr(&dir, "bConfigurationValue", "0");

    let problems = linux_usb_problem_devices_from_root(fx.root_path());
    assert_eq!(problems.len(), 1);
    assert_eq!(problems[0].problem_code, LINUX_PROBLEM_UNCONFIGURED);
    assert_eq!(problems[0].sysfs_path, "1-1");
}

// ---- interface lacking driver binding -------------------------------

#[test]
fn cdc_interface_without_driver_is_a_present_problem_and_not_healthy() {
    let fx = SysfsFixture::new();
    fx.root_hub("usb1", "1d6b", "0002");
    fx.device("1-1", "2e8a", "000a", Some("SN5"), Some("Board"));
    fx.cdc_control_interface_driverless("1-1", 0);

    let problems = linux_usb_problem_devices_from_root(fx.root_path());
    assert_eq!(problems.len(), 1);
    assert_eq!(
        problems[0].problem_code,
        LINUX_PROBLEM_DRIVERLESS_CDC_INTERFACE
    );

    // No tty exists (interface has no driver, no tty subdir) so there's
    // nothing to classify by tty name — that's expected; the interface
    // fault is diagnostic-only until/unless a tty shows up.
    let health = health_for_tty_from_root(fx.root_path(), "ttyACM0");
    assert_eq!(health, PortHealth::Unknown);
}

// ---- malformed / partial entries never panic -------------------------

#[test]
fn device_missing_id_vendor_is_skipped_but_does_not_panic() {
    let fx = SysfsFixture::new();
    fx.root_hub("usb1", "1d6b", "0002");
    // No idVendor/idProduct written at all.
    let dir = fx.device_dir("1-1");
    fx.write_attr(&dir, "busnum", "1");

    let devices = scan_usb_devices(fx.root_path());
    let device = devices
        .iter()
        .find(|d| d.dir_name == "1-1")
        .expect("still parsed");
    assert_eq!(device.vendor_id, None);
    assert_eq!(device.product_id, None);
    // No faults should be derived from missing (not zero) attributes.
    assert!(device.faults().is_empty());
}

#[test]
fn malformed_device_directory_name_is_skipped_without_panicking() {
    let fx = SysfsFixture::new();
    fx.root_hub("usb1", "1d6b", "0002");
    // Not a valid "<bus>-<port>" or "usbN" shape.
    fx.device_dir("not-a-real-device-name!!");
    fx.device_dir("");

    let devices = scan_usb_devices(fx.root_path());
    assert!(devices.iter().any(|d| d.dir_name == "usb1"));
    assert!(
        !devices
            .iter()
            .any(|d| d.dir_name == "not-a-real-device-name!!")
    );
}

#[test]
fn interface_nested_under_malformed_device_directory_is_dropped() {
    let fx = SysfsFixture::new();
    fx.root_hub("usb1", "1d6b", "0002");
    // A device-shaped directory whose name doesn't parse as valid
    // topology (so it's skipped entirely), with a would-be interface
    // nested inside it.
    let bad_device = fx.root_path().join("not-a-real-device-name!!");
    let iface = bad_device.join("iface-1.0");
    fs::create_dir_all(&iface).unwrap();
    fs::write(iface.join("bInterfaceClass"), "02").unwrap();

    // Must not panic, and must not surface a device for the malformed
    // name or attach its interface anywhere.
    let devices = scan_usb_devices(fx.root_path());
    assert!(
        !devices
            .iter()
            .any(|d| d.dir_name == "not-a-real-device-name!!")
    );
    assert!(devices.iter().all(|d| d.interfaces.is_empty()));
}

#[test]
fn empty_or_missing_root_returns_empty_without_panicking() {
    let fx = SysfsFixture::new();
    assert!(scan_usb_devices(fx.root_path()).is_empty());
    assert!(scan_usb_devices(&fx.root_path().join("does-not-exist")).is_empty());
    assert_eq!(
        health_for_tty_from_root(&fx.root_path().join("nope"), "ttyACM0"),
        PortHealth::Unknown
    );
}

// ---- RP2040-typical VID/PID (test-only synthetic fixture) -----------

#[test]
fn rp2040_typical_vid_pid_device_parses_cleanly() {
    // 2e8a = Raspberry Pi Trading Ltd; test-only fixture identity, never
    // a runtime default (fbuild's real VID/PID data comes from the
    // FastLED/boards registry per CLAUDE.md's USB VID/PID rule).
    let fx = SysfsFixture::new();
    fx.root_hub("usb1", "1d6b", "0002");
    fx.device(
        "1-1",
        "2e8a",
        "000a",
        Some("E6612483D3591234"),
        Some("Board CDC"),
    );
    fx.cdc_control_interface_with_tty("1-1", 0, "ttyACM0");

    let devices = scan_usb_devices(fx.root_path());
    let device = devices
        .iter()
        .find(|d| d.dir_name == "1-1")
        .expect("device");
    assert_eq!(device.vendor_id, Some(0x2e8a));
    assert_eq!(device.product_id, Some(0x000a));
    assert_eq!(device.serial.as_deref(), Some("E6612483D3591234"));
}

// ---- tty unrelated to any USB device stays Unknown -------------------

#[test]
fn tty_not_owned_by_any_device_is_unknown() {
    let fx = SysfsFixture::new();
    fx.root_hub("usb1", "1d6b", "0002");
    fx.device("1-1", "2e8a", "000a", Some("SN6"), Some("Board"));
    fx.cdc_control_interface_with_tty("1-1", 0, "ttyACM0");

    // ttyS0 (a plain platform UART) is never claimed by any USB device.
    let health = health_for_tty_from_root(fx.root_path(), "ttyS0");
    assert_eq!(health, PortHealth::Unknown);
}

// ---- #2260: serial resolution without USB string descriptors --------

#[test]
fn serial_ttys_lists_a_tty_device_with_its_serial_and_health() {
    let fx = SysfsFixture::new();
    fx.root_hub("usb1", "1d6b", "0002");
    // No `product`/`manufacturer` files at all: resolution must not need them.
    fx.device("1-1.2", "303a", "1001", Some("8C:BF:EA:CF:87:B4"), None);
    fx.cdc_control_interface_with_tty("1-1.2", 0, "ttyACM1");
    // A hub with no tty must be ignored entirely.
    fx.device("1-1.3", "05e3", "0610", Some("HUB-SERIAL"), None);

    let ttys = serial_ttys_from_root(fx.root_path());
    let names: Vec<&str> = ttys.iter().map(|tty| tty.tty.as_str()).collect();
    assert_eq!(names, ["ttyACM1"]);
    assert_eq!(ttys[0].usb_serial.as_deref(), Some("8C:BF:EA:CF:87:B4"));
    assert_eq!(ttys[0].vendor_id, Some(0x303a));
    assert_eq!(ttys[0].product_id, Some(0x1001));
    assert_eq!(ttys[0].health, PortHealth::HealthyPresent);
}

#[test]
fn serial_ttys_keeps_an_unhealthy_device_listed_but_not_healthy() {
    let fx = SysfsFixture::new();
    fx.root_hub("usb1", "1d6b", "0002");
    let device = fx.device("1-1.2", "303a", "1001", Some("SN-1"), None);
    fx.write_attr(&device, "authorized", "0");
    fx.cdc_control_interface_with_tty("1-1.2", 0, "ttyACM1");

    let ttys = serial_ttys_from_root(fx.root_path());
    assert_eq!(ttys.len(), 1);
    assert!(ttys[0].health.is_known_unhealthy());
}

#[test]
fn diagnostics_walk_still_reads_the_serial_of_a_ttyless_device() {
    let fx = SysfsFixture::new();
    fx.root_hub("usb1", "1d6b", "0002");
    fx.device("1-1.3", "05e3", "0610", Some("HUB-SERIAL"), None);

    let devices = scan_usb_devices(fx.root_path());
    let hub = devices
        .iter()
        .find(|device| device.dir_name == "1-1.3")
        .expect("device");
    assert_eq!(hub.serial.as_deref(), Some("HUB-SERIAL"));
    // The selector walk never reads it, so it lists no tty at all.
    assert!(serial_ttys_from_root(fx.root_path()).is_empty());
}

#[test]
fn health_walk_skips_ttyless_devices_and_answers_every_tty_identically() {
    let fx = SysfsFixture::new();
    fx.root_hub("usb1", "1d6b", "0002");
    fx.device("1-1.2", "303a", "1001", Some("SN-1"), Some("ESP32-C6"));
    fx.cdc_control_interface_with_tty("1-1.2", 0, "ttyACM1");
    // A faulted tty-bearing device: the scoped walk must still classify it.
    let faulted = fx.device("1-1.4", "2e8a", "000a", Some("SN-2"), Some("Board"));
    fx.write_attr(&faulted, "authorized", "0");
    fx.cdc_control_interface_with_tty("1-1.4", 0, "ttyACM2");
    // A ttyless hub that carries string descriptors. Nothing may need to read
    // them to classify a tty health — reading one is the stall (#2260).
    let hub = fx.device("1-1.3", "05e3", "0610", Some("HUB-SERIAL"), None);
    fx.write_attr(&hub, "product", "USB2.0 Hub\n");

    let scoped = tty_devices_from_root(fx.root_path());
    let names: Vec<&str> = scoped.iter().map(|d| d.dir_name.as_str()).collect();
    assert_eq!(
        names,
        ["1-1.2", "1-1.4"],
        "health walk parsed a device that owns no tty"
    );
    // The ttyless hub is still parsed by the diagnostics walk, unchanged.
    assert_eq!(scan_usb_devices(fx.root_path()).len(), 4);

    // Every tty answer must be identical to the full walk's answer.
    let full = scan_usb_devices(fx.root_path());
    let ttys: Vec<String> = scoped
        .iter()
        .flat_map(|d| d.tty_names().map(str::to_string))
        .collect();
    assert_eq!(ttys, ["ttyACM1", "ttyACM2"]);
    for tty in &ttys {
        assert_eq!(
            health_for_tty(&scoped, tty),
            health_for_tty(&full, tty),
            "scoped health walk disagreed with the full walk for {tty}"
        );
    }
    assert_eq!(
        health_for_tty(&scoped, "ttyACM1"),
        PortHealth::HealthyPresent
    );
    assert_eq!(
        health_for_tty(&scoped, "ttyACM2"),
        PortHealth::PresentProblem {
            problem_code: LINUX_PROBLEM_UNAUTHORIZED,
            status: None,
        }
    );
    // A tty no device owns stays Unknown on the scoped walk too.
    assert_eq!(health_for_tty(&scoped, "ttyACM9"), PortHealth::Unknown);
}

#[test]
fn selector_walk_skips_a_ttyless_device_entirely() {
    let fx = SysfsFixture::new();
    fx.root_hub("usb1", "1d6b", "0002");
    fx.device("1-1.2", "303a", "1001", Some("SN-1"), None);
    fx.cdc_control_interface_with_tty("1-1.2", 0, "ttyACM1");
    // A hub on the same bus: no attribute of it may be parsed by the
    // selector walk, because reading one is what stalls (#2260).
    fx.device("1-1.3", "05e3", "0610", Some("HUB-SERIAL"), None);

    let selector = scan_tty_devices(fx.root_path());
    let names: Vec<&str> = selector.iter().map(|d| d.dir_name.as_str()).collect();
    assert_eq!(
        names,
        ["1-1.2"],
        "selector parsed a device it cannot report"
    );
    // Diagnostics still parse the whole tree (root hub included), unchanged.
    assert_eq!(scan_usb_devices(fx.root_path()).len(), 3);
    // The root hub exposes no tty, so the selector drops it too.
    assert!(!names.contains(&"usb1"));
}
