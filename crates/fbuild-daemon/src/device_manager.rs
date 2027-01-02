//! Device lease manager.
//!
//! Tracks connected serial devices and manages exclusive/monitor leases.
//! All locking is in-memory (no file-based locks per design rules).

use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Mutex;
use std::sync::atomic::AtomicU64;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

mod lease_store;
mod leases;
mod owner;
#[cfg(test)]
mod owner_tests;
mod policy;
#[cfg(test)]
mod restart_tests;
mod wait_queue;

use lease_store::LeaseStore;

pub use leases::ExclusiveGrant;
pub use owner::{LeaseOwner, LeaseOwnerClaim};

pub use wait_queue::{AdmissionPoll, QueueGuard, QueueTicket};

/// Type of device lease.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LeaseType {
    Exclusive,
    Monitor,
}

/// A lease held on a device.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeviceLease {
    pub lease_id: String,
    pub client_id: String,
    pub lease_type: LeaseType,
    pub description: String,
    pub acquired_at: f64,
    pub track_serial: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<f64>,
    /// Required for every exclusive lease granted now. `None` on records
    /// written before owners existed and on monitor leases without one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<LeaseOwner>,
}

impl DeviceLease {
    /// Neither expired nor left behind by an owner process that has exited.
    fn is_active(&self) -> bool {
        self.expires_at
            .is_none_or(|deadline| DeviceManager::now_unix() < deadline)
            && !self.owner.as_ref().is_some_and(LeaseOwner::is_gone)
    }

    /// Who to ask about this lease, for refusals and logs.
    pub(crate) fn holder(&self) -> String {
        let who = match &self.owner {
            Some(owner) => owner.to_string(),
            None => format!("client '{}'", self.client_id),
        };
        if self.description.is_empty() {
            who
        } else {
            format!("{who} ({})", self.description)
        }
    }
}

/// Structured error for lease acquisition failures.
#[derive(Debug, Clone)]
pub enum DeviceLeaseError {
    NotFound {
        port: String,
    },
    Disconnected {
        port: String,
    },
    ExclusiveConflict {
        port: String,
        device_id: String,
        description: String,
        holder: Box<DeviceLease>,
    },
    InvalidLeaseType {
        lease_type: String,
    },
    /// This machine requires a lease and nobody holds one on the board.
    LeaseRequired {
        /// `None` for an operation that reaches its board without a port.
        port: Option<String>,
    },
    TtlRequiresExclusive,
    /// A mutating operation was refused because another client holds an
    /// exclusive device lease and the caller did not present that lease.
    ForeignLeaseHeld {
        port: String,
        holder: Box<DeviceLease>,
    },
    /// The request does not name a running owner process and its directory.
    InvalidOwner {
        message: String,
    },
    InvalidPreemption {
        message: String,
    },
    Persistence {
        message: String,
    },
    /// An opt-in bounded wait for a reserved board ran out of time (or was
    /// never allowed to wait) without the holder releasing it.
    LeaseWaitTimedOut {
        port: String,
        waited_ms: u64,
        /// 1-based place the caller had reached in the admission queue.
        position: usize,
        holder: Option<Box<DeviceLease>>,
    },
    /// A caller named a port the device no longer uses because it
    /// re-enumerated (typically a USB renumber) while a tracked lease moved
    /// with it. Admitting the old name would silently skip that lease.
    PortRenumbered {
        port: String,
        current_port: String,
        holder: Option<Box<DeviceLease>>,
    },
}

