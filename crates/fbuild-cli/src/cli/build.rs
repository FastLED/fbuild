//! `fbuild build` handler and a couple of path / browser helpers.

use super::args::{Cli, CliShrinkMode};
use crate::daemon_client::{self, BuildRequest, DaemonClient};
use crate::output;

/// Global build-policy flags captured from [`Cli`] before matching subcommands,
/// so `build`, `deploy`, and `test-emu` resolve and report `--shrink`/`--no-shrink`
/// and `--no-prebuilt-libs`/`--prebuilt-core` identically (FastLED/fbuild#2326).
#[derive(Clone, Copy, Debug)]
pub(super) struct GlobalBuildPolicies {
    pub shrink: Option<CliShrinkMode>,
    pub no_shrink: bool,
    pub no_prebuilt_libs: bool,
    pub prebuilt_core: bool,
}

impl GlobalBuildPolicies {
    pub(super) fn from_cli(cli: &Cli) -> Self {
        Self {
            shrink: cli.shrink,
            no_shrink: cli.no_shrink,
            no_prebuilt_libs: cli.no_prebuilt_libs,
            prebuilt_core: cli.prebuilt_core,
        }
    }

    pub(super) fn resolve_and_report(
        self,
        sub_shrink: Option<CliShrinkMode>,
        sub_no_shrink: bool,
        project_dir: &str,
        environment: Option<&str>,
        report: bool,
    ) -> (
        fbuild_build::shrink::ShrinkMode,
        fbuild_build::prebuilt::PrebuiltPolicy,
    ) {
        let shrink_mode = fbuild_build::shrink::resolve_explicit(
            self.shrink.map(fbuild_build::shrink::ShrinkMode::from),
            sub_shrink.map(fbuild_build::shrink::ShrinkMode::from),
            sub_no_shrink || self.no_shrink,
        );
        let prebuilt_policy =
            super::prebuilt_notice::resolve_from_cli(self.no_prebuilt_libs, self.prebuilt_core);
        if report {
            super::shrink_notice::report_build_shrink(project_dir, environment, shrink_mode);
            super::prebuilt_notice::report_build_prebuilt(prebuilt_policy);
        }
        (shrink_mode, prebuilt_policy)
    }
}

pub async fn open_in_browser(url: &str) -> fbuild_core::Result<()> {
    let args: Vec<&str> = if fbuild_core::platform::host::is_windows() {
        vec!["cmd", "/c", "start", "", url]
    } else if fbuild_core::platform::host::is_macos() {
        vec!["open", url]
    } else {
        vec!["xdg-open", url]
    };
    // FastLED/fbuild#810: cap the browser launcher at 10s — `start` / `open` /
    // `xdg-open` return effectively instantly in practice, but we shouldn't
    // let a wedged shell hang `--launch-browser` indefinitely.
    let output = fbuild_core::subprocess::run_command(
        &args,
        None,
        None,
        Some(std::time::Duration::from_secs(10)),
    )
    .await
    .map_err(|e| fbuild_core::FbuildError::Other(format!("failed to launch browser: {}", e)))?;

    if output.success() {
        Ok(())
    } else {
        Err(fbuild_core::FbuildError::Other(format!(
            "browser launcher exited with status {}",
            output.exit_code
        )))
    }
}

