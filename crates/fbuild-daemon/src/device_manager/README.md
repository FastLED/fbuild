# `device_manager/`

Sibling-directory submodules for `device_manager.rs`:

- `leases.rs` -- acquire, release and preempt, serialized by the inventory mutex
- `owner.rs` -- `LeaseOwner`: the process and directory a lease belongs to, and
  the rule that a lease ends when that process exits (FastLED/fbuild#2817)
- `policy.rs` -- the opt-in rule that a board may only be used under a lease
- `lease_store.rs` -- the exclusive-lease snapshot that survives a daemon restart
- `wait_queue.rs` -- opt-in FIFO wait for a reserved board
- `tests.rs`, `owner_tests.rs`, `restart_tests.rs` -- unit tests

When growing this module, prefer adding cohesive submodules here (per
the `foo.rs → foo/<sub>.rs` split convention in the root `CLAUDE.md`)
over letting the parent file balloon back over the limit.
