mod cli;
mod daemon_client;
mod lib_select;
mod mcp;
mod multicall;
mod output;
mod sync;
mod update_check;

fn main() {
    // FastLED/fbuild#2392: this image also serves kernal-api's `posix_spawn`
    // helper for embedded zccache compiler launches, and must claim that role
    // before any thread exists (ahead of the stack trampoline below).
    fbuild_core::platform::process::run_embedded_compiler_spawn_helper_if_requested();
    // FastLED/fbuild#1742: this binary's commit stamp, installed before
    // anything (including the busybox daemon dispatch below) reads it.
    let _ = fbuild_core::build_id::STAMP.set(fbuild_core::build_stamp!());
    // FastLED/fbuild#2709: when `fbuild-daemon` is symlinked to `fbuild`,
    // `current_exe()` resolves here — handle the one-shot espflash worker
    // before argv[0] dispatch, stack trampoline, or tokio initialization.
    if let Some(code) = fbuild_daemon::entry::run_espflash_worker_if_requested() {
        std::process::exit(code);
    }
    // FastLED/fbuild#1851 — busybox-style argv[0] dispatch, first thing in the
    // process. A `fbuild-daemon` invocation runs the daemon from this image and
    // must not pay for the 8 MB stack trampoline, the dev-namespace hash, the
    // tokio runtime build, or clap's subcommand tree: `entry::run` starts the
    // heap profiler itself (its own #1361 ordering) and builds the runtime the
    // daemon has always used. Every other name falls through unchanged.
    if let Some(multicall::MulticallDispatch::Exit(code)) = multicall::maybe_dispatch() {
        std::process::exit(code);
    }

    // Trampoline through a larger-stack thread: Windows' default 1 MB main-thread
    // stack is not enough for clap's `--help` formatting across fbuild's full
    // subcommand tree on debug builds (would crash with STATUS_STACK_OVERFLOW
    // before parse_from even returns).
    let handle = std::thread::Builder::new()
        .name("fbuild-main".into())
        .stack_size(8 * 1024 * 1024)
        .spawn(async_main_entry)
        .expect("failed to spawn main thread");
    if handle.join().is_err() {
        std::process::exit(1);
    }
}

fn async_main_entry() {
    // APE (cosmocc) host tools: keep extracted loaders under fbuild's own cache.
    fbuild_core::platform::ape::set_default_cache_root(fbuild_paths::get_cache_root().join("ape"));
    // FastLED/fbuild#1285: derive the dev daemon-identity stamp once, at the
    // top level, and export the value so every child — including the spawned
    // daemon — inherits it instead of re-hashing per invocation. Official
    // (non-dev) invocations export nothing. A hash failure is reported and
    // otherwise ignored: dev builds must keep working.
    let repair_only = std::env::args().any(|arg| arg == "--fix-win" || arg == "--__fix-win-helper");
    match if repair_only {
        Ok(None)
    } else {
        fbuild_paths::dev_daemon_namespace::namespace_to_export()
    } {
        Ok(Some(namespace)) => unsafe {
            // SAFETY: single-threaded startup — before the tokio runtime or
            // any environment reader exists.
            std::env::set_var(
                fbuild_paths::dev_daemon_namespace::ZCCACHE_DAEMON_NAMESPACE_ENV,
                namespace,
            )
        },
        Ok(None) => {}
        Err(error) => crate::output::diagnostic(format!(
            "warning: failed to derive dev daemon-identity namespace: {error}"
        )),
    }

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("failed to build tokio runtime");
    rt.block_on(cli::async_main());
}
