//! Top-level async dispatcher: parse argv, set up tracing + Ctrl+C, then
//! fan out to per-subcommand handlers in the topic modules.

use std::path::Path;

use crate::{daemon_client, lib_select, mcp, output, update_check};

use super::args::{BloatCmd, Cli, Commands, IdeAction, resolve_project_dir, rewrite_args};
use super::bloat_lookup::run_bloat_lookup;
use super::boards::run_boards;
use super::bringup::run_bringup;
use super::build::{GlobalBuildPolicies, run_build};
use super::build_progress::run_build_progress;
use super::cache::run_cache;
use super::clang_tools::{run_clang_tool, run_iwyu};
use super::clangd_config::run_clangd_config;
use super::clean::run_clean;
use super::compile_many::{
    CompileManyArgs, build_ci_pio_env, normalize_ci_sketches, run_compile_many,
};
use super::daemon_cmd::run_daemon;
use super::debug::run_debug;
use super::deploy::{run_deploy, run_monitor, run_test_emu};
use super::device::run_device;
use super::doctor::run_doctor;
use super::fqbn_build_cmd::{BuildRunCli, run as run_fqbn_build};
use super::fqbn_cmd::{
    CompileQuery, FqbnInstall, FqbnQuery, run as run_fqbn, run_install as run_fqbn_install,
    run_sources as run_fqbn_sources,
};
use super::fqbn_link_cmd::{BuildCli, run_steps as run_fqbn_steps};
use super::graph_cmd::run_bloat_graph;
use super::ide::{run_ide, run_ide_select};
use super::libraries::run_libraries;
use super::lnk::run_lnk;
use super::monitor_parse::parse_monitor_flags;
use super::pio::{pio_build, pio_deploy, pio_monitor};
use super::plotter::run_plotter;
use super::port_scan::run_port;
use super::prebuilt_pack::{PackArgs, run_prebuilt_pack};
use super::purge::{run_purge, run_purge_gc};
use super::reset::run_reset;
use super::serial_probe::run_serial;
use super::show::run_show;
use super::symbols_cmd::run_symbols;
use super::sync_cmd::run_sync_cmd;
use super::usb_recovery::run_hidden_helper;

/// Parse argv, naming the stamped build id in the long `--version` output
/// (FastLED/fbuild#1742).
///
/// `-V` keeps printing the bare workspace version, so scripts that parse it are
/// unaffected; only the long form gains the `+git.<commit>` build metadata.
/// The value is attached here rather than through a `#[command(version)]`
/// literal because it is computed by `fbuild-core`'s build script.
fn parse_cli<I, T>(args: I) -> Cli
where
    I: IntoIterator<Item = T>,
    T: Into<std::ffi::OsString> + Clone,
{
    use clap::{CommandFactory, FromArgMatches};
    // clap's `long_version` borrows for the process lifetime and the workspace
    // does not enable clap's `string` feature, so the computed id is leaked
    // instead of widening a dependency feature for one startup string.
    let long_version: &'static str =
        Box::leak(fbuild_core::build_id::long_version().into_boxed_str());
    let matches = Cli::command()
        .long_version(long_version)
        .get_matches_from(args);
    match Cli::from_arg_matches(&matches) {
        Ok(cli) => cli,
        Err(error) => error.exit(),
    }
}

