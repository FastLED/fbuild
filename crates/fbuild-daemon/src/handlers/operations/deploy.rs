//! `POST /api/deploy` — build (or reuse) firmware, flash, optionally monitor.

use super::common::{
    DeployRoute, EmulatorKind, OperationGuard, compute_esp32_image_hash, export_artifacts_bundle,
    infer_default_emulator_kind, parse_deploy_route, parse_prebuilt_policy, parse_shrink_mode,
    qemu_extra_build_flags, resolve_build_dir, resolve_client_path, resolve_env_platform,
    resolve_request_project_dir, trust_device_hash_enabled,
};
use super::deploy_port::{append_warning_to_stderr, choose_deploy_port};
use super::deploy_port_wait::{deploy_port_wait_budget, run_with_deploy_preemption};
use super::deploy_teensy::find_teensy_loader_cli;
use super::monitor::{MonitorOutcome, MonitorState, run_monitor_loop};
use crate::context::DaemonContext;
use crate::models::{DeployRequest, OperationResponse};
use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use std::path::PathBuf;
use std::sync::Arc;

#[cfg(feature = "espflash-native")]
use super::common::{native_verify_enabled, native_write_enabled};

/// Extra `avrdude` flags for an AVR deploy (FastLED/fbuild#2335).
///
/// The forwarded `PLATFORMIO_UPLOAD_FLAGS` wins over the environment's
/// `upload_flags` key, mirroring the `build_flags` precedence.
fn avr_upload_flags(
    pio_env: &std::collections::BTreeMap<String, String>,
    config: &fbuild_config::PlatformIOConfig,
    env_name: &str,
) -> fbuild_core::Result<Vec<String>> {
    if let Some(flags) =
        fbuild_config::PioEnvOverrides::from_map(pio_env.clone()).get_upload_flags()
    {
        return Ok(fbuild_config::ini_parser::parse_upload_flags(flags));
    }
    config.get_upload_flags(env_name)
}

