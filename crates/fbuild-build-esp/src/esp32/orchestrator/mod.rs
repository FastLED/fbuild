//! ESP32 build orchestrator — wires together config, packages, compiler, linker.
//!
//! Build phases:
//! 1. Parse platformio.ini
//! 2. Load board config (esp32dev/esp32c6/etc.)
//! 3. Load MCU config from embedded JSON
//! 4. Ensure ESP32 platform (pioarduino)
//! 5. Resolve + ensure ESP32 toolchain via metadata
//! 6. Ensure ESP32 framework (Arduino core + ESP-IDF SDK libs)
//! 7. Setup build directories
//! 8. Collect include paths: core + variant + SDK (305+) + user src
//! 9. Download + compile library dependencies
//! 10. Scan sources (sketch + core)
//! 11. Compile core sources
//! 12. Compile sketch sources
//! 13. Link (with linker scripts + SDK libs + library archives)
//! 14. Convert to .bin
//! 15. Copy bootloader.bin + partitions.bin
//! 16. Size reporting
//!
//! The orchestrator is split across sibling files in this directory to keep
//! each one under the 1000-LOC gate. `build.rs` contains the top-level
//! `impl BuildOrchestrator`; everything else is helper modules.

mod boot_artifacts;
mod boot_artifacts_cache;
mod build;
mod cdc;
mod compile_phases;
pub mod disk_requirements;
mod embed;
mod embed_stage;
mod esptool_generation_cache;
mod fingerprint;
mod framework_library_cache;
mod framework_libs;
pub(crate) mod helpers;
mod include_scope;
mod job_pool;
mod lib_archive_cache;
mod library_flags;
#[cfg(test)]
#[path = "library_flags_tests.rs"]
mod library_flags_tests;
mod local_libs;
mod packages;
mod prebuilt_core;
mod prefix_map;
mod shrink_link;
mod sketch_pch;

pub use packages::installed_framework;
pub use packages::resolve_deploy_esptool;
pub(crate) use packages::{downloadable_lib_deps, provision_esp32};

#[cfg(test)]
mod tests;

/// ESP32 platform build orchestrator.
pub struct Esp32Orchestrator;

pub use cdc::{cdc_on_boot_enabled, create, is_esp32_project, warn_if_cdc_on_boot};