impl DeviceLeaseError {
    pub fn message(&self) -> String {
        match self {
            Self::NotFound { port } => format!("device '{}' not found", port),
            Self::Disconnected { port } => format!("device '{}' is disconnected", port),
            Self::ExclusiveConflict { port, holder, .. } => format!(
                "device '{}' already has exclusive lease held by {}",
                port,
                holder.holder()
            ),
            Self::InvalidLeaseType { lease_type } => format!(
                "invalid lease_type '{}', must be 'exclusive' or 'monitor'",
                lease_type
            ),
            Self::LeaseRequired { port } => {
                let (what, port) = match port {
                    Some(port) => (format!("device '{port}' has no lease"), port.as_str()),
                    None => ("this operation names no serial port".to_string(), "<port>"),
                };
                format!(
                    "{what}, and this machine requires one. Lease the board with \
                     `fbuild device lease {port} --description <why> --ttl-seconds <seconds>` and \
                     pass the printed id with --lease-id (Python: lease_id=). \
                     `fbuild device require-lease off` removes the requirement for everyone"
                )
            }
            Self::TtlRequiresExclusive => "TTL requires an exclusive device lease".to_string(),
            Self::ForeignLeaseHeld { port, holder } => format!(
                "device '{}' is reserved by exclusive lease '{}' held by {}; \
                 if that is your lease, pass --lease-id {} or release it with \
                 `fbuild device release {} --lease-id {}`",
                port,
                holder.lease_id,
                holder.holder(),
                holder.lease_id,
                port,
                holder.lease_id
            ),
            Self::InvalidOwner { message }
            | Self::InvalidPreemption { message }
            | Self::Persistence { message } => message.clone(),
            Self::LeaseWaitTimedOut {
                port,
                waited_ms,
                position,
                holder,
            } => {
                let reserved_by = match holder.as_deref() {
                    Some(held) => format!(
                        "exclusive lease '{}' held by {}",
                        held.lease_id,
                        held.holder()
                    ),
                    None => "an earlier workflow in the admission queue".to_string(),
                };
                let ahead = position.saturating_sub(1);
                if *waited_ms == 0 {
                    format!(
                        "device '{}' is reserved by {}; {} workflow(s) queued ahead — \
                         re-run with --lease-wait <seconds> to queue for it, or \
                         `fbuild device take {} --reason <why>` to override",
                        port, reserved_by, ahead, port
                    )
                } else {
                    format!(
                        "waited {} ms for device '{}' and gave up (queue position {}, {}); \
                         the board was not reset, closed or flashed — re-run with a \
                         longer --lease-wait, or `fbuild device take {} --reason <why>`",
                        waited_ms, port, position, reserved_by, port
                    )
                }
            }
            Self::PortRenumbered {
                port,
                current_port,
                holder,
            } => {
                let reserved_by = match holder.as_deref() {
                    Some(held) => format!(
                        " and is reserved by exclusive lease '{}' held by {}",
                        held.lease_id,
                        held.holder()
                    ),
                    None => String::new(),
                };
                format!(
                    "device '{}' is no longer present — it re-enumerated as '{}'{reserved_by}; \
                     re-resolve the port and operate on '{}'",
                    port, current_port, current_port
                )
            }
        }
    }
}

/// The connected device that re-enumerated *from* `port`, if any.
///
/// Only a tracked re-enumeration keyed on the USB serial number rewrites
/// `previous_port`, so a match proves the physical board moved rather than a
/// different device reusing the name (FastLED/fbuild#1864 criterion 4).
pub(crate) fn renumbered_target<'a>(
    devices: &'a HashMap<String, DeviceState>,
    port: &str,
) -> Option<&'a DeviceState> {
    if devices.get(port).is_some_and(|state| state.is_connected) {
        return None;
    }
    devices
        .values()
        .find(|state| state.is_connected && state.previous_port.as_deref() == Some(port))
}

impl std::fmt::Display for DeviceLeaseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message())
    }
}

impl std::error::Error for DeviceLeaseError {}