/// POST /api/deploy
#[expect(
    clippy::cognitive_complexity,
    clippy::too_many_lines,
    reason = "baseline, zackees/ci.yml#229"
)]
pub async fn deploy(
    State(ctx): State<Arc<DaemonContext>>,
    Json(req): Json<DeployRequest>,
) -> (StatusCode, Json<OperationResponse>) {
    let request_id = req
        .request_id
        .clone()
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    let project_dir = resolve_request_project_dir(&req.project_dir, req.caller_cwd.as_deref());

    if !project_dir.exists() {
        return (
            StatusCode::BAD_REQUEST,
            Json(OperationResponse::fail(
                request_id,
                format!("project directory does not exist: {}", req.project_dir),
            )),
        );
    }

    // Reject a malformed post-deploy monitor BEFORE anything is flashed: a
    // bad regex or a negative/NaN/Infinity timeout must come back as `400 Bad
    // Request` naming the field instead of silently dropping the condition or
    // panicking mid-deploy (FastLED/fbuild#2379).
    if let Err(error) = MonitorState::validate_conditions(
        req.monitor_timeout,
        req.monitor_halt_on_error.as_deref(),
        req.monitor_halt_on_success.as_deref(),
        req.monitor_expect.as_deref(),
    ) {
        return (
            StatusCode::BAD_REQUEST,
            Json(OperationResponse::fail(request_id, error.to_string())),
        );
    }

    let _op_guard = OperationGuard::new(
        &ctx,
        fbuild_core::DaemonState::Deploying,
        Some(format!("Deploying {}", req.project_dir)),
    );

    // Parse config
    let config =
        match fbuild_config::PlatformIOConfig::from_path(&project_dir.join("platformio.ini")) {
            Ok(c) => c,
            Err(e) => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(OperationResponse::fail(
                        request_id,
                        format!("failed to parse platformio.ini: {}", e),
                    )),
                );
            }
        };

    let env_name = req
        .environment
        .clone()
        .or_else(|| config.get_default_environment().map(|s| s.to_string()))
        .unwrap_or_else(|| "default".to_string());

    let env_config = match config.get_env_config(&env_name) {
        Ok(c) => c,
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(OperationResponse::fail(
                    request_id,
                    format!("invalid environment '{}': {}", env_name, e),
                )),
            );
        }
    };
    let resolved_output_dir = req
        .output_dir
        .as_deref()
        .map(|p| resolve_client_path(p, req.caller_cwd.as_deref(), &project_dir));

    let platform = match resolve_env_platform(env_config) {
        Ok(p) => p,
        Err(message) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(OperationResponse::fail(request_id, message)),
            );
        }
    };
    let board_id = env_config.get("board").cloned().unwrap_or_else(|| {
        fbuild_build::get_platform_support(platform)
            .map(|s| s.default_board_id().to_string())
            .unwrap_or_else(|_| "unknown".to_string())
    });
    let board_overrides = config.get_board_overrides(&env_name).unwrap_or_default();
    let board = fbuild_config::BoardConfig::from_board_id_with_override_fallback(
        &board_id,
        &board_overrides,
        Some(project_dir.as_path()),
    );
    let deploy_route = match parse_deploy_route(
        &req,
        board
            .as_ref()
            .and_then(|board| infer_default_emulator_kind(platform, &board.mcu)),
    ) {
        Ok(route) => route,
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(OperationResponse::fail(request_id, e.to_string())),
            );
        }
    };

    // Snapshotted from the request itself — NOT from the pre-deploy build
    // params — so the skip_build path (which constructs no BuildParams)
    // forwards the same caller PATH to the deployer (FastLED/fbuild#1234).
    let deploy_caller_path = deployer_caller_path(&req);

    // Build first unless skip_build
    let (firmware_path, elf_path) = if req.skip_build {
        // Look for existing firmware using the standard search order
        // (profiles: release/quick, base env dir, legacy .pio/build)
        match fbuild_paths::find_firmware(&project_dir, &env_name, None) {
            Some(path) => {
                let elf = path.parent().map(|dir| dir.join("firmware.elf"));
                let elf = elf.filter(|p| p.exists());
                (path, elf)
            }
            None => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(OperationResponse::fail(
                        request_id,
                        "no firmware found; run build first or remove skip_build".to_string(),
                    )),
                );
            }
        }
    } else {
        // Run build first.
        // FastLED/fbuild#808 (CRITICAL): hard ceiling on lock-wait so a
        // wedged previous deploy cannot keep every subsequent deploy
        // for this project queued indefinitely.
        const DEPLOY_LOCK_HARD_DEADLINE: std::time::Duration =
            std::time::Duration::from_secs(30 * 60);
        let lock = ctx.project_lock(&project_dir);
        let _guard = match tokio::time::timeout(DEPLOY_LOCK_HARD_DEADLINE, lock.lock()).await {
            Ok(g) => g,
            Err(_) => {
                return (
                    StatusCode::SERVICE_UNAVAILABLE,
                    Json(OperationResponse::fail(
                        request_id,
                        format!(
                            "project lock not acquired within {}s; a previous build/deploy may be wedged — \
                             run `fbuild daemon locks` to see who is holding it",
                            DEPLOY_LOCK_HARD_DEADLINE.as_secs()
                        ),
                    )),
                );
            }
        };

        let build_dir = resolve_build_dir(
            req.build_dir_override.as_deref(),
            req.flatten_env,
            req.caller_cwd.as_deref(),
            &project_dir,
            &env_name,
            fbuild_core::BuildProfile::Release,
        );
        let extra_build_flags = if deploy_route == DeployRoute::Emulator(EmulatorKind::Qemu) {
            board
                .as_ref()
                .map(|board| qemu_extra_build_flags(platform, &board.mcu))
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        let params = build_deploy_params(
            &req,
            &project_dir,
            &env_name,
            build_dir,
            extra_build_flags,
            Some(Arc::clone(&ctx.watch_set_cache) as Arc<_>),
        );

        // fbuild#813: orchestrator.build is now async — call directly,
        // no spawn_blocking. The daemon runtime is multi-threaded so
        // any heavy CPU work the orchestrator schedules (compile jobs)
        // still runs in parallel via the executor.
        // FastLED/fbuild#808 (CRITICAL): wall-clock cap on the
        // pre-deploy build path so a wedged compiler does not hang
        // the deploy handler indefinitely.
        const DEPLOY_BUILD_HARD_DEADLINE: std::time::Duration =
            std::time::Duration::from_secs(60 * 60);
        let build_result = match fbuild_build::get_orchestrator(platform) {
            Ok(orch) => {
                match tokio::time::timeout(DEPLOY_BUILD_HARD_DEADLINE, orch.build(&params)).await {
                    Ok(r) => r,
                    Err(_) => Err(fbuild_core::FbuildError::Other(format!(
                        "pre-deploy build exceeded hard deadline ({}s); aborting — a compiler may be wedged",
                        DEPLOY_BUILD_HARD_DEADLINE.as_secs()
                    ))),
                }
            }
            Err(e) => Err(e),
        };

        match build_result {
            Ok(r) if r.success => {
                let fw = r.firmware_path.clone().unwrap_or_else(|| {
                    r.elf_path
                        .clone()
                        .unwrap_or_else(|| PathBuf::from("firmware.bin"))
                });
                (fw, r.elf_path)
            }
            Ok(r) => {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(OperationResponse::fail(
                        request_id,
                        format!("build failed: {}", r.message),
                    )),
                );
            }
            Err(e) => {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(OperationResponse::fail(
                        request_id,
                        format!("build error: {}", e),
                    )),
                );
            }
        }
    };

    let artifact_export = match resolved_output_dir.as_ref() {
        Some(out_dir) => {
            // fbuild#815: export_artifacts_bundle does sync std::fs I/O —
            // move it off the axum worker thread.
            let out_dir_owned = out_dir.clone();
            let env_name_owned = env_name.clone();
            let firmware_path_owned = firmware_path.clone();
            let elf_path_owned = elf_path.clone();
            let join_result = tokio::task::spawn_blocking(move || {
                export_artifacts_bundle(
                    &out_dir_owned,
                    platform,
                    &env_name_owned,
                    Some(&firmware_path_owned),
                    elf_path_owned.as_deref(),
                )
            })
            .await;
            let export_result = match join_result {
                Ok(inner) => inner,
                Err(join_err) => Err(fbuild_core::FbuildError::Other(format!(
                    "artifact export task panicked: {}",
                    join_err
                ))),
            };
            match export_result {
                Ok(result) => Some(result),
                Err(e) => {
                    return (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(OperationResponse::fail(
                            request_id,
                            format!("failed to export artifacts: {}", e),
                        )),
                    );
                }
            }
        }
        None => None,
    };

    let reported_output_file = artifact_export
        .as_ref()
        .and_then(|r| r.primary_output.clone())
        .unwrap_or_else(|| firmware_path.clone())
        .to_string_lossy()
        .to_string();
    let reported_output_dir = artifact_export
        .as_ref()
        .map(|r| r.output_dir.to_string_lossy().to_string());

    if deploy_route == DeployRoute::Emulator(EmulatorKind::Avr8js) {
        return crate::handlers::emulator::deploy_avr8js(
            ctx,
            crate::handlers::emulator::DeployAvr8jsRequest {
                request_id,
                project_dir,
                env_name,
                board_id,
                platform,
                firmware_path,
                elf_path,
                monitor_after: req.monitor_after,
                output_file: reported_output_file,
                output_dir: reported_output_dir,
                monitor_timeout: req.monitor_timeout,
                halt_on_error: req.monitor_halt_on_error.clone(),
                halt_on_success: req.monitor_halt_on_success.clone(),
                expect: req.monitor_expect.clone(),
                show_timestamp: req.monitor_show_timestamp,
                verbose: req.verbose,
            },
        )
        .await;
    }

    if deploy_route == DeployRoute::Emulator(EmulatorKind::Qemu) {
        return crate::handlers::emulator::deploy_qemu(
            ctx,
            crate::handlers::emulator::DeployQemuRequest {
                request_id,
                project_dir,
                env_name,
                board_id,
                platform,
                firmware_path,
                elf_path,
                output_file: reported_output_file,
                output_dir: reported_output_dir,
                monitor_timeout: req.monitor_timeout,
                qemu_timeout_secs: req.qemu_timeout,
                halt_on_error: req.monitor_halt_on_error.clone(),
                halt_on_success: req.monitor_halt_on_success.clone(),
                expect: req.monitor_expect.clone(),
                show_timestamp: req.monitor_show_timestamp,
                verbose: req.verbose,
                board_overrides,
            },
        )
        .await;
    }

    // `--port ser=<USB serial>` becomes the node carrying that serial *now*,
    // after the build and immediately before the port is acquired (#1428).
    let requested_port = {
        let port = req.port.clone();
        match tokio::task::spawn_blocking(move || {
            fbuild_serial::port_selector::resolve_port_arg(port)
        })
        .await
        {
            Ok(Ok(port)) => port,
            Ok(Err(e)) => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(OperationResponse::fail(request_id, e.to_string())),
                );
            }
            Err(e) => {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(OperationResponse::fail(
                        request_id,
                        format!("port resolution task panicked: {e}"),
                    )),
                );
            }
        }
    };

    // A node path that has vanished (the device re-enumerated) can only fail
    // to open; say so instead of letting the flasher report "busy or doesn't
    // exist", which reads as a wedged board (FastLED/fbuild#1428).
    if let Some(port) = requested_port
        .as_deref()
        .filter(|p| fbuild_serial::port_selector::device_node_is_missing(p))
    {
        let ports = tokio::task::spawn_blocking(fbuild_serial::ports::available_ports)
            .await
            .ok()
            .and_then(|r| r.ok())
            .unwrap_or_default();
        return (
            StatusCode::BAD_REQUEST,
            Json(OperationResponse::fail(
                request_id,
                fbuild_serial::port_selector::missing_node_message(port, &ports),
            )),
        );
    }

    let deploy_port_choice = if requested_port.is_none() {
        ctx.refresh_devices_and_broadcast_serial_moves().await;
        choose_deploy_port(
            None,
            platform,
            Some(&board_id),
            board.as_ref(),
            ctx.device_manager.get_all_devices().into_values().collect(),
        )
    } else {
        choose_deploy_port(
            requested_port.clone(),
            platform,
            Some(&board_id),
            board.as_ref(),
            Vec::new(),
        )
    };
    let deploy_port_warning = deploy_port_choice.warning.clone();

    let deploy_port_str = deploy_port_choice.port;

    // A foreign exclusive device lease reserves the board for the workflow
    // that acquired it. Refuse here, before `preempt_for_deploy` closes the
    // other client's port, so a competing deploy cannot replace firmware
    // between the holder's flash and its validation (FastLED/fbuild#1864).
    let lease_id = req.lease_id.as_deref();
    let admission = match &deploy_port_str {
        Some(p) => {
            // `--lease-wait` opts into a bounded FIFO queue instead of refusing
            // immediately; the wait happens here, still before preemption/reset.
            let wait_client = req
                .request_id
                .clone()
                .or_else(|| req.lease_id.clone())
                .unwrap_or_else(|| "deploy".to_string());
            ctx.device_manager
                .await_admission(p, lease_id, req.lease_wait_ms, &wait_client)
                .await
                .map(|_waited_ms| ())
        }
        None => ctx.device_manager.admit_without_port(lease_id),
    };
    if let Err(error) = admission {
        return (
            StatusCode::CONFLICT,
            Json(OperationResponse::fail(request_id, error.message())),
        );
    }

    // Preempt serial if port specified or auto-selected. Another client's
    // deploy/reset may hold the port for the length of its flash; queue
    // behind it (bounded) rather than discard the build that just finished.
    let deploy_and_recover_fut = async {
        // Deploy
        let deploy_env = env_name.clone();
        let deploy_project = project_dir.clone();
        let mut deploy_port = deploy_port_str.clone();
        let deploy_fw = firmware_path.clone();
        let baud_override = req.baud_rate;
        let no_probe_rs = req.no_probe_rs;
        let skip_flash_size_preflight = req.skip_flash_size_preflight;
        let deploy_board_overrides = board_overrides.clone();
        // Snapshot the ctx pointer so the spawn_blocking closure can
        // consult / update the daemon's in-memory trusted-hash cache
        // without needing a cross-thread lock handshake.
        let ctx_for_deploy = Arc::clone(&ctx);
        let trusted_hash_enabled = trust_device_hash_enabled();
        // Refresh the enumeration cache so the trust-hash invalidation
        // path (`last_disconnect_at`) sees any unplug/replug that
        // happened between the previous deploy and now. Without this,
        // a user who swapped boards at the same COM port without hitting
        // a device-list endpoint could trip the trust check into a
        // false match.
        //
        // Back-to-back warm deploys (the 4 s / 1 s budget target) would
        // otherwise re-pay ~20–30 ms per deploy on Windows; cap the cost
        // at one enumeration per 2 s. The window is short enough that a
        // physically-sneaky board swap between two in-flight deploys
        // still needs to happen inside that window to trip trust, and
        // the trust-check still requires `is_connected == true` on the
        // cached DeviceState, which the most-recent refresh supplied.
        if trusted_hash_enabled {
            ctx.refresh_devices_if_stale_and_broadcast_serial_moves(
                std::time::Duration::from_secs(2),
            )
            .await;
        }
        // fbuild#813 / #819: the Deployer trait is async; previously this
        // entire block ran inside `spawn_blocking` because deploy() was sync.
        // Now we run the dispatch + deploy inline on the daemon runtime —
        // the long-running subprocess waits (esptool / avrdude / etc.) are
        // tokio-aware via fbuild_core::subprocess::run_command, and the
        // remaining espflash/native paths self-offload to spawn_blocking
        // inside the Esp32Deployer.
        //
        // FastLED/fbuild#808 (CRITICAL): wall-clock cap on the deploy
        // pipeline so a wedged esptool / avrdude / picotool process (stuck
        // on a flaky USB CDC line or an unresponsive bootloader) cannot
        // hang the handler forever. 10 min is generous for the slowest
        // legitimate ESP32 full-flash and well below a kernel-level stall.
        const DEPLOY_PIPELINE_HARD_DEADLINE: std::time::Duration =
            std::time::Duration::from_secs(10 * 60);
        let deploy_pipeline_fut = async {
            // Populated by the Espressif32 arm with (image_hash, requested
            // port, port the verify ran on).
            // The tail of the closure consults it after `deployer.deploy`
            // returns to record or invalidate the daemon's trusted-hash
            // cache. Other platforms leave it `None`.
            let mut trusted_hash_update: Option<([u8; 32], String, Option<String>)> = None;
            // Set by the Espressif32 arm when a TinyUSB bootloader touch moved
            // flashing to a different ROM port: the app comes back on the
            // requested runtime port, so report that one for monitoring.
            let mut runtime_port_override: Option<String> = None;
            let deployer: Box<dyn fbuild_deploy::Deployer> = match platform {
                fbuild_core::Platform::Espressif32 => {
                    let board_config = fbuild_config::BoardConfig::from_board_id_or_default(
                        &board_id,
                        "esp32dev",
                        &deploy_board_overrides,
                        Some(deploy_project.as_path()),
                    );

                    // FastLED/fbuild#2389: an artifact whose flash payload
                    // exceeds this board's flash region is rejected here,
                    // before any flasher is spawned — a partially written
                    // image boots into garbage and reads as a dead board.
                    fbuild_deploy::size_check::preflight_artifact_for_board(
                        &deploy_fw,
                        &board_config,
                        skip_flash_size_preflight,
                    )?;
                    // Load MCU config to get flash offsets and esptool defaults.
                    // Fail loudly on an unknown MCU instead of silently falling
                    // back to esp32's `0x1000` bootloader offset — that offset is
                    // wrong for RISC-V variants (need `0x0`) and C5/P4 (need
                    // `0x2000`), so the device would never boot (`invalid header`
                    // reboot loop). The build path propagates this error too.
                    let mcu_config = fbuild_build::esp32::mcu_config::get_mcu_config(&board_config.mcu)
                    .map_err(|e| {
                        fbuild_core::FbuildError::DeployFailed(format!(
                            "unsupported ESP32 MCU '{}' for board '{}': {} — cannot determine flash offsets",
                            board_config.mcu, board_id, e
                        ))
                    })?;
                    // Flash mode: `board_config.flash_mode` is `None` for ESP32
                    // chips unless the user explicitly set `board_build.flash_mode`
                    // in their `[env:X]` section (see `BoardConfig::from_board_id`
                    // — the JSON-shipped value is intentionally dropped for ESP32
                    // because ESP32-S3's QIE-bit init is unreliable). The unwrap
                    // therefore falls back to the per-MCU default "dio".
                    let esptool_params = fbuild_deploy::esp32::EsptoolParams {
                        flash_mode: board_config
                            .flash_mode
                            .as_deref()
                            .unwrap_or(mcu_config.default_flash_mode())
                            .to_string(),
                        flash_freq: {
                            let f_for_image = board_config
                                .f_image
                                .as_deref()
                                .or(board_config.f_flash.as_deref());
                            fbuild_build::esp32::esp32_linker::f_flash_to_esptool_freq(
                                f_for_image,
                                mcu_config.default_flash_freq(),
                            )
                        },
                        flash_size: fbuild_build::esp32::mcu_config::bytes_to_flash_size(
                            board_config.max_flash,
                            mcu_config.default_flash_size(),
                        )
                        .to_string(),
                        default_baud: mcu_config.default_baud().to_string(),
                        before_reset: mcu_config.before_reset().to_string(),
                        after_reset: mcu_config.after_reset().to_string(),
                    };
                    let deployer = fbuild_deploy::esp32::Esp32Deployer::from_board_config(
                        &board_config,
                        mcu_config.bootloader_offset(),
                        mcu_config.partitions_offset(),
                        mcu_config.firmware_offset(),
                        &esptool_params,
                        false,
                    )
                    // Spawn the esptool the build resolved (FBUILD_ESPTOOL_PATH,
                    // then the provisioned package), not whatever `esptool` is on
                    // PATH (#1616).
                    .with_esptool_path(resolve_deploy_esptool(&deploy_project, env_config).await)
                    // Without a resolved esptool it is spawned as a bare name;
                    // resolve that against the requesting CLI's PATH, not the
                    // daemon's (#1234).
                    .with_caller_path(deploy_caller_path.clone())
                    // The documented env hatch is inert here: a live daemon does
                    // not inherit the calling shell's environment (#2279).
                    .with_skip_flash_size_preflight(skip_flash_size_preflight);
                    let deployer = if let Some(baud) = baud_override {
                        deployer.with_baud_rate(&baud.to_string())
                    } else {
                        deployer
                    };
                    // Issue #66: native `verify-flash` + `write-flash` via
                    // the `espflash` crate. This is compiled in by default;
                    // `FBUILD_USE_ESPFLASH_*` are opt-out switches, and the
                    // deployer falls back to esptool automatically when a
                    // native operation fails.
                    #[cfg(feature = "espflash-native")]
                    let deployer = deployer
                        .with_native_verify(native_verify_enabled())
                        .with_native_write(native_write_enabled());

                    // Compute a deterministic SHA-256 over the three
                    // regions we'd otherwise verify-flash. Used twice
                    // below: once to consult the daemon's trusted-hash
                    // cache (opt-in via `FBUILD_TRUST_DEVICE_HASH=1`),
                    // and once to *record* the hash after a successful
                    // deploy so the next warm redeploy can skip the MD5
                    // round-trip entirely. A `None` return means one of
                    // the three files isn't on disk yet — treat it as
                    // "can't trust-skip" rather than erroring, so the
                    // fallback path is free to rebuild missing artefacts.
                    let image_hash = compute_esp32_image_hash(
                        &ctx_for_deploy,
                        &deploy_fw,
                        u32::from_str_radix(
                            mcu_config.bootloader_offset().trim_start_matches("0x"),
                            16,
                        )
                        .unwrap_or(0),
                        u32::from_str_radix(
                            mcu_config.partitions_offset().trim_start_matches("0x"),
                            16,
                        )
                        .unwrap_or(0),
                        u32::from_str_radix(
                            mcu_config.firmware_offset().trim_start_matches("0x"),
                            16,
                        )
                        .unwrap_or(0),
                    );

                    // Session-trusted verify-skip: if the daemon last
                    // flashed *this exact image* onto *this port* and the
                    // port has been continuously enumerated since then,
                    // no external agent could have re-flashed the chip
                    // without breaking our enumeration (`last_disconnect_at`
                    // is how we detect it). Skip the entire serial open +
                    // espflash connect + MD5 round-trip.
                    if let (Some(port), Some(hash)) = (deploy_port.as_deref(), image_hash) {
                        if trusted_hash_enabled {
                            if let Some(trusted) =
                                ctx_for_deploy.device_manager.trusted_firmware_hash(port)
                            {
                                if trusted == hash {
                                    tracing::info!(
                                        port,
                                        "trusted-hash: session-trusted match; skipping verify-flash entirely"
                                    );
                                    // VerifySkip → recovery skipped (#605).
                                    return Ok((
                                        None,
                                        fbuild_deploy::DeploymentResult {
                                            success: true,
                                            message: format!(
                                                "firmware already current on {} (skipped via session trust)",
                                                port
                                            ),
                                            port: Some(port.to_string()),
                                            stdout: String::new(),
                                            stderr: String::new(),
                                            outcome: fbuild_deploy::DeployOutcome::VerifySkip,
                                        },
                                    ));
                                }
                            }
                        }
                    }

                    // Fast deploy: ask the device whether it already holds
                    // the exact firmware/bootloader/partitions we'd be about
                    // to write. Uses esptool's `verify-flash` which dispatches
                    // to the stub flasher's `FLASH_MD5SUM` command — no full
                    // read-back, just one MD5 round-trip per region.
                    //
                    // Measured on a 2.4 MB FastLED esp32s3 image:
                    //   * fresh write-flash: ~25 s
                    //   * verify-flash skip: ~6 s   (-19 s, ~76% faster)
                    //
                    // Falls through to the normal flash path silently on
                    // mismatch or transport error so we never break a deploy
                    // that the verify call didn't understand.
                    // ESP32-S2/S3 TinyUSB CDC apps need a 1200-bps touch to
                    // reach ROM download mode, and may re-enumerate at a new
                    // path; verify and write use the result. The trusted-hash
                    // cache stays keyed to the requested (runtime) port.
                    let trust_port = deploy_port.clone();
                    if let Some(port) = deploy_port.as_deref() {
                        let resolved = deployer.enter_download_mode(port).await?;
                        if resolved != port {
                            runtime_port_override = Some(port.to_string());
                        }
                        deploy_port = Some(resolved);
                    }
                    let verify_port = deploy_port.clone();
                    let mut selective_regions: Option<Vec<fbuild_deploy::esp32::FlashRegion>> =
                        None;
                    if let Some(port) = deploy_port.clone().as_deref() {
                        // The board can re-enumerate during the verify; the
                        // write goes to the port it has afterwards.
                        let (verified, port_now) =
                            deployer.verify_and_follow(&deploy_fw, port).await?;
                        deploy_port = Some(port_now);
                        match verified {
                            Ok(fbuild_deploy::esp32::VerifyOutcome::Match { stdout, stderr }) => {
                                tracing::info!(
                                    port,
                                    "verify-flash: device already running this exact image; skipping write"
                                );
                                // VerifySkip → recovery skipped (#605).
                                return Ok((
                                    None,
                                    fbuild_deploy::DeploymentResult {
                                        success: true,
                                        message: format!(
                                            "firmware already current on {} (skipped via verify-flash)",
                                            port
                                        ),
                                        port: Some(port.to_string()),
                                        stdout,
                                        stderr,
                                        outcome: fbuild_deploy::DeployOutcome::VerifySkip,
                                    },
                                ));
                            }
                            Ok(fbuild_deploy::esp32::VerifyOutcome::Mismatch {
                                regions, ..
                            }) => {
                                // Pick only the regions that actually differ
                                // so we avoid the ~1s bootloader/partitions
                                // rewrite when only firmware changed. Empty
                                // `regions` means parsing failed — fall back
                                // to full flash.
                                let to_write: Vec<_> = regions
                                    .iter()
                                    .filter(|r| !r.matched)
                                    .map(|r| r.region)
                                    .collect();
                                if !regions.is_empty() && !to_write.is_empty() && to_write.len() < 3
                                {
                                    tracing::info!(
                                        port,
                                        "verify-flash: only {} region(s) differ; flashing selectively",
                                        to_write.len()
                                    );
                                    selective_regions = Some(to_write);
                                } else {
                                    tracing::info!(
                                        port,
                                        "verify-flash: device image differs; proceeding with full flash"
                                    );
                                }
                            }
                            Err(e) if e.is_port_still_held() => {
                                return Err(e);
                            }
                            Err(e) => {
                                tracing::warn!(
                                    port,
                                    "verify-flash pre-check failed ({}); proceeding with full flash",
                                    e
                                );
                            }
                        }
                    }
                    if let (Some(regions), Some(port)) = (selective_regions, deploy_port.as_deref())
                    {
                        let result = deployer.deploy_regions(&deploy_fw, port, &regions).await;
                        // Record/invalidate the trusted hash based on
                        // the selective-flash outcome so the next warm
                        // redeploy can short-circuit via trust-skip.
                        if let (Some(hash), Some(trust_port)) = (image_hash, trust_port.as_deref())
                        {
                            match &result {
                                Ok(r) if r.success && r.port == verify_port => {
                                    ctx_for_deploy
                                        .device_manager
                                        .set_trusted_firmware_hash(trust_port, hash);
                                }
                                _ => {
                                    ctx_for_deploy
                                        .device_manager
                                        .clear_trusted_firmware_hash(trust_port);
                                }
                            }
                        }
                        // Selective flash did write to flash — return the
                        // deployer so post-deploy recovery runs.
                        return result.map(|mut r| {
                            if let Some(runtime) = runtime_port_override {
                                r.port = Some(runtime);
                            }
                            let boxed: Box<dyn fbuild_deploy::Deployer> = Box::new(deployer);
                            (Some(boxed), r)
                        });
                    }

                    // Capture the hash into the boxed deployer closure
                    // below — the full-flash path (`deployer.deploy(...)`)
                    // at the end of this `spawn_blocking` applies the
                    // same record/invalidate rule. We stash the hash +
                    // port via a small impl-only wrapper because the
                    // `Deployer` trait doesn't expose the cache hook.
                    // Stored here so the common tail after the `match`
                    // can reach it without re-threading every arm.
                    // (AVR / other arms leave it `None` → no-op.)
                    trusted_hash_update = image_hash
                        .zip(trust_port)
                        .map(|(hash, port)| (hash, port, verify_port));

                    Box::new(deployer)
                }
                fbuild_core::Platform::Espressif8266 => {
                    // FastLED/fbuild#1657: the ESP8266 build emits one image
                    // (`esptool --chip esp8266 elf2image`, no bootloader or
                    // partition table) that is written at 0x0. esptool and the
                    // NodeMCU/D1 auto-reset are the same as ESP32's, so this is
                    // the ESP32 deployer with a single region. The native espflash
                    // writer is not enabled: espflash does not support ESP8266.
                    let board_config = fbuild_config::BoardConfig::from_board_id_or_default(
                        &board_id,
                        "nodemcuv2",
                        &deploy_board_overrides,
                        Some(deploy_project.as_path()),
                    );

                    // FastLED/fbuild#2389: an artifact whose flash payload
                    // exceeds this board's flash region is rejected here,
                    // before any flasher is spawned — a partially written
                    // image boots into garbage and reads as a dead board.
                    fbuild_deploy::size_check::preflight_artifact_for_board(
                        &deploy_fw,
                        &board_config,
                        skip_flash_size_preflight,
                    )?;
                    let esptool = fbuild_build::esp8266::mcu_config::get_esp8266_config()?.esptool;
                    let esptool_params = fbuild_deploy::esp32::EsptoolParams {
                        flash_mode: board_config
                            .flash_mode
                            .clone()
                            .unwrap_or_else(|| esptool.default_flash_mode.clone()),
                        flash_freq: fbuild_build::esp32::esp32_linker::f_flash_to_esptool_freq(
                            board_config.f_flash.as_deref(),
                            &esptool.default_flash_freq,
                        ),
                        flash_size: fbuild_build::esp32::mcu_config::bytes_to_flash_size(
                            board_config.max_flash,
                            &esptool.default_flash_size,
                        )
                        .to_string(),
                        default_baud: esptool.default_baud.to_string(),
                        before_reset: "default-reset".to_string(),
                        after_reset: "hard-reset".to_string(),
                    };
                    let baud = baud_override.map(|b| b.to_string()).unwrap_or_else(|| {
                        board_config
                            .upload_speed
                            .clone()
                            .unwrap_or_else(|| esptool_params.default_baud.clone())
                    });
                    // The standalone `tool-esptoolpy` that ESP32 deploys use also
                    // flashes ESP8266. It comes from the default pioarduino platform,
                    // not the project's `espressif8266` one, hence no env config.
                    // `FBUILD_ESPTOOL_PATH` still wins; with neither, esptool is
                    // spawned by name on the requesting CLI's PATH (#1234).
                    let esptool_path = fbuild_build::esp32::orchestrator::resolve_deploy_esptool(
                        &deploy_project,
                        None,
                    )
                    .await
                    .unwrap_or_else(|e| {
                        tracing::warn!(
                            "could not provision esptool for ESP8266 ({e}); using `esptool` on PATH"
                        );
                        None
                    });
                    Box::new(
                        fbuild_deploy::esp32::Esp32Deployer::new(
                            &esptool.chip,
                            &baud,
                            "0x0",
                            "0x0",
                            "0x0",
                            &esptool_params,
                            false,
                        )
                        .with_esptool_path(esptool_path)
                        .with_caller_path(deploy_caller_path.clone())
                        .with_skip_flash_size_preflight(skip_flash_size_preflight),
                    )
                }
                fbuild_core::Platform::AtmelAvr | fbuild_core::Platform::AtmelMegaAvr => {
                    let board_config = fbuild_config::BoardConfig::from_board_id_or_default(
                        &board_id,
                        "uno",
                        &deploy_board_overrides,
                        Some(deploy_project.as_path()),
                    );

                    // FastLED/fbuild#2389: an artifact whose flash payload
                    // exceeds this board's flash region is rejected here,
                    // before any flasher is spawned — a partially written
                    // image boots into garbage and reads as a dead board.
                    fbuild_deploy::size_check::preflight_artifact_for_board(
                        &deploy_fw,
                        &board_config,
                        skip_flash_size_preflight,
                    )?;
                    let avr_config = fbuild_build::avr::mcu_config::get_avr_config()?;
                    let avrdude_params = fbuild_deploy::avr::AvrdudeParams {
                        default_programmer: avr_config.avrdude.default_programmer.clone(),
                        default_baud: avr_config.avrdude.default_baud.to_string(),
                        timeout_secs: avr_config.avrdude.timeout_secs,
                    };
                    let upload_flags = avr_upload_flags(&req.pio_env, &config, &env_name)?;
                    let deployer = fbuild_deploy::avr::AvrDeployer::from_board_config(
                        &board_config,
                        &avrdude_params,
                        false,
                    )
                    // avrdude falls back to a bare name; resolve it against
                    // the requesting CLI's PATH, not the daemon's (#1234).
                    .with_caller_path(deploy_caller_path.clone())
                    .with_upload_flags(upload_flags);
                    let deployer = if let Some(baud) = baud_override {
                        deployer.with_baud_rate(&baud.to_string())
                    } else {
                        deployer
                    };
                    Box::new(deployer)
                }
                fbuild_core::Platform::Teensy => {
                    // TeensyDeployer state machine (#433) is dispatched here.
                    // Initial wire-up was #430/#431; the deployer itself now owns
                    // baud-134 soft reboot, bounded retry, post-flash port
                    // discovery, and the optional first-byte advisory probe.
                    let board_config = fbuild_config::BoardConfig::from_board_id_or_default(
                        &board_id,
                        "teensy41",
                        &deploy_board_overrides,
                        Some(deploy_project.as_path()),
                    );

                    // FastLED/fbuild#2389: an artifact whose flash payload
                    // exceeds this board's flash region is rejected here,
                    // before any flasher is spawned — a partially written
                    // image boots into garbage and reads as a dead board.
                    fbuild_deploy::size_check::preflight_artifact_for_board(
                        &deploy_fw,
                        &board_config,
                        skip_flash_size_preflight,
                    )?;
                    let loader_params = fbuild_deploy::teensy::TeensyLoaderParams::default();
                    let loader_path = find_teensy_loader_cli(deploy_caller_path.as_deref())
                        .map(fbuild_core::path::NormalizedPath::into_path_buf);
                    let deployer = fbuild_deploy::teensy::TeensyDeployer::new(
                        &board_config.board.to_uppercase(),
                        &loader_params,
                        loader_path,
                        false,
                    )
                    // teensy_loader_cli falls back to a bare name; resolve it
                    // against the requesting CLI's PATH, not the daemon's (#1234).
                    .with_caller_path(deploy_caller_path.clone());
                    Box::new(deployer)
                }
                fbuild_core::Platform::RaspberryPi => {
                    let board_config = fbuild_config::BoardConfig::from_board_id_or_default(
                        &board_id,
                        "rpipico",
                        &deploy_board_overrides,
                        Some(deploy_project.as_path()),
                    );

                    // FastLED/fbuild#2389: an artifact whose flash payload
                    // exceeds this board's flash region is rejected here,
                    // before any flasher is spawned — a partially written
                    // image boots into garbage and reads as a dead board.
                    fbuild_deploy::size_check::preflight_artifact_for_board(
                        &deploy_fw,
                        &board_config,
                        skip_flash_size_preflight,
                    )?;
                    let rp2040_transport =
                        fbuild_deploy::rp2040::parse_rp2040_transport(req.transport.as_deref())?;
                    Box::new(
                        fbuild_deploy::rp2040::Rp2040Deployer::for_mcu(&board_config.mcu)?
                            .with_transport(rp2040_transport),
                    )
                }
                fbuild_core::Platform::NxpLpc => fbuild_deploy::lpc::dispatch_box(
                    &board_id,
                    &deploy_board_overrides,
                    deploy_project.as_path(),
                    baud_override,
                    no_probe_rs,
                    deploy_caller_path.clone(),
                ),
                fbuild_core::Platform::NordicNrf52 => {
                    let board_config = fbuild_config::BoardConfig::from_board_id_or_default(
                        &board_id,
                        "xiaoblesense_adafruit",
                        &deploy_board_overrides,
                        Some(deploy_project.as_path()),
                    );
                    fbuild_deploy::size_check::preflight_artifact_for_board(
                        &deploy_fw,
                        &board_config,
                        skip_flash_size_preflight,
                    )?;
                    Box::new(fbuild_deploy::nrf52::Nrf52Deployer::default())
                }
                fbuild_core::Platform::Ch32v => match req.protocol.as_deref() {
                    Some("isp") => {
                        let mcu = board.as_ref().map(|b| b.mcu.as_str()).unwrap_or_default();
                        if !fbuild_deploy::wchisp::supports_mcu(mcu) {
                            return Err(fbuild_core::FbuildError::DeployFailed(format!(
                                "no ISP bootloader on {mcu}; use a WCH-LinkE probe"
                            )));
                        }
                        Box::new(fbuild_deploy::wchisp::WchispDeployer::new())
                    }
                    Some("wlink") | None => Box::new(fbuild_deploy::wlink::WlinkDeployer::new()),
                    Some(protocol) => {
                        return Err(fbuild_core::FbuildError::DeployFailed(format!(
                            "unsupported CH32V deploy protocol: {protocol}"
                        )));
                    }
                },
                _ => {
                    return Err(fbuild_core::FbuildError::DeployFailed(format!(
                        "deployer for {:?} not yet implemented",
                        platform
                    )));
                }
            };
            let result = deployer
                .deploy(
                    &deploy_project,
                    &deploy_env,
                    &deploy_fw,
                    deploy_port.as_deref(),
                )
                .await;
            // Session-trusted verify-skip: record (or invalidate) the
            // image hash the daemon associates with this port. Scoped
            // to the Espressif32 arm above — other platforms leave
            // `trusted_hash_update` as `None` and this block no-ops.
            // Failed or partial deploys clear the cache so the next
            // warm run falls back to the verify-flash path.
            // So does one that ended on another port: the requested name is no
            // longer this board's.
            if let Some((hash, port, verify_port)) = trusted_hash_update {
                match &result {
                    Ok(r) if r.success && r.port == verify_port => {
                        ctx_for_deploy
                            .device_manager
                            .set_trusted_firmware_hash(&port, hash);
                    }
                    _ => {
                        ctx_for_deploy
                            .device_manager
                            .clear_trusted_firmware_hash(&port);
                    }
                }
            }
            // Return the deployer so the async caller can invoke
            // `post_deploy_recovery` after `clear_preemption().await` (#605).
            result.map(|mut r| {
                if let Some(runtime) = runtime_port_override {
                    r.port = Some(runtime);
                }
                (Some(deployer), r)
            })
        };
        let deploy_result: fbuild_core::Result<(
            Option<Box<dyn fbuild_deploy::Deployer>>,
            fbuild_deploy::DeploymentResult,
        )> = match tokio::time::timeout(DEPLOY_PIPELINE_HARD_DEADLINE, deploy_pipeline_fut).await {
            Ok(r) => r,
            Err(_) => Err(fbuild_core::FbuildError::DeployFailed(format!(
                "deploy pipeline exceeded hard deadline ({}s); flasher may be wedged on USB",
                DEPLOY_PIPELINE_HARD_DEADLINE.as_secs()
            ))),
        };

        // Split the deployer out so it can drive recovery while `deploy_result`
        // retains its original shape for the downstream match. The async-block
        // refactor (fbuild#813 / #819) replaces the join-error arm — no
        // spawn_blocking, so the only failure mode is the deploy error itself.
        let (deployer_for_recovery, deploy_result) = match deploy_result {
            Ok((d, r)) => (d, Ok(r)),
            Err(e) => (None, Err(e)),
        };

        // Skip recovery when the deploy didn't touch flash (VerifySkip): no
        // reset, no USB re-enumeration, and the poll's `open()` probe would
        // conflict with any already-attached monitor — load-bearing for the
        // <4 s warm-trust-skip budget.
        let deploy_skipped_bus_work = matches!(
            &deploy_result,
            Ok(r) if r.success && matches!(r.outcome, fbuild_deploy::DeployOutcome::VerifySkip)
        );
        // FastLED/fbuild#1147: when the deployer owns post-flash port discovery
        // (RP2040), `DeploymentResult.port` is the only health-gated,
        // open-verified endpoint. The historical `requested.or(result.port)`
        // order re-blessed a stale pre-flash COM name (e.g. a retained
        // CM_PROB_PHANTOM devnode whose serial still matches the board) whenever
        // the runtime CDC failed to recover.
        let port_discovery_owned = deployer_for_recovery
            .as_ref()
            .is_some_and(|deployer| deployer.owns_post_flash_port_discovery());
        let deployer_port = deploy_result
            .as_ref()
            .ok()
            .and_then(|result| result.port.clone());
        // The ESP32 deployer follows a board that renumbers mid-deploy, so the
        // port it reports is the board's; the requested name may by now belong
        // to another one.
        let requested_port = if platform == fbuild_core::Platform::Espressif32 {
            deployer_port.clone().or(deploy_port_str.clone())
        } else {
            deploy_port_str.clone()
        };
        let recovery_port =
            resolve_recovery_port(port_discovery_owned, requested_port, deployer_port);
        if let Some(ref p) = recovery_port {
            // Keep the per-port lease held through recovery. The deployer's probe
            // talks to the OS directly, while WebSocket attach must remain paused
            // until recovery and alias updates are complete (#1461).
            if !deploy_skipped_bus_work {
                if let Some(deployer) = deployer_for_recovery {
                    let port_name = p.clone();
                    // post_deploy_recovery is now async (the default impl
                    // polls via tokio sleeps + spawn_blocking serialport
                    // probes); call it directly on the runtime.
                    // FastLED/fbuild#808: cap recovery on a wall-clock so a
                    // wedged USB stack cannot stall the handler past the
                    // legitimate ~3-30 s recovery window.
                    const POST_DEPLOY_RECOVERY_DEADLINE: std::time::Duration =
                        std::time::Duration::from_secs(60);
                    match tokio::time::timeout(
                        POST_DEPLOY_RECOVERY_DEADLINE,
                        deployer.post_deploy_recovery(&port_name),
                    )
                    .await
                    {
                        Ok(Ok(())) => {}
                        Ok(Err(e)) => {
                            tracing::warn!("post_deploy_recovery failed for {}: {}", port_name, e);
                        }
                        Err(_) => {
                            tracing::warn!(
                                "post_deploy_recovery on {} exceeded {}s; continuing",
                                port_name,
                                POST_DEPLOY_RECOVERY_DEADLINE.as_secs()
                            );
                        }
                    }
                }
            }
        }

        (recovery_port, (port_discovery_owned, deploy_result))
    };
    let (port_discovery_owned, deploy_result) = match run_with_deploy_preemption(
        &ctx,
        deploy_port_str.as_deref(),
        format!("deploy (project {})", project_dir.display()),
        request_id.clone(),
        deploy_port_wait_budget(),
        deploy_and_recover_fut,
    )
    .await
    {
        Ok(result) => result,
        Err(error) => {
            return (
                StatusCode::CONFLICT,
                Json(OperationResponse::fail(request_id, error.to_string())),
            );
        }
    };

    // FastLED/fbuild#1152: when an RP2040 deploy failed outright, or flashed
    // but recovered no runtime CDC endpoint, compose a typed exact-device
    // recovery request from FRESH scan facts (never from pre-deploy state).
    // The daemon only reports it in the response; the normal CLI applies the
    // `--admin`/`--no-admin` policy, and the one-shot elevated helper
    // re-proves the identity live before its single allowlisted operation.
    let deploy_flashed = matches!(&deploy_result, Ok(r) if r.success);
    let cdc_unrecovered =
        port_discovery_owned && matches!(&deploy_result, Ok(r) if r.success && r.port.is_none());
    let usb_recovery_request = if fbuild_core::platform::host::is_windows()
        && platform == fbuild_core::Platform::RaspberryPi
        && (!deploy_flashed || cdc_unrecovered)
    {
        ctx.refresh_devices_and_broadcast_serial_moves().await;
        let devices: Vec<_> = ctx.device_manager.get_all_devices().into_values().collect();
        let problem_devices =
            tokio::task::spawn_blocking(fbuild_serial::ports::present_usb_problem_devices)
                .await
                .unwrap_or_default();
        let generation = super::deploy_port::rp_generation_for(board.as_ref());
        let request = super::recovery_request::compose_rp2040_recovery_request(
            &devices,
            &problem_devices,
            &request_id,
            deploy_flashed,
            |vid, pid| {
                super::deploy_port::rp_bootloader_profiles_match_generation(
                    &fbuild_core::usb::profiles::profiles_for(vid, pid),
                    generation,
                )
            },
            |vid, pid| {
                super::deploy_port::rp_profiles_match_generation(
                    &fbuild_core::usb::profiles::profiles_for(vid, pid),
                    generation,
                )
            },
        );
        // Recovery decisions must be observable after the fact: the request
        // (or the reason none was composed) drives the CLI's --admin flow.
        match &request {
            Some(request) => tracing::info!(
                instance = %request.instance_id,
                problem_code = ?request.problem_code,
                flash_completed = request.flash_completed,
                "rp2040 recovery: composed typed exact-device recovery request"
            ),
            None => tracing::info!(
                devices = devices.len(),
                unhealthy_devices = devices
                    .iter()
                    .filter(|device| device.port_health.is_known_unhealthy())
                    .count(),
                problem_devices = problem_devices.len(),
                "rp2040 recovery: no eligible exact-device recovery target in fresh scan"
            ),
        }
        request
    } else {
        None
    };

    let (
        deploy_success,
        deploy_stdout,
        mut deploy_stderr,
        deploy_outcome,
        deploy_post_port,
        deploy_message,
    ) = match deploy_result {
        Ok(r) if r.success => (
            true,
            Some(r.stdout),
            Some(r.stderr),
            r.outcome,
            r.port,
            r.message,
        ),
        Ok(r) => {
            let mut failure_stderr = Some(r.stderr);
            append_warning_to_stderr(&mut failure_stderr, deploy_port_warning);
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(OperationResponse {
                    success: false,
                    usb_recovery: usb_recovery_request,
                    request_id,
                    message: r.message,
                    exit_code: 1,
                    output_file: Some(reported_output_file.clone()),
                    output_dir: reported_output_dir.clone(),
                    launch_url: None,
                    stdout: Some(r.stdout),
                    stderr: failure_stderr,
                }),
            );
        }
        Err(e) => {
            let mut response = deploy_error_response(request_id, &e);
            response.usb_recovery = usb_recovery_request;
            append_warning_to_stderr(&mut response.stderr, deploy_port_warning);
            return (StatusCode::INTERNAL_SERVER_ERROR, Json(response));
        }
    };
    append_warning_to_stderr(&mut deploy_stderr, deploy_port_warning);
    if let Some(mut response) = super::recovery_request::flashed_not_operational_response(
        usb_recovery_request.as_ref(),
        &request_id,
        &deploy_message,
    ) {
        response.output_file = Some(reported_output_file);
        response.output_dir = reported_output_dir;
        response.stdout = deploy_stdout;
        response.stderr = deploy_stderr;
        return (StatusCode::INTERNAL_SERVER_ERROR, Json(response));
    }
    // Build the "deploy succeeded (...)" prefix used by every
    // monitor-attached and non-monitor-attached response below. Stable
    // wording — see GitHub issue #76 and the DeployOutcome::describe
    // test in fbuild-deploy.
    let mut deploy_prefix = format!(
        "deploy succeeded ({}); FBUILD_DEPLOY_PORT={}",
        deploy_outcome.describe(),
        deploy_post_port.as_deref().unwrap_or("")
    );
    // FastLED/fbuild#1147: a port-discovery-owning deployer distinguishes
    // "firmware transferred" from "runtime CDC recovered". When the flash
    // succeeded but no healthy endpoint returned, its `message` carries the
    // structured recovery diagnostic, which the success arms previously
    // discarded — surface it instead of a bare empty port.
    if port_discovery_owned && deploy_post_port.is_none() {
        deploy_prefix = format!("{deploy_prefix}; {deploy_message}");
    }

    // Post-deploy monitoring: if monitor_after is set, open the serial port
    // and stream lines checking halt conditions (matching Python behavior).
    if deploy_success && req.monitor_after {
        // Prefer the post-flash port name surfaced by the deployer (e.g. the
        // Teensy state machine in #433 returns the freshly re-enumerated CDC
        // ACM port, which can differ from the pre-flash `--port`). Fall back
        // to the caller-supplied port, then to a platform default.
        // FastLED/fbuild#1147: when the deployer owns post-flash port
        // discovery, an absent recovered port means there is nothing safe to
        // monitor — attaching to the stale pre-flash name (or a guessed
        // default) would target a known-dead endpoint.
        let monitor_port = if port_discovery_owned {
            match deploy_post_port.clone() {
                Some(port) => port,
                None => {
                    return (
                        StatusCode::OK,
                        Json(OperationResponse {
                            success: true,
                            usb_recovery: usb_recovery_request,
                            request_id,
                            message: format!(
                                "{} but monitor was skipped: no healthy runtime CDC endpoint was recovered after the flash",
                                deploy_prefix
                            ),
                            exit_code: 0,
                            output_file: Some(reported_output_file.clone()),
                            output_dir: reported_output_dir.clone(),
                            launch_url: None,
                            stdout: deploy_stdout,
                            stderr: deploy_stderr,
                        }),
                    );
                }
            }
        } else {
            deploy_post_port
                .clone()
                .or(deploy_port_str.clone())
                .unwrap_or_else(|| "/dev/ttyUSB0".to_string())
        };
        if deploy_post_port
            .as_deref()
            .zip(deploy_port_str.as_deref())
            .is_some_and(|(post, pre)| post != pre)
        {
            tracing::info!(
                "device re-enumerated as {} after flash (was {}); monitor attaching to {}",
                deploy_post_port.as_deref().unwrap_or(""),
                deploy_port_str.as_deref().unwrap_or(""),
                monitor_port,
            );
        }
        let baud_rate = 115200u32;

        // Open the port for monitoring.
        // FastLED/fbuild#808: timeout-bound the serial open so a wedged
        // USB CDC handle cannot leave the deploy handler waiting forever
        // after a successful flash.
        const POST_DEPLOY_OPEN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
        let open_result = tokio::time::timeout(
            POST_DEPLOY_OPEN_TIMEOUT,
            ctx.serial_manager
                .open_port(&monitor_port, baud_rate, &request_id, None, None),
        )
        .await;
        let open_err: Option<String> = match open_result {
            Ok(Ok(_)) => None,
            Ok(Err(e)) => Some(e.to_string()),
            Err(_) => Some(format!(
                "open_port({}) exceeded {}s",
                monitor_port,
                POST_DEPLOY_OPEN_TIMEOUT.as_secs()
            )),
        };
        if let Some(e) = open_err {
            return (
                StatusCode::OK,
                Json(OperationResponse {
                    success: true,
                    usb_recovery: None,
                    request_id,
                    message: format!("{} but monitor failed to open port: {}", deploy_prefix, e),
                    exit_code: 0,
                    output_file: Some(reported_output_file.clone()),
                    output_dir: reported_output_dir.clone(),
                    launch_url: None,
                    stdout: deploy_stdout,
                    stderr: deploy_stderr,
                }),
            );
        }

        // Subscribe to broadcast channel
        let mut rx = match ctx
            .serial_manager
            .attach_reader(&monitor_port, &request_id, None)
        {
            Some(rx) => rx,
            None => {
                // open_port created the session above; a close/open race can
                // drop its broadcaster before attach_reader runs. Release the
                // handle the same way the normal path below does, or it stays
                // open and the next client gets EBUSY (FastLED/fbuild#1426).
                ctx.serial_manager.detach_reader(&monitor_port, &request_id);
                if !ctx.serial_manager.has_clients(&monitor_port) {
                    ctx.serial_manager.close_port_after_grace_if_idle(
                        &monitor_port,
                        &request_id,
                        std::time::Duration::from_secs(2),
                    );
                }
                return (
                    StatusCode::OK,
                    Json(OperationResponse {
                        success: true,
                        usb_recovery: None,
                        request_id,
                        message: format!("{} but monitor could not attach reader", deploy_prefix),
                        exit_code: 0,
                        output_file: Some(reported_output_file.clone()),
                        output_dir: reported_output_dir.clone(),
                        launch_url: None,
                        stdout: deploy_stdout,
                        stderr: deploy_stderr,
                    }),
                );
            }
        };

        // #532 fold: post-deploy monitor opts out; collapse unreachable RecoverDownloadMode → Error.
        // FastLED/fbuild#808: default the post-deploy monitor to a
        // hard wall-clock ceiling when the caller didn't pass one. A
        // monitor with `monitor_timeout: None` used to leave the deploy
        // handler hanging on a quiet serial channel indefinitely.
        // Explicit caller-supplied timeouts are honoured as-is.
        const POST_DEPLOY_MONITOR_DEFAULT_TIMEOUT: f64 = 300.0;
        let post_deploy_monitor_timeout = req
            .monitor_timeout
            .or(Some(POST_DEPLOY_MONITOR_DEFAULT_TIMEOUT));
        let monitor_state = match MonitorState::try_new(
            post_deploy_monitor_timeout,
            req.monitor_halt_on_error.as_deref(),
            req.monitor_halt_on_success.as_deref(),
            req.monitor_expect.as_deref(),
            req.monitor_show_timestamp,
            false,
        ) {
            Ok(state) => state,
            // Unreachable: `validate_conditions` at the top of deploy()
            // already rejected every value `try_new` rejects. Release the
            // reader and answer 400 rather than `expect()`-panicking (#2379).
            Err(error) => {
                ctx.serial_manager.detach_reader(&monitor_port, &request_id);
                return (
                    StatusCode::BAD_REQUEST,
                    Json(OperationResponse::fail(request_id, error.to_string())),
                );
            }
        };
        let monitor_result = match run_monitor_loop(&mut rx, monitor_state).await {
            MonitorOutcome::RecoverDownloadMode { .. } => {
                unreachable!("post-deploy monitor passes auto_recover_from_download_mode=false")
            }
            other => other,
        };

        ctx.serial_manager.detach_reader(&monitor_port, &request_id);
        // Detaching the reader alone leaves the session -- and its OS serial
        // handle -- open forever, so the next client gets EBUSY on a board
        // that is enumerated and perfectly healthy. The monitor and WebSocket
        // cleanup paths both schedule the physical close here; this one did
        // not, which is why the leak only showed up after a deploy.
        // See FastLED/fbuild#1426.
        if !ctx.serial_manager.has_clients(&monitor_port) {
            ctx.serial_manager.close_port_after_grace_if_idle(
                &monitor_port,
                &request_id,
                std::time::Duration::from_secs(2),
            );
        }

        return match monitor_result {
            MonitorOutcome::Success(msg) => (
                StatusCode::OK,
                Json(OperationResponse {
                    success: true,
                    usb_recovery: None,
                    request_id,
                    message: format!("{}; monitor: {}", deploy_prefix, msg),
                    exit_code: 0,
                    output_file: Some(reported_output_file.clone()),
                    output_dir: reported_output_dir.clone(),
                    launch_url: None,
                    stdout: deploy_stdout,
                    stderr: deploy_stderr,
                }),
            ),
            MonitorOutcome::Error(msg) => (
                StatusCode::OK,
                Json(OperationResponse {
                    success: false,
                    usb_recovery: None,
                    request_id,
                    message: format!("{}; monitor error: {}", deploy_prefix, msg),
                    exit_code: 1,
                    output_file: Some(reported_output_file.clone()),
                    output_dir: reported_output_dir.clone(),
                    launch_url: None,
                    stdout: deploy_stdout,
                    stderr: deploy_stderr,
                }),
            ),
            // Eliminated by the fold above; the compiler can't narrow the type.
            MonitorOutcome::RecoverDownloadMode { .. } => unreachable!(),
            MonitorOutcome::Timeout { expect_found } => {
                let (success, code) = if expect_found {
                    (true, 0)
                } else {
                    // If expect was set and not found, that's an error
                    (
                        req.monitor_expect.is_none(),
                        if req.monitor_expect.is_none() { 0 } else { 1 },
                    )
                };
                (
                    StatusCode::OK,
                    Json(OperationResponse {
                        usb_recovery: None,
                        success,
                        request_id,
                        message: format!(
                            "{}; monitor timed out{}",
                            deploy_prefix,
                            if !expect_found && req.monitor_expect.is_some() {
                                " (expected pattern not found)"
                            } else {
                                ""
                            }
                        ),
                        exit_code: code,
                        output_file: Some(reported_output_file.clone()),
                        output_dir: reported_output_dir.clone(),
                        launch_url: None,
                        stdout: deploy_stdout,
                        stderr: deploy_stderr,
                    }),
                )
            }
        };
    }

    (
        StatusCode::OK,
        Json(OperationResponse {
            success: true,
            usb_recovery: usb_recovery_request,
            request_id,
            message: deploy_prefix,
            exit_code: 0,
            output_file: Some(reported_output_file),
            output_dir: reported_output_dir,
            launch_url: None,
            stdout: deploy_stdout,
            stderr: deploy_stderr,
        }),
    )
}

