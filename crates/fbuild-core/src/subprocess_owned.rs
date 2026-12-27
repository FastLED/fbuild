//! A single command that must not outlive this process (FastLED/fbuild#2617).
//!
//! The daemon contains every child it starts. The CLI does not, because
//! containment moves a child into its own process group, where a program that
//! reads the terminal (`sudo`) would be stopped. A dialog reads no terminal,
//! so the CLI can ask for owner death on that one spawn.

use std::time::Duration;

use super::{
    ToolOutput, block_on_bounded, build_planned, outer_block_on_bound, process, spawn_built,
    spawn_err, wait_and_capture,
};
use crate::{FbuildError, Result};

/// [`super::run_command_blocking`] for a command the host kills if this
/// process dies first. Only Linux can tie a lone child to its owner; elsewhere
/// this is the plain spawn unless the process is contained.
///
/// Do not use it for a program that reads the terminal.
pub fn run_command_blocking_owned(args: &[&str], timeout: Duration) -> Result<ToolOutput> {
    if args.is_empty() {
        return Err(FbuildError::Other("empty command".to_string()));
    }
    // Linux delivers owner death when the forking *thread* exits. The bridge
    // thread forks here and then waits for the child, so it lives long enough.
    block_on_bounded(
        async {
            let mut built = build_planned(args, None, None, true, false)?;
            process::tie_to_owner(&mut built.cmd)?;
            let child = spawn_built(&mut built).map_err(|error| spawn_err(args, error))?;
            wait_and_capture(child, args, Some(timeout)).await
        },
        outer_block_on_bound(Some(timeout)),
    )
}
