# fbuild-serial

Centralized serial port I/O manager for the fbuild daemon. All serial access routes through this crate -- no OS-level port locks. Provides broadcast readers, exclusive writer access, deploy preemption protocol, and crash stack trace decoding.

## Key Types

- `SharedSerialManager` -- one-per-daemon manager: opens/closes ports, spawns background reader tasks, distributes output via broadcast channels, manages writer exclusivity
- `SerialSession` -- per-port state: serial handle, reader/writer tracking, output buffer, stop flag
- `PreemptionTracker` -- tracks which ports are preempted by deploy operations
- `CrashDecoder` -- state machine that intercepts ESP32 crash dumps and decodes them via `addr2line`
- `SerialClientMessage` / `SerialServerMessage` -- WebSocket protocol enums (attach, write, detach / attached, data, preempted, write_ack, error)
- `PortSessionInfo` -- snapshot of a serial session for status reporting

## Modules

- **manager** -- `SharedSerialManager`, port open/close with USB-CDC retry, read/write, preemption integration
- **session** -- `SerialSession` state struct
- **messages** -- Serde-tagged WebSocket message types matching the Python protocol
- **preemption** -- `PreemptionTracker` for deploy preemption lifecycle
- **crash_decoder** -- `CrashDecoder` for Xtensa/RISC-V crash dumps, `derive_addr2line_path`
- **ports** -- `DetectedPort`/`PortHealth` enumeration; Windows SetupAPI/CfgMgr32 problem-devnode diagnostics, Linux `sysfs` enrichment (see `sysfs_usb`)
- **sysfs_usb** -- platform-neutral Linux `/sys/bus/usb/devices` topology/health parsing (fixture-testable on any OS; FastLED/fbuild#1091)
- **usb_reacquire** -- find a board again after the one-shot PnP recovery helper: fresh scan, healthy records, bounded open probe (FastLED/fbuild#1152, #1331)

See `docs/architecture/serial.md` and `docs/architecture/deploy-preemption.md` for architecture details.
