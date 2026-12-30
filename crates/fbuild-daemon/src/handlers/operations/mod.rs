//! Build, deploy, and monitor operation handlers.
//!
//! This module is split into per-RPC submodules so each `.rs` file
//! stays under the 1000-LOC CI gate. The public API is unchanged:
//! callers still reach `build`, `deploy`, `monitor`, `reset`, and
//! `install_deps` through `crate::handlers::operations::*`.

mod build;
mod common;
mod compile_many;
mod deploy;
mod deploy_port;
mod deploy_port_wait;
mod deploy_teensy;
mod install_deps;
mod monitor;
mod ota;
mod recovery_request;
mod reset;

#[cfg(test)]
mod deploy_preemption_tests;
#[cfg(test)]
mod tests;

// Public HTTP handlers — these are wired up by `main.rs` and must
// keep their original paths (`crate::handlers::operations::<name>`).
pub use build::build;
pub use compile_many::compile_many;
pub use deploy::deploy;
pub use install_deps::install_deps;
pub use monitor::monitor;
pub use ota::{OtaRequest, deploy_ota};
pub use reset::reset;

// `pub(crate)` re-exports for sibling handler modules
// (`handlers::emulator` consumes these).
pub(crate) use common::{
    OperationGuard, parse_prebuilt_policy, parse_shrink_mode, qemu_extra_build_flags,
    resolve_env_platform, resolve_request_project_dir,
};
pub(crate) use monitor::{MonitorOutcome, MonitorState};
