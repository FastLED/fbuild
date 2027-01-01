//! One integration-test binary for this crate (zackees/ci.yml RUST-005):
//! each top-level `tests/*.rs` file links the crate's whole dependency
//! graph separately, so these modules share one link instead.

mod bloat_budget;
mod bloat_default_input;
mod bloat_esp32s3_end_to_end;
mod bloat_json_stdout;
mod bloat_lookup;
mod bloat_report_destinations;
mod bloat_sidecar_reuse;
mod bloat_stale_cppfilt;
mod build_stamp;
mod ci_command;
mod daemon_crash_recovery;
mod kernal_spawn_helper_role;
mod lib_select;
mod ota;
mod symbols_verbosity;
mod test_emu_exit_code;
mod windows_long_paths;