#[allow(clippy::too_many_arguments)]
pub async fn run_build(
    project_dir: String,
    environment: Option<String>,
    clean: bool,
    clean_all: bool,
    verbose: bool,
    jobs: Option<usize>,
    quick: bool,
    release: bool,
    dry_run: bool,
    target: Option<String>,
    symbol_analysis: Option<String>,
    no_timestamp: bool,
    output_dir: Option<String>,
    bloat_analysis: bool,
    shrink: fbuild_build::shrink::ShrinkMode,
    prebuilt_libs: fbuild_build::prebuilt::PrebuiltPolicy,
) -> fbuild_core::Result<Option<String>> {
    // FBUILD_PERF_LOG=1 enables coarse CLI-side timing (daemon handshake +
    // round-trip). Zero-overhead when unset.
    let perf_enabled = std::env::var("FBUILD_PERF_LOG").is_ok_and(|v| !v.is_empty() && v != "0");
    let cli_start = std::time::Instant::now();
    let handshake_start = std::time::Instant::now();
    daemon_client::ensure_daemon_running().await?;
    let handshake_elapsed = handshake_start.elapsed();

    // Dry-run: verify daemon starts and environment resolves, then exit
    if dry_run {
        let project_path = std::path::Path::new(&project_dir);
        let ini_path = project_path.join("platformio.ini");
        let config = fbuild_config::PlatformIOConfig::from_path(&ini_path)?;
        let env_name = environment
            .as_deref()
            .or_else(|| config.get_default_environment())
            .unwrap_or("default");
        output::result(format!("Environment: {}", env_name));
        output::result("Daemon is running. Dry-run complete.");
        return Ok(None);
    }

    let client = DaemonClient::new();
    daemon_client::warn_if_daemon_identity_mismatch(&client, &project_dir).await;
    if verbose {
        output::debug(daemon_client::runtime_diagnostic());
    }

    let profile = if release {
        Some("release".to_string())
    } else if quick {
        Some("quick".to_string())
    } else {
        None
    };
    let generate_compiledb = target.as_deref() == Some("compiledb");
    if generate_compiledb {
        let env_label = environment.as_deref().unwrap_or("default");
        output::progress(format!(
            "Generating compile_commands.json for environment: {}...",
            env_label
        ));
    }
    let (caller_pid, caller_cwd) = daemon_client::caller_info();
    let req = BuildRequest {
        build_dir_override: daemon_client::capture_build_root(&project_dir),
        project_dir: project_dir.clone(),
        environment,
        clean_build: clean || clean_all,
        clean_all,
        clean_only: false,
        verbose,
        jobs,
        profile,
        generate_compiledb,
        compiledb_only: generate_compiledb,
        request_id: None,
        caller_pid,
        caller_cwd,
        stream: true,
        symbol_analysis: symbol_analysis.is_some(),
        symbol_analysis_path: symbol_analysis.filter(|s| !s.is_empty()),
        no_timestamp,
        src_dir: daemon_client::capture_src_dir(),
        caller_path: std::env::var("PATH").ok(),
        output_dir,
        pio_env: daemon_client::capture_pio_env_for_project(&project_dir),
        bloat_analysis,
        shrink: Some(shrink.as_str().to_string()),
        prebuilt_libs: Some(prebuilt_libs.as_str().to_string()),
    };

    let stream_start = std::time::Instant::now();
    let resp = client.build_streaming(&req).await?;
    let stream_elapsed = stream_start.elapsed();
    if !resp.message.is_empty() {
        output::result(&resp.message);
    }
    if perf_enabled {
        let summary = format!(
            "[perf-log cli-build] daemon-handshake={} ms, server-roundtrip={} ms, total={} ms",
            handshake_elapsed.as_millis(),
            stream_elapsed.as_millis(),
            cli_start.elapsed().as_millis(),
        );
        tracing::info!(target: "fbuild_cli::perf_log", "{}", summary);
        output::debug(&summary);
    }
    if !resp.success {
        if !verbose {
            output::error(daemon_client::runtime_diagnostic());
        }
        std::process::exit(resp.exit_code);
    }
    if generate_compiledb {
        let db_path = std::path::Path::new(&project_dir).join("compile_commands.json");
        if db_path.exists() {
            output::result(format!(
                "compile_commands.json written to {}",
                db_path.display()
            ));
        }
    }
    Ok(resp.output_file)
}

/// Post-link bloat report for `fbuild build --bloat`.
///
/// Re-lands phase 5 of #434 (`build --bloat`, FastLED/fbuild#2654 / #441):
/// after a green link, run the public `fbuild bloat <input>` shorthand over
/// the project, so the report lands in the default destination #2751
/// introduced (`<project>/.fbuild/build/<env>/bloat-report/`).
///
/// Analyzer failures are a warning, never an error: the build already
/// succeeded and a missing `nm` must not turn a green build red.
pub async fn run_post_build_bloat(
    project_dir: &str,
    environment: Option<&str>,
) -> fbuild_core::Result<()> {
    let report = super::bloat_dispatch::run_bloat_report(
        Some(project_dir.to_string()),
        environment.map(str::to_string),
    );
    match report.await {
        Ok(()) => Ok(()),
        Err(e) => {
            output::warn(format!(
                "warning: post-build bloat report failed: {e} (the build itself succeeded)"
            ));
            Ok(())
        }
    }
}

