//! HTTP/WebSocket daemon server for fbuild.
//!
//! Replaces the Python FastAPI daemon with an axum-based Rust server.
//! Maintains API compatibility: same endpoints, same JSON schemas.
//!
//! ## Endpoints
//!
//! Operations:
//! - POST /api/build
//! - POST /api/deploy
//! - POST /api/monitor
//! - POST /api/test-emu
//!
//! Management:
//! - GET  /health
//! - GET  /api/daemon/image-hash (loopback only; lazy restart verification)
//! - GET  /api/daemon/info
//! - POST /api/daemon/shutdown
//!
//! Devices:
//! - POST /api/devices/list
//! - GET  /api/devices/{port}/status
//! - POST /api/devices/{port}/lease
//! - POST /api/devices/{port}/admit
//! - GET, POST /api/devices/policy
//! - POST /api/devices/{port}/release
//! - POST /api/devices/{port}/preempt
//!
//! WebSocket:
//! - GET  /ws/serial-monitor
//! - GET  /ws/status
//! - GET  /ws/logs
//! - GET  /ws/monitor/{session_id}

pub mod broker;
pub mod context;
pub mod device_manager;
// The daemon entry point is a program entry point, so it lives under `src/bin/`
// where the two process-scope dylints (`ban_process_exit_outside_main`,
// `ban_env_var_set_after_import`) already exempt entry-point paths. It is NOT a
// binary target: cargo only auto-discovers `src/bin/*/main.rs`.
#[path = "bin/entry/mod.rs"]
pub mod entry;
pub mod handlers;
pub mod heap_profile;
pub mod link;
pub mod link_negotiation;
pub mod lock_models;
pub mod log_layer;
pub mod long_paths;
pub mod models;
pub mod shutdown;
pub mod startup;
pub mod status_manager;
pub mod watch_set_cache;
