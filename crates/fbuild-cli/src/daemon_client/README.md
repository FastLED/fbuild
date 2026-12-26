# `daemon_client`

HTTP client + deserialization types the CLI uses to talk to the fbuild daemon.

- `types.rs` — request/response structs that mirror the daemon's JSON schemas (`crates/fbuild-daemon/src/models.rs`). Keep field-for-field compatible so deserialization stays forgiving via `#[serde(default)]`.
- `liveness.rs` — progress-based watchdog for long operations (build/deploy/test-emu/install-deps). Samples the daemon's `progress_seq` and keeps waiting while it advances; fails only after a stall window (default 600 s, `FBUILD_DAEMON_STALL_SECS`) scaled by load average per CPU, naming the stage that stalled.
- `restart_diag.rs` — evidence strings for the same-version daemon restart decision: which daemon image answered `/health`, which sibling binary the CLI compared it to, and a post-respawn check that flags a second launcher serving the port (FastLED/fbuild#1476).
- `spawn_watch.rs` — watches the daemon this CLI just spawned, not only its endpoint: once the child is gone and nothing answers, the attempt ends and the normal retry (0.5 s, then 2 s) starts the next daemon instead of spending the whole readiness budget on a port nobody owns (FastLED/fbuild#2640). A live child keeps the full budget, including the `starting` stretch.
- `startup_log.rs` — quotes the WARN/ERROR lines the daemon wrote to `daemon.log` during the CLI's spawn attempts into the "did not become healthy" error, so a startup failure names its cause (FastLED/fbuild#1627).
- Sibling `mod.rs` (one level up at `daemon_client.rs`) — HTTP transport, daemon lifecycle, retry logic.