/// Post-deploy recovery/monitor port choice (FastLED/fbuild#1147).
///
/// A deployer that owns post-flash port discovery returns the only endpoint
/// that passed a fresh health + openability gate; the requested pre-flash
/// name must never be substituted when that endpoint is absent, because on
/// Windows it can be a retained `CM_PROB_PHANTOM` devnode record. Legacy
/// deployers keep the historical requested-first order.
fn resolve_recovery_port(
    port_discovery_owned: bool,
    requested: Option<String>,
    deployer_port: Option<String>,
) -> Option<String> {
    if port_discovery_owned {
        deployer_port
    } else {
        requested.or(deployer_port)
    }
}

/// Construct [`fbuild_build::BuildParams`] for the pre-deploy build step.
pub(crate) fn build_deploy_params(
    req: &DeployRequest,
    project_dir: &std::path::Path,
    env_name: &str,
    build_dir: PathBuf,
    extra_build_flags: Vec<String>,
    watch_set_cache: Option<Arc<dyn fbuild_build::build_fingerprint::WatchSetStampCache>>,
) -> fbuild_build::BuildParams {
    fbuild_build::BuildParams {
        prebuilt_libs: parse_prebuilt_policy(req.prebuilt_libs.as_deref()),
        project_dir: project_dir.to_path_buf(),
        shrink: parse_shrink_mode(req.shrink.as_deref()),
        env_name: env_name.to_string(),
        clean_all: req.clean_all,
        clean_only: false,
        clean: req.clean_build || req.clean_all,
        profile: fbuild_core::BuildProfile::Release,
        build_dir,
        verbose: req.verbose,
        jobs: None,
        generate_compiledb: false,
        compiledb_only: false,
        log_sender: None,
        symbol_analysis: false,
        symbol_analysis_path: None,
        no_timestamp: false,
        src_dir: req.src_dir.clone(),
        pio_env: req.pio_env.clone(),
        extra_build_flags,
        watch_set_cache,
        bloat_analysis: false,
        caller_path: req.caller_path.clone(),
    }
}