/// In-memory record of the firmware image the daemon *last observed*
/// on a given port (either written by us, or confirmed by
/// `verify-flash` MD5 match). Used by the session-trusted verify-skip
/// path — see [`DeviceManager::trusted_firmware_hash`].
#[derive(Debug, Clone, Copy)]
pub struct TrustedFirmwareHash {
    /// SHA-256 of the (offset, size, bytes) tuples for all flashed
    /// regions. Stable across rebuilds that produce identical output.
    pub hash: [u8; 32],
    /// Instant when this hash was recorded. Compared against
    /// [`DeviceState::last_disconnect_at`] to invalidate trust on any
    /// device disconnect — if the user unplugged the board, something
    /// else may have flashed it before it came back.
    pub set_at: Instant,
}

/// Per-device tracked state.
#[derive(Debug, Clone)]
pub struct DeviceState {
    pub device_id: String,
    pub port: String,
    pub description: String,
    pub vid: Option<u16>,
    pub pid: Option<u16>,
    /// Human-readable USB vendor name, resolved from `vid` via
    /// [`fbuild_core::usb::resolve`]. `None` only when the device has no
    /// `vid` (e.g. bluetooth/PCI serial). Tier-1/2/3 fallbacks guarantee a
    /// string when a `vid` exists. See [`crate::device_manager`].
    pub vendor_name: Option<String>,
    /// Human-readable USB product name (same provenance as `vendor_name`).
    pub product_name: Option<String>,
    /// Whether the OS classified this USB serial endpoint as CDC-ACM.
    /// `Some(false)` means a USB-serial bridge driver; `None` means
    /// non-USB or unknown on this platform.
    pub is_cdc: Option<bool>,
    pub serial_number: Option<String>,
    /// Host health retained from the blessed serial enumeration.
    pub port_health: fbuild_serial::ports::PortHealth,
    /// Canonical Plug and Play identity when the host exposes one.
    pub instance_id: Option<String>,
    pub parent_instance_id: Option<String>,
    /// Last non-empty physical USB location paths observed for this endpoint.
    /// Retained across a later phantom refresh for descriptor-failure
    /// correlation; never used to make a serial endpoint selectable.
    pub location_paths: Vec<String>,
    pub previous_port: Option<String>,
    pub exclusive_lease: Option<DeviceLease>,
    pub monitor_leases: HashMap<String, DeviceLease>,
    pub last_seen_at: f64,
    pub is_connected: bool,
    /// Firmware image last seen on this device, or `None` if the
    /// daemon has not deployed/verified since startup. Cleared on
    /// disconnect through [`DeviceState::last_disconnect_at`].
    pub trusted_firmware: Option<TrustedFirmwareHash>,
    /// `Instant` of the most recent `true → false` transition on
    /// `is_connected`. Used to invalidate `trusted_firmware` if a
    /// disconnect happened after the trust was set. Populated at
    /// runtime, never serialized.
    pub last_disconnect_at: Option<Instant>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DevicePortMove {
    pub previous_port: String,
    pub port: String,
    pub serial_number: Option<String>,
}

impl DeviceState {
    pub fn is_available_for_exclusive(&self) -> bool {
        self.active_exclusive_lease().is_none()
    }

    pub fn active_exclusive_lease(&self) -> Option<&DeviceLease> {
        self.exclusive_lease
            .as_ref()
            .filter(|lease| lease.is_active())
    }

    pub fn monitor_count(&self) -> usize {
        self.monitor_leases.len()
    }

