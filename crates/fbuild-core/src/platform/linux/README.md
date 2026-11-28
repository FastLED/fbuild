# Linux implementation

Private Linux implementation details for `fbuild_core::platform`. Native types
must not escape through the neutral facade.

## Spawn helper (FastLED/fbuild#2209)

`spawn_helper.rs` (daemon side), `spawn_helper_server.rs` (the helper process)
and `spawn_helper_wire.rs` (the `SOCK_SEQPACKET` protocol) move contained
forks out of the daemon. Owner-death needs `setpgid` + `PR_SET_PDEATHSIG` in a
`pre_exec` hook, and any such hook makes std fork the whole multi-threaded
daemon. Images that call `enable_spawn_helper` start a small helper with
`posix_spawn` on the first contained spawn; the helper forks each child from
its own small address space, arms the child's group and parent-death signal,
reaps it, and reports pid and exit status back. The helper's own
parent-death signal ties it to a daemon thread that lives for the process.
When the helper is unavailable (not enabled, startup failed, it died, or a
request is too large for one message) `owner_thread.rs` forks in-process as
before; the owner thread now serves only that fallback.