/// Convert MSYS/Git-Bash paths (/c/Users/...) to native Windows paths and canonicalize.
pub async fn normalize_path(path: &str) -> fbuild_core::Result<String> {
    let converted = if fbuild_core::platform::host::is_windows() {
        // /c/foo → C:\foo
        let bytes = path.as_bytes();
        if bytes.len() >= 3
            && bytes[0] == b'/'
            && bytes[2] == b'/'
            && bytes[1].is_ascii_alphabetic()
        {
            let drive = (bytes[1] as char).to_ascii_uppercase();
            format!("{}:{}", drive, path[2..].replace('/', "\\"))
        } else {
            path.to_string()
        }
    } else {
        path.to_string()
    };
    let canon = fbuild_core::path::canonicalize_existing(&converted)
        .await
        .map_err(|e| {
            fbuild_core::FbuildError::Other(format!("cannot resolve path '{}': {}", path, e))
        })?;
    Ok(canon.as_path().to_string_lossy().to_string())
}

#[cfg(test)]
mod policy_tests {
    use super::*;
    use crate::cli::args::Commands;
    use clap::Parser;
    use fbuild_build::prebuilt::PrebuiltPolicy;
    use fbuild_build::shrink::ShrinkMode;

    #[test]
    fn deploy_resolves_subcommand_shrink_and_global_no_prebuilt_libs() {
        let cli = Cli::try_parse_from([
            "fbuild",
            "--no-prebuilt-libs",
            "deploy",
            "--shrink=printf",
            "tests/platform/esp32s3",
        ])
        .expect("deploy args must parse");
        let policies = GlobalBuildPolicies::from_cli(&cli);
        let Some(Commands::Deploy {
            shrink, no_shrink, ..
        }) = cli.command
        else {
            panic!("expected Commands::Deploy");
        };
        let (shrink_mode, prebuilt_policy) =
            policies.resolve_and_report(shrink, no_shrink, "tests/platform/esp32s3", None, false);
        assert_eq!(shrink_mode, ShrinkMode::Printf);
        assert_eq!(prebuilt_policy, PrebuiltPolicy::Disabled);
    }

    #[test]
    fn test_emu_resolves_subcommand_shrink_and_global_no_prebuilt_libs() {
        let cli = Cli::try_parse_from([
            "fbuild",
            "--no-prebuilt-libs",
            "test-emu",
            "--shrink=safe",
            "tests/platform/uno",
        ])
        .expect("test-emu args must parse");
        let policies = GlobalBuildPolicies::from_cli(&cli);
        let Some(Commands::TestEmu {
            shrink, no_shrink, ..
        }) = cli.command
        else {
            panic!("expected Commands::TestEmu");
        };
        let (shrink_mode, prebuilt_policy) =
            policies.resolve_and_report(shrink, no_shrink, "tests/platform/uno", None, false);
        assert_eq!(shrink_mode, ShrinkMode::Safe);
        assert_eq!(prebuilt_policy, PrebuiltPolicy::Disabled);
    }

    #[test]
    fn subcommand_no_shrink_overrides_global_shrink_for_deploy_and_test_emu() {
        let cli = Cli::try_parse_from([
            "fbuild",
            "--shrink=aggressive",
            "test-emu",
            "--no-shrink",
            "tests/platform/uno",
        ])
        .expect("args must parse");
        let policies = GlobalBuildPolicies::from_cli(&cli);
        let Some(Commands::TestEmu {
            shrink, no_shrink, ..
        }) = cli.command
        else {
            panic!("expected Commands::TestEmu");
        };
        let (shrink_mode, _) =
            policies.resolve_and_report(shrink, no_shrink, "tests/platform/uno", None, false);
        assert_eq!(shrink_mode, ShrinkMode::Off);
    }
}

#[cfg(test)]
#[path = "build_bloat_tests.rs"]
mod build_bloat_tests;