    pub fn has_tracked_serial_lease(&self) -> bool {
        self.active_exclusive_lease()
            .map(|lease| lease.track_serial)
            .unwrap_or(false)
            || self.monitor_leases.values().any(|lease| lease.track_serial)
    }
}

#[derive(Debug, Clone)]
struct DiscoveredDevice {
    port: String,
    device_id: String,
    description: String,
    vid: Option<u16>,
    pid: Option<u16>,
    vendor_name: Option<String>,
    product_name: Option<String>,
    is_cdc: Option<bool>,
    serial_number: Option<String>,
    port_health: fbuild_serial::ports::PortHealth,
    instance_id: Option<String>,
    parent_instance_id: Option<String>,
    location_paths: Vec<String>,
}

#[derive(Default)]
struct DeviceInventory {
    devices: HashMap<String, DeviceState>,
    lease_store: Option<LeaseStore>,
}

impl DeviceInventory {
    fn exclusive_holder(&self, port: &str, state: Option<&DeviceState>) -> Option<DeviceLease> {
        if let Some(state) = state {
            return state.active_exclusive_lease().cloned();
        }
        self.lease_store.as_ref()?.holder_at_last_known_port(port)
    }
}

/// Thread-safe device manager.
pub struct DeviceManager {
    inventory: Mutex<DeviceInventory>,
    /// `Instant` of the most recent successful [`Self::refresh_devices`]
    /// call. Used by [`Self::refresh_devices_if_stale`] to skip the
    /// OS-level port enumeration (~20–30 ms on Windows) when the
    /// enumeration cache is still fresh — the dominant cost on
    /// back-to-back warm deploys.
    last_refresh_at: Mutex<Option<Instant>>,
    recent_port_moves: Mutex<Vec<DevicePortMove>>,
    /// Per-port FIFO of workflows waiting for an exclusive lease to be
    /// released (opt-in bounded wait, FastLED/fbuild#1864).
    waiters: Mutex<HashMap<String, VecDeque<wait_queue::LeaseWaiter>>>,
    next_waiter_seq: AtomicU64,
    policy: policy::PolicyState,
}

impl Default for DeviceManager {
    fn default() -> Self {
        Self::new()
    }
}

impl DeviceManager {
    /// Restore exclusive reservations for the cache root owned by this daemon.
    pub(crate) async fn with_lease_store(path: &std::path::Path) -> std::io::Result<Self> {
        Ok(Self {
            inventory: Mutex::new(DeviceInventory {
                lease_store: Some(LeaseStore::open(path).await?),
                ..DeviceInventory::default()
            }),
            policy: policy::PolicyState::open(path)?,
            ..Self::new()
        })
    }

    pub fn new() -> Self {
        Self {
            inventory: Mutex::new(DeviceInventory::default()),
            last_refresh_at: Mutex::new(None),
            recent_port_moves: Mutex::new(Vec::new()),
            waiters: Mutex::new(HashMap::new()),
            next_waiter_seq: AtomicU64::new(0),
            policy: policy::PolicyState::default(),
        }
    }

    pub(crate) fn has_saved_exclusive_leases(&self) -> bool {
        self.inventory
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .lease_store
            .as_ref()
            .is_some_and(LeaseStore::has_active_leases)
    }

    fn now_unix() -> f64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs_f64()
    }

    /// Refresh the device inventory only if the last refresh is older
    /// than `max_age`. Returns `true` if a refresh actually ran.
    ///
    /// Called by the deploy handler with a small `max_age` (e.g. 2 s)
    /// so back-to-back warm deploys don't re-pay the OS port
    /// enumeration cost (~20–30 ms on Windows). The trust-cache
    /// invalidation logic still requires a refresh to have happened
    /// *recently enough* — we just don't need one on every deploy.
    pub fn refresh_devices_if_stale(&self, max_age: std::time::Duration) -> bool {
        {
            let last = self
                .last_refresh_at
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(t) = *last {
                if t.elapsed() < max_age {
                    return false;
                }
            }
        }
        self.refresh_devices();
        true
    }