#[expect(
    clippy::cognitive_complexity,
    clippy::too_many_lines,
    reason = "baseline, zackees/ci.yml#229"
)]
pub async fn async_main() {
    let cli = parse_cli(rewrite_args());

    if cli.fix_win_helper {
        if let Err(error) = super::windows_long_paths::run_helper() {
            output::diagnostic(error);
            std::process::exit(1);
        }
        return;
    }
    if cli.fix_win {
        if let Err(error) = super::windows_long_paths::run_fix_win().await {
            output::diagnostic(error);
            std::process::exit(1);
        }
        return;
    }

    // This must remain before tracing, environment capture, update checks, or
    // any daemon client call. The elevated helper is a one-shot PnP process,
    // never an alternate daemon host. FastLED/fbuild#1148.
    if let Some(Commands::UsbRecoveryHelper { request, result }) = &cli.command {
        if let Err(error) = run_hidden_helper(Path::new(request), Path::new(result)) {
            eprintln!("USB recovery helper failed: {error}");
            std::process::exit(1);
        }
        return;
    }

    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .init();

    match super::windows_long_paths::prepare(&cli).await {
        Ok(Some(code)) => std::process::exit(code),
        Ok(None) => {}
        Err(error) => {
            output::diagnostic(error);
            std::process::exit(1);
        }
    }

    // Scan caller's environment for `PLATFORMIO_*` vars and warn about any
    // that fbuild does not act on, so users aren't bitten by silent
    // mis-builds. The captured map is forwarded to the daemon per request.
    let pio_env = daemon_client::capture_pio_env();
    for var in fbuild_config::scan_unsupported(&pio_env) {
        tracing::warn!("{} is set but not supported by fbuild (ignored)", var);
    }
    for var in fbuild_config::scan_warn_only(&pio_env) {
        tracing::warn!("{} is set but fbuild does not act on it", var);
    }

    // Handle Ctrl+C with exit code 130 (standard POSIX SIGINT behavior, matches Python).
    // Tokio's cross-platform signal driver avoids pulling the Objective-C runtime
    // through ctrlc -> dispatch2 -> objc2 into the macOS CLI binary
    // (FastLED/fbuild#1024).
    tokio::spawn(async {
        if tokio::signal::ctrl_c().await.is_ok() {
            output::warn("Interrupted");
            std::process::exit(130);
        }
    });

    // Notify when running in dev mode (matches Python behavior)
    if std::env::var("FBUILD_DEV_MODE").is_ok_and(|v| v == "1") {
        output::progress(format!(
            "FBUILD_DEV_MODE=1 (dev mode: port {}, {})",
            fbuild_paths::get_daemon_port(),
            fbuild_paths::get_fbuild_root().display()
        ));
    }

    // FastLED/fbuild#626 Phase 1: passive update check. Kick it off in
    // the background so the network round-trip (~200 ms hot cache, up to
    // 3 s cold) doesn't gate the command that follows. The task detaches;
    // when it completes it prints a single stderr line if a newer stable
    // release is available. Network failures are swallowed. Fully
    // suppressed by `--no-update-check`, `FBUILD_NO_UPDATE_CHECK=1`, or
    // any CI marker (`CI=true` etc.).
    let update_check_opts = update_check::CheckOptions {
        no_update_check: cli.no_update_check,
    };
    tokio::spawn(async move {
        update_check::run_passive_check(env!("CARGO_PKG_VERSION"), &update_check_opts).await;
    });

    // Extract top-level project_dir and build-policy flags before matching
    // (since match partially moves cli)
    let top_level_project_dir = cli.project_dir.clone();
    let global_policies = GlobalBuildPolicies::from_cli(&cli);

    let result = match cli.command {
        Some(Commands::Symbols {
            input,
            map,
            nm,
            cppfilt,
            build_info,
            json,
            output_dir,
            top,
            no_graph,
            graph_top,
            graph_min_bytes,
            graph_depth,
            graph_fan_out,
            graph_collapse_archive,
            graph_exclude_archive,
        }) => {
            run_symbols(
                input,
                map,
                nm,
                cppfilt,
                build_info,
                json,
                output_dir,
                top,
                no_graph,
                graph_top,
                graph_min_bytes,
                graph_depth,
                graph_fan_out,
                graph_collapse_archive,
                graph_exclude_archive,
            )
            .await
        }
        Some(Commands::Bloat { cmd }) => match cmd {
            BloatCmd::Graph {
                input,
                symbol,
                map,
                nm,
                cppfilt,
                build_info,
                output,
                depth,
                fan_out,
                max_depth,
                collapse_archive,
                exclude_archive,
            } => {
                run_bloat_graph(
                    input,
                    symbol,
                    map,
                    nm,
                    cppfilt,
                    build_info,
                    output,
                    depth,
                    fan_out,
                    max_depth,
                    collapse_archive,
                    exclude_archive,
                )
                .await
            }
            BloatCmd::Lookup {
                input,
                symbol,
                symbol_mangled,
                json,
                map,
                nm,
                cppfilt,
                build_info,
            } => {
                run_bloat_lookup(
                    input,
                    symbol,
                    symbol_mangled,
                    json,
                    map,
                    nm,
                    cppfilt,
                    build_info,
                )
                .await
            }
        },
        Some(Commands::Build {
            project_dir,
            environment,
            clean,
            clean_all,
            verbose,
            jobs,
            quick,
            release,
            platformio,
            dry_run,
            target,
            symbol_analysis,
            no_timestamp,
            output_dir,
            shrink,
            no_shrink,
            bloat_analysis,
        }) => {
            let project_dir = resolve_project_dir(project_dir, &top_level_project_dir);
            let (shrink_mode, prebuilt_policy) = global_policies.resolve_and_report(
                shrink,
                no_shrink,
                &project_dir,
                environment.as_deref(),
                true,
            );
            if platformio {
                pio_build(
                    &project_dir,
                    environment.as_deref(),
                    clean || clean_all,
                    verbose,
                )
                .await
            } else {
                run_build(
                    project_dir,
                    environment,
                    clean,
                    clean_all,
                    verbose,
                    jobs,
                    quick,
                    release,
                    dry_run,
                    target,
                    symbol_analysis,
                    no_timestamp,
                    output_dir,
                    bloat_analysis,
                    shrink_mode,
                    prebuilt_policy,
                )
                .await
                .map(|_| ())
            }
        }
        Some(Commands::Deploy {
            ota,
            ota_user,
            ota_password_stdin,
            project_dir,
            environment,
            port,
            lease_id,
            lease_wait,
            protocol,
            transport,
            clean,
            clean_all,
            monitor,
            verbose,
            platformio,
            timeout,
            halt_on_error,
            halt_on_success,
            expect,
            no_timestamp,
            skip_build,
            qemu,
            qemu_timeout,
            baud_rate,
            no_probe_rs,
            skip_flash_size_preflight,
            to,
            emulator,
            target,
            output_dir,
            shrink,
            no_shrink,
            admin,
            no_admin,
        }) => {
            let project_dir = resolve_project_dir(project_dir, &top_level_project_dir);
            let (shrink_mode, prebuilt_policy) = global_policies.resolve_and_report(
                shrink,
                no_shrink,
                &project_dir,
                environment.as_deref(),
                !skip_build,
            );
            if let Some(url) = ota {
                async {
                    let device = super::ota::connect(&url, ota_user, ota_password_stdin).await?;
                    let image = if skip_build {
                        fbuild_deploy::ota::existing_image(
                            Path::new(&project_dir),
                            environment.as_deref(),
                        )?
                    } else {
                        run_build(
                            project_dir,
                            environment,
                            clean,
                            clean_all,
                            verbose,
                            None,
                            false,
                            true,
                            false,
                            None,
                            None,
                            no_timestamp,
                            None,
                            false,
                            shrink_mode,
                            prebuilt_policy,
                        )
                        .await?
                        .ok_or_else(|| {
                            fbuild_core::FbuildError::Other(
                                "Build returned no OTA application".into(),
                            )
                        })?
                        .into()
                    };
                    super::ota::upload(device, image).await
                }
                .await
            } else if platformio {
                pio_deploy(
                    &project_dir,
                    environment.as_deref(),
                    port.as_deref(),
                    clean || clean_all,
                    verbose,
                )
                .await
            } else {
                let monitor_after = monitor.is_some();
                let parsed = monitor
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .map(parse_monitor_flags)
                    .unwrap_or_default();
                run_deploy(
                    project_dir,
                    environment,
                    port,
                    lease_id,
                    lease_wait,
                    protocol,
                    transport,
                    clean,
                    clean_all,
                    monitor_after,
                    verbose,
                    timeout.or(parsed.timeout),
                    halt_on_error.or(parsed.halt_on_error),
                    halt_on_success.or(parsed.halt_on_success),
                    expect.or(parsed.expect),
                    no_timestamp,
                    skip_build,
                    qemu,
                    qemu_timeout,
                    baud_rate,
                    no_probe_rs,
                    skip_flash_size_preflight,
                    to,
                    emulator,
                    target,
                    output_dir,
                    if admin {
                        fbuild_core::usb::UsbRecoveryPolicy::AllowAdmin
                    } else if no_admin {
                        fbuild_core::usb::UsbRecoveryPolicy::DenyAdmin
                    } else {
                        fbuild_core::usb::UsbRecoveryPolicy::Default
                    },
                    shrink_mode,
                    prebuilt_policy,
                )
                .await
            }
        }
        Some(Commands::Clean {
            scope,
            project_dir,
            environment,
            quick,
            release,
        }) => {
            let project_dir = resolve_project_dir(project_dir, &top_level_project_dir);
            run_clean(project_dir, environment, scope, quick, release).await
        }
        Some(Commands::Monitor {
            project_dir,
            environment,
            port,
            baud_rate,
            verbose: _,
            platformio,
            timeout,
            halt_on_error,
            halt_on_success,
            expect,
            no_timestamp,
            lease_id,
        }) => {
            let project_dir = resolve_project_dir(project_dir, &top_level_project_dir);
            if platformio {
                pio_monitor(
                    &project_dir,
                    environment.as_deref(),
                    port.as_deref(),
                    baud_rate,
                )
                .await
            } else {
                run_monitor(
                    project_dir,
                    environment,
                    port,
                    baud_rate,
                    timeout,
                    halt_on_error,
                    halt_on_success,
                    expect,
                    no_timestamp,
                    lease_id,
                )
                .await
            }
        }
        Some(Commands::Reset {
            project_dir,
            environment,
            port,
            verbose,
            lease_id,
        }) => run_reset(project_dir, environment, port, lease_id, verbose).await,
        Some(Commands::PrebuiltPack {
            objects,
            out,
            vendor,
            product,
            channel,
            reference,
            chip,
            framework,
            fingerprint,
            units,
            arch,
            abi,
            base_url,
            min_client_version,
        }) => run_prebuilt_pack(PackArgs {
            objects,
            out,
            vendor,
            product,
            channel,
            reference,
            chip,
            framework,
            fingerprint,
            units,
            arch,
            abi,
            base_url,
            min_client_version,
        }),
        Some(Commands::Purge {
            target,
            dry_run,
            project_dir,
            gc,
        }) => {
            if gc {
                run_purge_gc().await
            } else {
                run_purge(target, dry_run, project_dir)
            }
        }
        Some(Commands::Sync {
            project_dir,
            environment,
            yes,
            locked,
            check,
            dry_run,
            upgrade,
            upgrade_package,
        }) => {
            let code = run_sync_cmd(
                Some(fbuild_core::path::NormalizedPath::new(project_dir)),
                environment,
                yes,
                locked,
                check,
                dry_run,
                upgrade,
                upgrade_package,
            )
            .await;
            if code == 0 {
                Ok(())
            } else {
                std::process::exit(code);
            }
        }
        Some(Commands::Install {
            project_dir,
            environments,
            all_envs,
            check,
            dry_run,
            json,
            jobs,
        }) => {
            super::install::run_install(super::install::InstallArgs {
                project_dir: resolve_project_dir(project_dir, &top_level_project_dir),
                environments,
                all_envs,
                check,
                dry_run,
                json,
                jobs,
            })
            .await
        }
        Some(Commands::Daemon { action }) => run_daemon(action).await,
        Some(Commands::Show {
            target,
            no_follow,
            lines,
        }) => run_show(&target, !no_follow, lines),
        Some(Commands::Device { action }) => run_device(action).await,
        Some(Commands::Mcp) => {
            let code = mcp::run_mcp_server().await;
            if code == 0 {
                Ok(())
            } else {
                Err(fbuild_core::FbuildError::BuildFailed(
                    "MCP server exited with error".to_string(),
                ))
            }
        }
        Some(Commands::ClangTidy {
            project_dir,
            environment,
            verbose,
        }) => {
            let project_dir = resolve_project_dir(project_dir, &top_level_project_dir);
            run_clang_tool(
                fbuild_packages::toolchain::ClangComponentKind::ClangExtra,
                "clang-tidy",
                project_dir,
                environment,
                verbose,
                &[],
            )
            .await
        }
        Some(Commands::Iwyu {
            project_dir,
            environment,
            verbose,
        }) => {
            let project_dir = resolve_project_dir(project_dir, &top_level_project_dir);
            run_iwyu(project_dir, environment, verbose).await
        }
        Some(Commands::ClangdConfig {
            project_dir,
            environment,
            verbose,
            editor,
            refresh,
        }) => {
            let project_dir = resolve_project_dir(project_dir, &top_level_project_dir);
            run_clangd_config(project_dir, environment, verbose, editor, refresh).await
        }
        Some(Commands::Ide {
            project_dir,
            environment,
            no_launch,
            action,
        }) => match action {
            Some(IdeAction::Select {
                project_dir: select_project_dir,
                environment: select_environment,
            }) => {
                let project_dir =
                    resolve_project_dir(select_project_dir.or(project_dir), &top_level_project_dir);
                run_ide_select(project_dir, select_environment.or(environment)).await
            }
            None => {
                let project_dir = resolve_project_dir(project_dir, &top_level_project_dir);
                run_ide(project_dir, environment, no_launch).await
            }
        },
        Some(Commands::Debug {
            project_dir,
            environment,
            no_flash,
            port,
        }) => {
            let project_dir = resolve_project_dir(project_dir, &top_level_project_dir);
            run_debug(project_dir, environment, no_flash, port).await
        }
        Some(Commands::Plotter { port }) => run_plotter(port).await,
        Some(Commands::BuildProgress) => run_build_progress().await,
        Some(Commands::Boards) => run_boards().await,
        Some(Commands::Libraries {
            project_dir,
            environment,
        }) => {
            let project_dir = resolve_project_dir(project_dir, &top_level_project_dir);
            run_libraries(project_dir, environment).await
        }
        Some(Commands::TestEmu {
            project_dir,
            environment,
            verbose,
            shrink,
            no_shrink,
            timeout,
            halt_on_error,
            halt_on_success,
            expect,
            no_timestamp,
            emulator,
        }) => {
            let project_dir = resolve_project_dir(project_dir, &top_level_project_dir);
            let (shrink_mode, prebuilt_policy) = global_policies.resolve_and_report(
                shrink,
                no_shrink,
                &project_dir,
                environment.as_deref(),
                true,
            );
            run_test_emu(
                project_dir,
                environment,
                verbose,
                timeout,
                halt_on_error,
                halt_on_success,
                expect,
                no_timestamp,
                emulator,
                shrink_mode,
                prebuilt_policy,
            )
            .await
        }
        Some(Commands::ClangQuery {
            project_dir,
            environment,
            verbose,
            matcher,
        }) => {
            let project_dir = resolve_project_dir(project_dir, &top_level_project_dir);
            let extra: Vec<String> = matcher
                .map(|m| vec!["-c".to_string(), m])
                .unwrap_or_default();
            let extra_refs: Vec<&str> = extra.iter().map(|s| s.as_str()).collect();
            run_clang_tool(
                fbuild_packages::toolchain::ClangComponentKind::ClangExtra,
                "clang-query",
                project_dir,
                environment,
                verbose,
                &extra_refs,
            )
            .await
        }
        Some(Commands::Fqbn {
            fqbn,
            version,
            arduino_data_dir,
            json,
            install,
            package_index,
            recipe,
            prop,
            compile,
            object,
            archive,
            link,
            core_archive,
            objcopy,
            upload,
            port,
            protocol,
            upload_verbose,
            include,
            run,
            sources,
            sketch,
            library_root,
            build,
        }) => {
            if install {
                let index = package_index.as_deref().unwrap_or_default();
                let request = FqbnInstall {
                    raw: &fqbn,
                    version: version.as_deref(),
                    data_dir: arduino_data_dir.as_deref(),
                    index,
                    json,
                };
                std::process::exit(run_fqbn_install(&request).await);
            }
            let query = FqbnQuery {
                raw: &fqbn,
                version: version.as_deref(),
                data_dir: arduino_data_dir.as_deref(),
                json,
                recipe: recipe.as_deref(),
                props: &prop,
                sketch: sketch.as_deref(),
                library_roots: &library_root,
            };
            if sources {
                std::process::exit(run_fqbn_sources(&query));
            }
            if let Some(build_dir) = build.as_deref() {
                std::process::exit(run_fqbn_build(&query, &BuildRunCli { build_dir }));
            }
            if archive.is_some() || link.is_some() || objcopy.is_some() || upload.is_some() {
                // Only the archiving and linking steps consume objects; the
                // objcopy step reads the ELF the link wrote.
                if (archive.is_some() || link.is_some()) && object.is_empty() {
                    eprintln!(
                        "fqbn: {} needs at least one --object (the files to archive or link)",
                        if link.is_some() {
                            "--link"
                        } else {
                            "--archive"
                        }
                    );
                    std::process::exit(2);
                }
                let cli = BuildCli {
                    objects: &object,
                    archive: archive.as_deref(),
                    link: link.as_deref(),
                    core_archive: core_archive.as_deref(),
                    objcopy: objcopy.as_deref(),
                    upload: upload.as_deref(),
                    port: port.as_deref(),
                    protocol: protocol.as_deref(),
                    upload_verbose,
                    run,
                };
                std::process::exit(run_fqbn_steps(&query, &cli));
            }
            if run && compile.is_none() {
                eprintln!(
                    "fqbn: --run needs a step to run (--compile, --archive, --link, --objcopy or --upload)"
                );
                std::process::exit(2);
            }
            if compile.is_some() && object.len() > 1 {
                eprintln!(
                    "fqbn: --compile takes one --object (got {}); use --archive/--link for many",
                    object.len()
                );
                std::process::exit(2);
            }
            let plan = compile.as_deref().map(|source| CompileQuery {
                source,
                object: object.first().map(String::as_str).unwrap_or_default(),
                includes: &include,
                run,
            });
            std::process::exit(run_fqbn(&query, plan.as_ref()));
        }
        Some(Commands::Lnk { action }) => run_lnk(action, &top_level_project_dir).await,
        Some(Commands::Buildfs(args)) => {
            let project_dir = resolve_project_dir(args.project_dir.clone(), &top_level_project_dir);
            super::buildfs::run(args, std::path::Path::new(&project_dir)).await
        }
        Some(Commands::Uploadfs(args)) => {
            let project_dir = resolve_project_dir(args.project_dir.clone(), &top_level_project_dir);
            super::uploadfs::run(args, std::path::Path::new(&project_dir)).await
        }
        Some(Commands::LibSelect {
            project_dir,
            environment,
            explain,
            json,
        }) => {
            let project_dir = resolve_project_dir(project_dir, &top_level_project_dir);
            let exit = lib_select::run(
                std::path::Path::new(&project_dir),
                environment.as_deref(),
                explain,
                json,
            );
            std::process::exit(exit);
        }
        Some(Commands::CompileMany {
            board,
            framework_jobs,
            sketch_jobs,
            quick,
            release,
            verbose,
            diag_stage2,
            sketches,
        }) => {
            run_compile_many(CompileManyArgs {
                board,
                framework_jobs,
                sketch_jobs,
                quick,
                release,
                verbose,
                diag_stage2,
                sketches,
                pio_env: std::collections::HashMap::new(),
            })
            .await
        }
        Some(Commands::Ci {
            board,
            libs,
            project_conf,
            shrink: _,
            no_shrink: _,
            keep_build_dir: _keep_build_dir,
            build_dir,
            framework_jobs,
            sketch_jobs,
            quick,
            release,
            verbose,
            diag_stage2,
            sketches,
        }) => {
            if let Some(bd) = &build_dir {
                output::warn(format!(
                    "--build-dir {} is accepted for pio ci compatibility but not yet honored; outputs go to {}/...",
                    bd,
                    fbuild_paths::get_project_build_root(std::path::Path::new(".")).display()
                ));
            }
            let normalized = normalize_ci_sketches(&sketches);
            let pio_env = build_ci_pio_env(&libs, project_conf.as_deref()).await;
            run_compile_many(CompileManyArgs {
                board,
                framework_jobs,
                sketch_jobs,
                quick,
                release,
                verbose,
                diag_stage2,
                sketches: normalized,
                pio_env,
            })
            .await
        }
        None => {
            // Default action: deploy with monitor (like Python fbuild)
            let project_dir = cli.project_dir.unwrap_or_else(|| ".".to_string());
            let (shrink_mode, prebuilt_policy) = global_policies.resolve_and_report(
                None,
                false,
                &project_dir,
                cli.environment.as_deref(),
                true,
            );
            if cli.platformio {
                pio_deploy(
                    &project_dir,
                    cli.environment.as_deref(),
                    cli.port.as_deref(),
                    cli.clean,
                    cli.verbose,
                )
                .await
            } else {
                let monitor_after = true;
                let parsed = cli
                    .monitor
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .map(parse_monitor_flags)
                    .unwrap_or_default();
                run_deploy(
                    project_dir,
                    cli.environment,
                    cli.port,
                    None,
                    None,
                    None,
                    None,
                    cli.clean,
                    false,
                    monitor_after,
                    cli.verbose,
                    cli.timeout.or(parsed.timeout),
                    cli.halt_on_error.or(parsed.halt_on_error),
                    cli.halt_on_success.or(parsed.halt_on_success),
                    cli.expect.or(parsed.expect),
                    false,
                    false,
                    false,
                    30,
                    None,
                    false,
                    // `fbuild watch deploy` has no skip flag: keep the
                    // preflight on (FastLED/fbuild#2279).
                    false,
                    None,
                    None,
                    None,
                    None,
                    fbuild_core::usb::UsbRecoveryPolicy::Default,
                    shrink_mode,
                    prebuilt_policy,
                )
                .await
            }
        }
        Some(Commands::Serial { action }) => run_serial(action),
        Some(Commands::Bringup(args)) => run_bringup(args),
        Some(Commands::Port { action }) => run_port(action),
        Some(Commands::Cache { action }) => run_cache(action),
        Some(Commands::Doctor(args)) => run_doctor(args),
        // Routed before any daemon-adjacent initialization above. This arm is
        // unreachable but keeps the exhaustive command match honest.
        Some(Commands::UsbRecoveryHelper { .. }) => unreachable!("helper was routed early"),
    };

    if let Err(e) = result {
        let exit_code = match &e {
            fbuild_core::FbuildError::CommandFailed { exit_code, .. } => *exit_code,
            _ => 1,
        };
        output::error(format!("{}", e));
        std::process::exit(exit_code);
    }
}
