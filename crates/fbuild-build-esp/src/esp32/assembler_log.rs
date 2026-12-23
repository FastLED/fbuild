//! The build-log line naming the assembler the ESP32 driver will run.
//!
//! Install acceptance proves the resolution
//! (`<prefix>gcc -print-prog-name=as`, refusing any answer outside the
//! toolchain) and then drops it, so a build that died on
//! `as: unrecognized option '--longcalls'` carried no path at all and the
//! failing CI job needed a second investigation (FastLED/fbuild#2556).
//! The orchestrator records the same answer before the first compile, so the
//! log that carries a failure also carries the reason.

use fbuild_core::BuildLog;
use fbuild_core::path::NormalizedPath;

use crate::build_output;

/// Record the assembler the driver resolves -- or why it could not.
///
/// The caller passes the toolchain's own `assembler_resolution()`, so this
/// module never guesses at a path: the line reads what the compiler answered.
pub(crate) fn record(
    resolution: fbuild_core::Result<NormalizedPath>,
    label: &str,
    build_log: &mut BuildLog,
) {
    match resolution {
        Ok(assembler) => {
            build_output::log_toolchain_assembler(build_log, label, assembler.as_path());
        }
        Err(error) => {
            tracing::warn!("ESP32 assembler unresolved: {error}");
            build_log.push(format!("Warning: ESP32 assembler unresolved: {error}"));
        }
    }
}

#[cfg(test)]
#[path = "assembler_log_tests.rs"]
mod tests;