    /// Refresh the device inventory from serial port enumeration.
    /// Preserves existing leases for devices that are still present.
    pub fn refresh_devices(&self) {
        let ports = match fbuild_serial::ports::available_ports() {
            Ok(p) => p,
            Err(e) => {
                tracing::warn!("failed to enumerate serial ports: {}", e);
                return;
            }
        };

        let discovered: Vec<DiscoveredDevice> = ports
            .into_iter()
            .map(|detected| {
                let port_health = detected.health.clone();
                let instance_id = detected.instance_id.clone();
                let parent_instance_id = detected.parent_instance_id.clone();
                let location_paths = detected.location_paths.clone();
                let port_info = detected.info;
                let (vid, pid, fallback_desc) = match &port_info.port_type {
                    serialport::SerialPortType::UsbPort(usb) => (
                        Some(usb.vid),
                        Some(usb.pid),
                        usb.product
                            .clone()
                            .unwrap_or_else(|| "USB Serial Device".to_string()),
                    ),
                    serialport::SerialPortType::BluetoothPort => {
                        (None, None, "Bluetooth Serial".to_string())
                    }
                    serialport::SerialPortType::PciPort => (None, None, "PCI Serial".to_string()),
                    serialport::SerialPortType::Unknown => (None, None, "Unknown".to_string()),
                };
                let is_cdc = match &port_info.port_type {
                    serialport::SerialPortType::UsbPort(_) => detect_is_cdc(&port_info.port_name),
                    _ => None,
                };
                // Resolve VID:PID → pretty (vendor, product) via the verified
                // FastLED/boards runtime cache. The resolver-derived
                // description wins over the (often blank or generic) string
                // returned by the OS-level enumerator. Bluetooth / PCI /
                // unknown ports keep their static fallback descriptor.
                let (vendor_name, product_name, description) = match (vid, pid) {
                    (Some(v), Some(p)) => {
                        let info = fbuild_core::usb::resolve(v, p);
                        let desc = format!("{} {}", info.vendor, info.product);
                        (Some(info.vendor), Some(info.product), desc)
                    }
                    _ => (None, None, fallback_desc),
                };
                let serial_number = match &port_info.port_type {
                    serialport::SerialPortType::UsbPort(usb) => usb.serial_number.clone(),
                    _ => None,
                };
                let device_id = vid
                    .map(|v| format!("{:04x}:{:04x}", v, pid.unwrap_or(0)))
                    .unwrap_or_else(|| port_info.port_name.clone());

                DiscoveredDevice {
                    port: port_info.port_name,
                    device_id,
                    description,
                    vid,
                    pid,
                    vendor_name,
                    product_name,
                    is_cdc,
                    serial_number,
                    port_health,
                    instance_id,
                    parent_instance_id,
                    location_paths,
                }
            })
            .collect();

        self.refresh_from_discovered(discovered);
        *self
            .last_refresh_at
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(Instant::now());
    }

    fn refresh_from_discovered(&self, discovered: Vec<DiscoveredDevice>) {
        let mut inventory = self.inventory.lock().unwrap_or_else(|e| e.into_inner());
        let DeviceInventory {
            devices,
            lease_store,
        } = &mut *inventory;
        let present_ports = discovered
            .iter()
            .map(|device| device.port.clone())
            .collect();
        self.refresh_inventory(devices, discovered, &present_ports);
        for state in devices.values_mut() {
            state.monitor_leases.retain(|_, lease| lease.is_active());
        }
        if let Some(store) = lease_store {
            let moves = store.restore(devices);
            let moves = moves.into_iter().filter(|movement| {
                if devices
                    .get(&movement.previous_port)
                    .is_some_and(|state| state.is_connected)
                {
                    return false;
                }
                if devices.get(&movement.previous_port).is_some_and(|state| {
                    !state.is_connected
                        && state.exclusive_lease.is_none()
                        && state.monitor_leases.is_empty()
                }) {
                    devices.remove(&movement.previous_port);
                }
                self.migrate_waiters(&movement.previous_port, &movement.port);
                true
            });
            self.recent_port_moves
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .extend(moves);
        }
    }

