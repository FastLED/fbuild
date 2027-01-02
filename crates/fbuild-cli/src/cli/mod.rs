//! CLI argument types and dispatch.
//!
//! This module hosts the Clap-derived `Cli` / `Commands` / subaction enums,
//! the small helpers that wire argv into them, and the `async_main`
//! dispatcher that fans each parsed subcommand out to a handler in one of
//! the topic submodules.
//!
//! The split exists purely to keep every `.rs` file in this crate under the
//! 900 LOC ceiling enforced by the LOC gate — public behavior is preserved
//! byte-for-byte. Items remain reachable at `crate::cli::<submod>::<Item>`.

pub mod args;
mod bloat_budget;
pub mod bloat_diff;
mod bloat_dispatch;
pub mod bloat_lookup;
mod bloat_report_files;
pub mod bloat_retained;
mod bloat_symbol;
pub mod boards;
pub mod bringup;
pub mod build;
pub mod build_progress;
pub mod buildfs;
mod buildfs_esp8266;
mod buildfs_geometry;
mod buildfs_rp2040;
pub mod cache;
pub mod clang_tools;
pub mod clangd_config;
pub mod clean;
pub mod compile_many;
pub mod daemon_cmd;
pub mod debug;
mod debug_gdb;
pub mod deploy;
pub mod device;
mod device_admission;
pub mod dispatch;
pub mod doctor;
pub mod fqbn_build_cmd;
pub mod fqbn_cmd;
pub mod fqbn_link_cmd;
pub mod graph_cmd;
pub mod ide;
pub mod ide_debug;
pub mod install;
mod lease_owner;
pub mod libraries;
pub mod link;
pub mod lnk;
mod lnk_materialize;
pub mod map_source;
pub mod monitor_parse;
mod ota;
pub mod pio;
pub mod plotter;
pub mod port_doctor;
pub mod port_doctor_fix;
pub mod port_scan;
mod port_scan_usb_problems;
mod prebuilt_notice;
mod prebuilt_pack;
pub mod purge;
pub mod reset;
pub mod serial_probe;
pub mod show;
mod shrink_notice;
pub mod symbols_cmd;
mod symbols_metadata;

#[cfg(test)]
mod symbols_cppfilt_tests;
#[cfg(test)]
mod symbols_default_input_tests;
#[cfg(test)]
mod symbols_selfread_tests;
mod symbols_verbosity;
pub mod sync_cmd;
pub mod udev;
pub mod udev_install;
pub mod uploadfs;
pub mod uploadfs_rp2040;
// #1148 supplies the helper foundation; #1147 is deliberately its first
// production consumer once RP2040 deployment can emit a typed request.
#[allow(
    dead_code,
    reason = "USB recovery integration belongs exclusively to #1147"
)]
pub mod usb_recovery;
pub mod windows_long_paths;

#[cfg(test)]
mod tests;

// Single re-export so `main.rs` can write `cli::async_main()` without
// pulling in the dispatcher's submodule path. All other items stay
// addressable via `crate::cli::<submod>::<item>`.
pub use dispatch::async_main;