/// Caller-PATH snapshot for deployer construction (FastLED/fbuild#1234).
///
/// Reads the request field directly — never the pre-deploy `BuildParams`
/// (which the `skip_build` path never constructs) — so both the normal
/// build-then-deploy and the `skip_build` path hand the deployer the
/// same requesting-CLI PATH for bare-name tool spawns (esptool, avrdude,
/// teensy_loader_cli, lpc21isp).
fn deployer_caller_path(req: &DeployRequest) -> Option<String> {
    req.caller_path.clone()
}

/// The esptool the build resolved for this env (FastLED/fbuild#1616), or
/// `None` to keep the bare `esptool` PATH lookup. A resolution failure is
/// logged rather than failing the deploy: an `esptool` on PATH still works.
async fn resolve_deploy_esptool(
    project_dir: &std::path::Path,
    env_config: &std::collections::HashMap<String, String>,
) -> Option<fbuild_core::path::NormalizedPath> {
    match fbuild_build::esp32::orchestrator::resolve_deploy_esptool(project_dir, Some(env_config))
        .await
    {
        Ok(path) => path,
        Err(e) => {
            tracing::warn!("could not resolve the build's esptool ({e}); using `esptool` on PATH");
            None
        }
    }
}

fn deploy_error_response(
    request_id: String,
    error: &fbuild_core::FbuildError,
) -> OperationResponse {
    let message = format!("deploy error: {error}");
    OperationResponse {
        success: false,
        usb_recovery: None,
        request_id,
        message: message.clone(),
        exit_code: 1,
        output_file: None,
        output_dir: None,
        launch_url: None,
        stdout: None,
        stderr: Some(message),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deploy_error_response_preserves_transport_diagnostics() {
        let response = deploy_error_response(
            "request-1".to_string(),
            &fbuild_core::FbuildError::DeployFailed("RP2040 mass-storage error 1006".to_string()),
        );

        assert!(!response.success);
        assert_eq!(response.exit_code, 1);
        assert_eq!(
            response.message,
            "deploy error: deploy failed: RP2040 mass-storage error 1006"
        );
        assert_eq!(response.stderr.as_deref(), Some(response.message.as_str()));
    }

    /// FastLED/fbuild#1234: the deployer's caller PATH comes from the
    /// request itself, so a `skip_build` deploy (no `BuildParams`) carries
    /// it exactly like a normal build-then-deploy, and its absence keeps
    /// legacy daemon-env behavior.
    #[test]
    fn caller_path_reaches_deployer_on_normal_and_skip_build_requests() {
        for skip_build in [false, true] {
            let json = format!(
                r#"{{"project_dir": "/tmp/p", "skip_build": {skip_build}, "caller_path": "/opt/tools/bin"}}"#
            );
            let req: DeployRequest = serde_json::from_str(&json).unwrap();
            assert_eq!(
                deployer_caller_path(&req).as_deref(),
                Some("/opt/tools/bin"),
                "skip_build={skip_build}"
            );

            let json = format!(r#"{{"project_dir": "/tmp/p", "skip_build": {skip_build}}}"#);
            let req: DeployRequest = serde_json::from_str(&json).unwrap();
            assert_eq!(deployer_caller_path(&req), None, "skip_build={skip_build}");
        }
    }

    /// FastLED/fbuild#2335: the AVR deployer receives the project's upload
    /// flags, with `PLATFORMIO_UPLOAD_FLAGS` winning over `upload_flags`.
    #[test]
    fn avr_upload_flags_prefers_forwarded_env_then_ini() {
        use std::io::Write;
        let dir = tempfile::TempDir::new().unwrap();
        let mut ini = tempfile::NamedTempFile::new_in(dir.path()).unwrap();
        write!(
            ini,
            "[env:mega]\nplatform = atmelavr\nboard = megaatmega2560\nframework = arduino\nupload_flags = -e\n"
        )
        .unwrap();
        ini.flush().unwrap();
        let config = fbuild_config::PlatformIOConfig::from_path(ini.path()).unwrap();
        let empty = std::collections::BTreeMap::new();
        assert_eq!(
            avr_upload_flags(&empty, &config, "mega").unwrap(),
            vec!["-e"]
        );
        let forwarded = std::collections::BTreeMap::from([(
            "PLATFORMIO_UPLOAD_FLAGS".to_string(),
            "-V".to_string(),
        )]);
        assert_eq!(
            avr_upload_flags(&forwarded, &config, "mega").unwrap(),
            vec!["-V"]
        );
    }

    #[test]
    fn owned_port_discovery_never_substitutes_the_requested_preflash_port() {
        // FastLED/fbuild#1147: UF2 success + phantom CDC must not resurrect
        // the historical COM name for recovery/monitor propagation.
        assert_eq!(
            resolve_recovery_port(true, Some("COM12".to_string()), None),
            None
        );
        assert_eq!(
            resolve_recovery_port(true, Some("COM12".to_string()), Some("COM27".to_string())),
            Some("COM27".to_string())
        );
    }

    #[test]
    fn legacy_deployers_keep_requested_first_recovery_order() {
        assert_eq!(
            resolve_recovery_port(false, Some("COM3".to_string()), None),
            Some("COM3".to_string())
        );
        assert_eq!(
            resolve_recovery_port(false, Some("COM3".to_string()), Some("COM4".to_string())),
            Some("COM3".to_string())
        );
        assert_eq!(
            resolve_recovery_port(false, None, Some("COM4".to_string())),
            Some("COM4".to_string())
        );
    }
}