    #[expect(clippy::too_many_lines, reason = "baseline, zackees/ci.yml#229")]
    fn refresh_inventory(
        &self,
        devices: &mut HashMap<String, DeviceState>,
        discovered: Vec<DiscoveredDevice>,
        present_ports: &HashSet<String>,
    ) {
        let now = Self::now_unix();

        // Mark all devices as disconnected first. Track the previous
        // `is_connected` state so we can stamp `last_disconnect_at`
        // on the `true → false` edge *after* the re-enumeration pass
        // below re-flips surviving devices. The stamp lets
        // `trusted_firmware_hash` invalidate any trust that predates
        // a physical disconnect — see `TrustedFirmwareHash::set_at`.
        let mut was_connected: HashMap<String, bool> = HashMap::with_capacity(devices.len());
        for (key, state) in devices.iter_mut() {
            was_connected.insert(key.clone(), state.is_connected);
            state.is_connected = false;
        }

        // Update from discovered ports
        for device in discovered {
            let key = device.port.clone();
            if !devices.contains_key(&key) {
                if let Some(serial) = device.serial_number.as_deref() {
                    let moved_from = devices.iter().find_map(|(old_port, state)| {
                        (state.serial_number.as_deref() == Some(serial)
                            && !present_ports.contains(old_port)
                            && state.has_tracked_serial_lease())
                        .then(|| old_port.clone())
                    });
                    if let Some(old_port) = moved_from {
                        if let Some(mut state) = devices.remove(&old_port) {
                            let serial_number = device.serial_number.clone();
                            state.previous_port = Some(old_port);
                            state.port = key.clone();
                            state.is_connected = true;
                            state.last_seen_at = now;
                            state.description = device.description;
                            state.device_id = device.device_id;
                            state.vid = device.vid;
                            state.pid = device.pid;
                            state.vendor_name = device.vendor_name;
                            state.product_name = device.product_name;
                            state.is_cdc = device.is_cdc;
                            state.serial_number = device.serial_number;
                            state.port_health = device.port_health;
                            state.instance_id = device.instance_id;
                            state.parent_instance_id = device.parent_instance_id;
                            if !device.location_paths.is_empty() {
                                state.location_paths = device.location_paths;
                            }
                            if let Some(previous_port) = state.previous_port.clone() {
                                // Queued workflows follow the board to its new port.
                                self.migrate_waiters(&previous_port, &key);
                                self.recent_port_moves
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .push(DevicePortMove {
                                        previous_port,
                                        port: key.clone(),
                                        serial_number,
                                    });
                            }
                            devices.insert(key, state);
                            continue;
                        }
                    }
                }
            }

            let entry = devices.entry(key).or_insert_with(|| DeviceState {
                device_id: device.device_id.clone(),
                port: device.port.clone(),
                description: device.description.clone(),
                vid: device.vid,
                pid: device.pid,
                vendor_name: device.vendor_name.clone(),
                product_name: device.product_name.clone(),
                is_cdc: device.is_cdc,
                serial_number: device.serial_number.clone(),
                port_health: device.port_health.clone(),
                instance_id: device.instance_id.clone(),
                parent_instance_id: device.parent_instance_id.clone(),
                location_paths: device.location_paths.clone(),
                previous_port: None,
                exclusive_lease: None,
                monitor_leases: HashMap::new(),
                last_seen_at: now,
                is_connected: true,
                trusted_firmware: None,
                last_disconnect_at: None,
            });

            entry.is_connected = true;
            entry.last_seen_at = now;
            entry.description = device.description;
            entry.device_id = device.device_id;
            entry.vid = device.vid;
            entry.pid = device.pid;
            entry.vendor_name = device.vendor_name;
            entry.product_name = device.product_name;
            entry.is_cdc = device.is_cdc;
            entry.serial_number = device.serial_number;
            entry.port_health = device.port_health;
            entry.instance_id = device.instance_id;
            entry.parent_instance_id = device.parent_instance_id;
            if !device.location_paths.is_empty() {
                entry.location_paths = device.location_paths;
            }
        }

        // Stamp `last_disconnect_at` for every device that went from
        // `true → false` on this refresh (i.e. it was connected
        // before, but absent from this enumeration). Devices that
        // came back on this pass stay with `is_connected = true` and
        // don't get a fresh stamp.
        for (key, prev) in was_connected {
            if prev {
                if let Some(state) = devices.get_mut(&key) {
                    if !state.is_connected {
                        state.last_disconnect_at = Some(Instant::now());
                    }
                }
            }
        }
    }

