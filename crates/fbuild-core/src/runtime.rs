//! Runtime bridge: the tokio runtimes that sync entry points block on.
//!
//! FastLED/fbuild#844 (bridge sweep). Async code awaits, and code already
//! inside a runtime uses its `Handle`. What is left is sync code with no
//! ambient runtime, which gets one here. The matching
//! `ban_runtime_new_outside_main` dylint forbids building runtimes elsewhere.

use std::io;
use std::sync::OnceLock;

use tokio::runtime::{Builder, Runtime};

/// A current-thread runtime for a single blocking call.
pub fn one_shot() -> io::Result<Runtime> {
    Builder::new_current_thread().enable_all().build()
}

/// The process-wide multi-thread runtime for sync bridges that run many times
/// per build; building one per call would respawn its worker threads each time.
pub fn shared() -> io::Result<&'static Runtime> {
    static RUNTIME: OnceLock<Runtime> = OnceLock::new();
    if let Some(runtime) = RUNTIME.get() {
        return Ok(runtime);
    }
    let runtime = Runtime::new()?;
    // If another thread won the race, ours is dropped and theirs is used.
    Ok(RUNTIME.get_or_init(|| runtime))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_shot_drives_timers() {
        // `sleep` needs a runtime context when it is created, not only polled.
        one_shot()
            .unwrap()
            .block_on(async { tokio::time::sleep(std::time::Duration::from_millis(1)).await });
    }

    #[test]
    fn shared_is_one_runtime_across_threads() {
        let here: *const Runtime = shared().unwrap();
        let there = std::thread::spawn(|| std::ptr::from_ref(shared().unwrap()) as usize);
        assert_eq!(here as usize, there.join().unwrap());
    }
}
