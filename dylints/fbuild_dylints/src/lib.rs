//! The fbuild custom Dylint library.
//!
//! Every lint is a module of this one cdylib (FastLED/fbuild#2414) so Dylint
//! builds and links the `rustc_private` closure once, not once per lint. Each
//! module keeps its lint name, allowlist and README under `src/<lint>/`; the
//! `dylint_linting` `constituent` feature makes each module's `register_lints`
//! a plain function that [`register_lints`] below calls.

#![feature(rustc_private)]
#![feature(default_field_values)]

extern crate rustc_ast;
extern crate rustc_attr_ir;
extern crate rustc_errors;
extern crate rustc_hir;
extern crate rustc_lint;
extern crate rustc_lint_defs;
extern crate rustc_middle;
extern crate rustc_session;
extern crate rustc_span;

dylint_linting::dylint_library!();

mod attrs;
mod ban_bare_reqwest;
mod ban_deploy_tool_direct_invocation;
mod ban_direct_serialport;
mod ban_env_var_set_after_import;
mod ban_file_based_locks;
mod ban_manual_slash_normalize;
mod ban_poison_panic;
mod ban_print_in_production;
mod ban_process_exit_outside_main;
mod ban_raw_fbuild_path;
mod ban_raw_path_prefix_compare;
mod ban_raw_subprocess;
mod ban_runtime_new_outside_main;
mod ban_std_fs_canonicalize;
mod ban_std_fs_in_async;
mod ban_std_mpsc_in_async_reachable;
mod ban_std_pathbuf;
mod ban_std_sync_mutex_in_async;
mod ban_std_thread_sleep;
mod ban_tokio_fs_direct_import;
mod ban_tokio_mpsc_direct_import;
mod ban_unrooted_tempdir;
mod ban_unwrap_in_production;
mod cli_no_build_deploy_direct_use;
mod enforce_platform_boundary;
mod paths;
mod require_multi_thread_flavor_when_spawning;
mod require_oncelock_install_before_use;

#[unsafe(no_mangle)]
#[allow(clippy::no_mangle_with_rust_abi)]
pub fn register_lints(sess: &rustc_session::Session, lint_store: &mut rustc_lint::LintStore) {
    ban_bare_reqwest::register_lints(sess, lint_store);
    ban_deploy_tool_direct_invocation::register_lints(sess, lint_store);
    ban_direct_serialport::register_lints(sess, lint_store);
    ban_env_var_set_after_import::register_lints(sess, lint_store);
    ban_file_based_locks::register_lints(sess, lint_store);
    ban_manual_slash_normalize::register_lints(sess, lint_store);
    ban_poison_panic::register_lints(sess, lint_store);
    ban_print_in_production::register_lints(sess, lint_store);
    ban_process_exit_outside_main::register_lints(sess, lint_store);
    ban_raw_fbuild_path::register_lints(sess, lint_store);
    ban_raw_path_prefix_compare::register_lints(sess, lint_store);
    ban_raw_subprocess::register_lints(sess, lint_store);
    ban_runtime_new_outside_main::register_lints(sess, lint_store);
    ban_std_fs_canonicalize::register_lints(sess, lint_store);
    ban_std_fs_in_async::register_lints(sess, lint_store);
    ban_std_mpsc_in_async_reachable::register_lints(sess, lint_store);
    ban_std_pathbuf::register_lints(sess, lint_store);
    ban_std_sync_mutex_in_async::register_lints(sess, lint_store);
    ban_std_thread_sleep::register_lints(sess, lint_store);
    ban_tokio_fs_direct_import::register_lints(sess, lint_store);
    ban_tokio_mpsc_direct_import::register_lints(sess, lint_store);
    ban_unrooted_tempdir::register_lints(sess, lint_store);
    ban_unwrap_in_production::register_lints(sess, lint_store);
    cli_no_build_deploy_direct_use::register_lints(sess, lint_store);
    enforce_platform_boundary::register_lints(sess, lint_store);
    require_multi_thread_flavor_when_spawning::register_lints(sess, lint_store);
    require_oncelock_install_before_use::register_lints(sess, lint_store);
}