    /// Get all devices.
    pub fn get_all_devices(&self) -> HashMap<String, DeviceState> {
        self.inventory
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .devices
            .clone()
    }

    pub fn take_recent_port_moves(&self) -> Vec<DevicePortMove> {
        let mut moves = self
            .recent_port_moves
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        std::mem::take(&mut *moves)
    }

    /// Get status for a specific device (by port name).
    pub fn get_device_status(&self, port: &str) -> Option<DeviceState> {
        self.inventory
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .devices
            .get(port)
            .cloned()
    }

    /// Admission check for a mutating operation on `port` (today: deploy and
    /// reset) against an explicit exclusive device lease.
    ///
    /// `lease_id` is the identity the caller presents: the id returned by
    /// [`Self::acquire_exclusive`]. `None` means the caller holds no lease,
    /// so any foreign exclusive lease refuses the operation. Read-only
    /// monitor leases never block admission.
    ///
    /// Under [`Self::requires_lease`] the caller must present the lease that
    /// reserves the port. Otherwise an unknown port is not an admission
    /// failure: the operation's own port resolution reports it. This keeps
    /// emulator and probe-only routes out of the device-lease path
    /// (FastLED/fbuild#1864).
    pub fn admit_operation(
        &self,
        port: &str,
        lease_id: Option<&str>,
    ) -> Result<(), DeviceLeaseError> {
        let inventory = self.inventory.lock().unwrap_or_else(|e| e.into_inner());
        let devices = &inventory.devices;
        let state = devices.get(port);
        if state.is_none_or(|state| !state.is_connected) {
            // A port that vanished because a tracked board re-enumerated is
            // *not* an unknown/emulator route: admitting the old name would
            // let a competitor operate while the lease sits on the new port.
            if let Some(target) = renumbered_target(devices, port) {
                return Err(DeviceLeaseError::PortRenumbered {
                    port: port.to_string(),
                    current_port: target.port.clone(),
                    holder: target.active_exclusive_lease().cloned().map(Box::new),
                });
            }
        }
        match inventory.exclusive_holder(port, state) {
            None if self.requires_lease() => Err(DeviceLeaseError::LeaseRequired {
                port: Some(port.to_string()),
            }),
            None => Ok(()),
            Some(holder) if Some(holder.lease_id.as_str()) == lease_id => Ok(()),
            Some(holder) => Err(DeviceLeaseError::ForeignLeaseHeld {
                port: port.to_string(),
                holder: Box::new(holder),
            }),
        }
    }

    /// Return the currently-trusted firmware hash for `port`, if any.
    ///
    /// Trust is valid only if:
    ///  1. [`DeviceState::trusted_firmware`] is `Some`, AND
    ///  2. The port is currently connected, AND
    ///  3. No disconnect has been observed since the hash was recorded
    ///     (i.e. [`DeviceState::last_disconnect_at`] is either `None`
    ///     or older than `trusted_firmware.set_at`).
    ///
    /// Returns `None` in every other case, so the deploy handler falls
    /// back to the regular `verify-flash` path on any doubt.
    pub fn trusted_firmware_hash(&self, port: &str) -> Option<[u8; 32]> {
        let inventory = self.inventory.lock().unwrap_or_else(|e| e.into_inner());
        let devices = &inventory.devices;
        let state = devices.get(port)?;
        if !state.is_connected {
            return None;
        }
        let trusted = state.trusted_firmware.as_ref()?;
        if let Some(disc) = state.last_disconnect_at {
            if disc > trusted.set_at {
                return None;
            }
        }
        Some(trusted.hash)
    }

    /// Record a newly-observed firmware hash for `port`, stamped
    /// with `Instant::now()`. Called after a successful write-flash
    /// *or* a successful verify-flash match — in both cases the
    /// daemon knows exactly what the device holds right now.
    ///
    /// Silently no-ops if the port isn't in the enumeration cache
    /// yet: the hash will be recorded on the next deploy once
    /// `refresh_devices` has picked the port up.
    pub fn set_trusted_firmware_hash(&self, port: &str, hash: [u8; 32]) {
        let mut inventory = self.inventory.lock().unwrap_or_else(|e| e.into_inner());
        let devices = &mut inventory.devices;
        if let Some(state) = devices.get_mut(port) {
            state.trusted_firmware = Some(TrustedFirmwareHash {
                hash,
                set_at: Instant::now(),
            });
        }
    }

    /// Drop any recorded trust for `port`. Called when a deploy
    /// fails part-way through — partial writes mean we can't say
    /// what's on the chip anymore.
    pub fn clear_trusted_firmware_hash(&self, port: &str) {
        let mut inventory = self.inventory.lock().unwrap_or_else(|e| e.into_inner());
        let devices = &mut inventory.devices;
        if let Some(state) = devices.get_mut(port) {
            state.trusted_firmware = None;
        }
    }

    /// Remove stale disconnected devices that have no leases.
    pub fn cleanup_stale_devices(&self) -> usize {
        let mut inventory = self.inventory.lock().unwrap_or_else(|e| e.into_inner());
        let devices = &mut inventory.devices;
        let stale: Vec<String> = devices
            .iter()
            .filter(|(_, s)| {
                !s.is_connected && s.is_available_for_exclusive() && s.monitor_leases.is_empty()
            })
            .map(|(k, _)| k.clone())
            .collect();
        let count = stale.len();
        for key in stale {
            devices.remove(&key);
        }
        count
    }

    /// An exclusive lease owned by the test process.
    #[cfg(test)]
    pub(crate) fn acquire_exclusive(
        &self,
        port: &str,
        client_id: &str,
        description: &str,
        track_serial: bool,
    ) -> Result<DeviceLease, DeviceLeaseError> {
        self.acquire_exclusive_for(
            port,
            ExclusiveGrant {
                client_id,
                description,
                track_serial,
                ttl_seconds: None,
                owner: LeaseOwner::this_process(),
            },
        )
    }

    #[cfg(test)]
    pub(crate) fn insert_test_device(&self, port: &str) {
        let mut inventory = self.inventory.lock().unwrap_or_else(|e| e.into_inner());
        let devices = &mut inventory.devices;
        devices.insert(
            port.to_string(),
            DeviceState {
                device_id: "1234:5678".to_string(),
                port: port.to_string(),
                description: "Test Device".to_string(),
                vid: Some(0x1234),
                pid: Some(0x5678),
                vendor_name: Some("Test Vendor".to_string()),
                product_name: Some("Test Device".to_string()),
                is_cdc: None,
                serial_number: Some("TEST-SERIAL".to_string()),
                port_health: fbuild_serial::ports::PortHealth::Unknown,
                instance_id: None,
                parent_instance_id: None,
                location_paths: Vec::new(),
                previous_port: None,
                exclusive_lease: None,
                monitor_leases: HashMap::new(),
                last_seen_at: Self::now_unix(),
                is_connected: true,
                trusted_firmware: None,
                last_disconnect_at: None,
            },
        );
    }
}

fn detect_is_cdc(port_name: &str) -> Option<bool> {
    match fbuild_serial::port_class::detect_port_kernel_class(port_name)? {
        fbuild_serial::port_class::PortKernelClass::CdcAcm => Some(true),
        fbuild_serial::port_class::PortKernelClass::UsbSerialBridge => Some(false),
    }
}

#[cfg(test)]
mod tests;
