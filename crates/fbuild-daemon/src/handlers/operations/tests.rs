//! Unit tests for the operations handlers split.
//!
//! All tests previously inlined at the bottom of `operations.rs` now
//! live here. They reach into sibling submodules via `super::*`.

mod deploy_message_tests {
    //! Verifies the `/api/deploy` response message exposes the real
    //! deploy outcome (full / verify-skip / selective) instead of the
    //! generic `"deploy succeeded"`. See GitHub issue #76.
    //!
    //! These tests cover only the pure string-formatting contract; the
    //! underlying outcome computation is tested in `fbuild-deploy`.
    use fbuild_deploy::{DeployOutcome, esp32::FlashRegion};

    fn prefix_for(outcome: &DeployOutcome) -> String {
        format!("deploy succeeded ({})", outcome.describe())
    }

    #[test]
    fn full_flash_prefix() {
        assert_eq!(
            prefix_for(&DeployOutcome::FullFlash),
            "deploy succeeded (full flash)"
        );
    }

    #[test]
    fn verify_skip_prefix() {
        assert_eq!(
            prefix_for(&DeployOutcome::VerifySkip),
            "deploy succeeded (verify skipped, device already matched)"
        );
    }

    #[test]
    fn selective_flash_firmware_prefix() {
        let outcome = DeployOutcome::SelectiveFlash {
            regions: vec![FlashRegion::Firmware],
        };
        assert_eq!(
            prefix_for(&outcome),
            "deploy succeeded (selective flash: firmware)"
        );
    }

    #[test]
    fn monitor_suffix_preserved_on_selective_flash() {
        let outcome = DeployOutcome::SelectiveFlash {
            regions: vec![FlashRegion::Firmware],
        };
        let prefix = prefix_for(&outcome);
        let combined = format!("{}; monitor: ok", prefix);
        assert_eq!(
            combined,
            "deploy succeeded (selective flash: firmware); monitor: ok"
        );
    }

    #[test]
    fn monitor_error_suffix_preserved_on_verify_skip() {
        let prefix = prefix_for(&DeployOutcome::VerifySkip);
        let combined = format!("{}; monitor error: pattern matched", prefix);
        assert_eq!(
            combined,
            "deploy succeeded (verify skipped, device already matched); monitor error: pattern matched"
        );
    }
}

#[cfg(feature = "espflash-native")]
mod espflash_env_tests {
    use super::super::common::{native_verify_enabled, native_write_enabled};

    // This lock only serializes these unit tests while they mutate the
    // process environment. Production callers and any other tests reading
    // the same env vars remain unsynchronized.
    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn native_verify_defaults_on_and_allows_opt_out() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        std::env::remove_var("FBUILD_USE_ESPFLASH_VERIFY");
        assert!(native_verify_enabled());

        std::env::set_var("FBUILD_USE_ESPFLASH_VERIFY", "0");
        assert!(!native_verify_enabled());

        std::env::set_var("FBUILD_USE_ESPFLASH_VERIFY", "false");
        assert!(!native_verify_enabled());

        std::env::set_var("FBUILD_USE_ESPFLASH_VERIFY", "1");
        assert!(native_verify_enabled());
        std::env::remove_var("FBUILD_USE_ESPFLASH_VERIFY");
    }

    #[test]
    fn native_write_defaults_on_and_allows_opt_out() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        std::env::remove_var("FBUILD_USE_ESPFLASH_WRITE");
        assert!(native_write_enabled());

        std::env::set_var("FBUILD_USE_ESPFLASH_WRITE", "off");
        assert!(!native_write_enabled());

        std::env::set_var("FBUILD_USE_ESPFLASH_WRITE", "yes");
        assert!(native_write_enabled());
        std::env::remove_var("FBUILD_USE_ESPFLASH_WRITE");
    }
}

mod image_hash_memo_tests {
    //! Memo-cache correctness for [`compute_esp32_image_hash`]: the
    //! memo must *reuse* the stored hash when none of the three
    //! region files have changed, and *re-hash* when any of them
    //! changes on disk.
    use super::super::common::compute_esp32_image_hash;
    use crate::context::DaemonContext;
    use std::io::Write;
    use std::path::Path;

    fn write(path: &Path, bytes: &[u8]) {
        let mut f = std::fs::File::create(path).unwrap();
        f.write_all(bytes).unwrap();
    }

    fn fresh_ctx() -> std::sync::Arc<DaemonContext> {
        let (tx, _rx) = tokio::sync::watch::channel(false);
        std::sync::Arc::new(DaemonContext::new(8765, tx, "unknown".to_string()))
    }

    fn seed_image(dir: &Path) {
        write(&dir.join("bootloader.bin"), b"BOOT0");
        write(&dir.join("partitions.bin"), b"PART00");
        write(&dir.join("firmware.bin"), b"FW__FIRST_BUILD");
    }

    /// Second call with unchanged files must hit the memo (same
    /// result, no work). We verify the memo side by directly
    /// inspecting `ctx.image_hash_memo`.
    #[test]
    fn memo_hit_reuses_hash() {
        let tmp = tempfile::tempdir().unwrap();
        seed_image(tmp.path());
        let ctx = fresh_ctx();
        let fw = tmp.path().join("firmware.bin");

        let h1 = compute_esp32_image_hash(&ctx, &fw, 0x0, 0x8000, 0x10000).unwrap();
        assert_eq!(ctx.image_hash_memo.len(), 1);
        let h2 = compute_esp32_image_hash(&ctx, &fw, 0x0, 0x8000, 0x10000).unwrap();
        assert_eq!(h1, h2);
        assert_eq!(ctx.image_hash_memo.len(), 1, "memo must not grow on a hit");
    }

    /// When any of the three files changes on disk, the memo
    /// invalidates via `mtime` change and the hash recomputes.
    /// We assert the hash *differs* because the file contents
    /// changed — so this catches both the bytes going through the
    /// hasher AND the invalidation path.
    #[test]
    fn memo_miss_on_firmware_mtime_change() {
        let tmp = tempfile::tempdir().unwrap();
        seed_image(tmp.path());
        let ctx = fresh_ctx();
        let fw = tmp.path().join("firmware.bin");

        let h1 = compute_esp32_image_hash(&ctx, &fw, 0x0, 0x8000, 0x10000).unwrap();
        // Rewrite firmware.bin with new content; `std::fs::File::create`
        // bumps the `mtime` on Windows with enough resolution (100 ns)
        // even for sub-millisecond follow-ups.
        std::thread::sleep(std::time::Duration::from_millis(20));
        write(&fw, b"FW__SECOND_BUILD_DIFFERENT");

        let h2 = compute_esp32_image_hash(&ctx, &fw, 0x0, 0x8000, 0x10000).unwrap();
        assert_ne!(h1, h2, "content-changed image must hash to a new value");
    }

    /// Missing files on disk short-circuit to `None` — the caller
    /// falls through to the regular verify-flash path instead of
    /// trust-skipping with a stale hash. The memo must NOT store an
    /// entry for an input that couldn't be hashed.
    #[test]
    fn memo_skipped_when_inputs_missing() {
        let tmp = tempfile::tempdir().unwrap();
        // Only create firmware.bin — bootloader/partitions absent.
        write(&tmp.path().join("firmware.bin"), b"FW");
        let ctx = fresh_ctx();
        let fw = tmp.path().join("firmware.bin");

        assert!(compute_esp32_image_hash(&ctx, &fw, 0x0, 0x8000, 0x10000).is_none());
        assert_eq!(
            ctx.image_hash_memo.len(),
            0,
            "memo must not record entries for inputs that fail to hash"
        );
    }
}

mod request_project_dir_tests {
    //! A request's project dir must come out absolute, read against the
    //! caller's working directory (FastLED/fbuild#1441).
    use super::super::common::resolve_request_project_dir;
    use std::path::Path;

    #[test]
    fn relative_dir_is_joined_onto_caller_cwd() {
        let cwd = std::env::temp_dir().join("caller");
        let resolved = resolve_request_project_dir("ci/kitchensink", Some(cwd.to_str().unwrap()));
        assert!(resolved.is_absolute());
        assert_eq!(resolved, cwd.join("ci").join("kitchensink"));
    }

    #[test]
    fn absolute_dir_is_kept_as_is() {
        let abs = std::env::temp_dir().join("proj");
        let resolved = resolve_request_project_dir(abs.to_str().unwrap(), Some("/elsewhere"));
        assert_eq!(resolved, abs);
    }

    #[test]
    fn relative_dir_without_caller_cwd_is_still_absolute() {
        let resolved = resolve_request_project_dir("proj", None);
        assert!(resolved.is_absolute());
        assert!(resolved.ends_with(Path::new("proj")));
    }

    #[test]
    fn dot_resolves_to_the_caller_cwd_itself() {
        let cwd = std::env::temp_dir().join("caller");
        let resolved = resolve_request_project_dir(".", Some(cwd.to_str().unwrap()));
        assert!(resolved.is_absolute());
        // `std::path::absolute` keeps a trailing `.` component lexically on
        // some hosts; compare by components that matter.
        let components: Vec<_> = resolved.components().collect();
        let expected: Vec<_> = cwd.components().collect();
        assert_eq!(components, expected);
    }
}

mod device_lease_admission_tests {
    //! The deploy and reset handlers call
    //! [`DeviceManager::admit_operation`] on the resolved port *before*
    //! `preempt_for_deploy`, so a competing client cannot replace firmware
    //! between a lease holder's flash and its validation
    //! (FastLED/fbuild#1864). These tests drive that exact admission call
    //! through the production [`DaemonContext`] without hardware.
    use crate::context::DaemonContext;
    use std::sync::Arc;

    const PORT: &str = "/dev/ttyTEST0";

    fn ctx_with_leased_device() -> (Arc<DaemonContext>, String) {
        let (tx, _rx) = tokio::sync::watch::channel(false);
        let ctx = Arc::new(DaemonContext::new(8765, tx, "unknown".to_string()));
        ctx.device_manager.insert_test_device(PORT);
        let lease = ctx
            .device_manager
            .acquire_exclusive(PORT, "client-a", "hardware validation", true)
            .unwrap();
        (ctx, lease.lease_id)
    }

    #[test]
    fn competing_deploy_is_refused_at_admission() {
        let (ctx, lease_id) = ctx_with_leased_device();
        // Client B never acquired a lease: the deploy handler's gate refuses
        // it before `preempt_for_deploy` can close client A's port.
        let err = ctx.device_manager.admit_operation(PORT, None).unwrap_err();
        assert!(err.message().contains(&lease_id), "{}", err.message());
        assert!(err.message().contains("reserved"), "{}", err.message());
    }

    /// The `/api/monitor` route opens the port, which can reset the board, so
    /// it is refused before it touches a board another workflow holds.
    #[tokio::test]
    async fn a_monitor_request_is_refused_on_a_leased_board() {
        let (ctx, lease_id) = ctx_with_leased_device();
        let request = |lease_id: Option<&str>| {
            serde_json::from_value(serde_json::json!({
                "project_dir": "/tmp/p", "port": PORT, "lease_id": lease_id
            }))
            .unwrap()
        };
        let (status, axum::Json(response)) = super::super::monitor::monitor(
            axum::extract::State(Arc::clone(&ctx)),
            axum::Json(request(None)),
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::CONFLICT);
        assert!(response.message.contains(&lease_id), "{}", response.message);

        // The holder passes the check and then fails on the port, which does
        // not exist.
        let (status, _) = super::super::monitor::monitor(
            axum::extract::State(ctx),
            axum::Json(request(Some(&lease_id))),
        )
        .await;
        assert_ne!(status, axum::http::StatusCode::CONFLICT);
    }

    /// With the opt-in rule on, a reset on a board nobody leased never runs.
    #[tokio::test]
    async fn a_reset_needs_a_lease_when_the_machine_requires_one() {
        let (tx, _rx) = tokio::sync::watch::channel(false);
        let ctx = Arc::new(DaemonContext::new(8765, tx, "unknown".to_string()));
        ctx.device_manager.insert_test_device(PORT);
        ctx.device_manager.set_requires_lease(true).unwrap();
        let request = serde_json::from_value(serde_json::json!({"port": PORT})).unwrap();
        let (status, axum::Json(response)) =
            super::super::reset::reset_with_runner(ctx, request, |_, _, _| {
                panic!("an unleased board must not be reset")
            })
            .await;
        assert_eq!(status, axum::http::StatusCode::CONFLICT);
        assert!(
            response.message.contains("fbuild device lease"),
            "{}",
            response.message
        );
    }

    #[test]
    fn holder_deploys_and_resets_under_its_own_lease() {
        let (ctx, lease_id) = ctx_with_leased_device();
        // Same lease id admitted repeatedly: a deploy followed by a reset /
        // RPC carries the identity without a release/reacquire gap.
        ctx.device_manager
            .admit_operation(PORT, Some(&lease_id))
            .unwrap();
        ctx.device_manager
            .admit_operation(PORT, Some(&lease_id))
            .unwrap();
    }
}

mod resolve_env_platform_tests {
    //! The build, deploy and emulator handlers share one env → platform
    //! resolution and one `400` message for an unknown platform.
    use super::super::common::resolve_env_platform;
    use std::collections::HashMap;

    fn env(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect()
    }

    #[test]
    fn known_platform_resolves() {
        let env = env(&[("platform", "atmelavr"), ("board", "uno")]);
        assert_eq!(
            resolve_env_platform(&env),
            Ok(fbuild_core::Platform::AtmelAvr)
        );
    }

    #[test]
    fn unknown_platform_names_the_platform() {
        let env = env(&[("platform", "made-up-platform")]);
        assert_eq!(
            resolve_env_platform(&env),
            Err("unsupported platform: made-up-platform".to_string())
        );
    }

    #[test]
    fn missing_platform_is_unsupported() {
        assert_eq!(
            resolve_env_platform(&HashMap::new()),
            Err("unsupported platform: ".to_string())
        );
    }
}

mod unbuildable_board_tests {
    //! FastLED/fbuild#2039: a bundled board fbuild cannot build is rejected
    //! by name before the platform check, in every handler that dispatches.
    use super::super::common::resolve_env_platform;
    use std::collections::HashMap;

    fn env(platform: &str, board: &str) -> HashMap<String, String> {
        HashMap::from([
            ("platform".to_string(), platform.to_string()),
            ("board".to_string(), board.to_string()),
        ])
    }

    #[test]
    fn unsupported_platform_board_is_named() {
        assert_eq!(
            resolve_env_platform(&env("heltec-cubecell", "cubecell_board")),
            Err(
                "board 'cubecell_board' cannot be built by fbuild: its PlatformIO platform \
                 'heltec-cubecell' has no fbuild build orchestrator"
                    .to_string()
            )
        );
    }

    /// A board whose platform *does* have an orchestrator is still rejected by
    /// name when its own JSON carries an `unsupported_reason` (FastLED/fbuild#2039).
    /// The Portenta C33 used to be the example here; it became buildable in
    /// FastLED/fbuild#2054, so the remaining one is the WebAssembly board.
    #[test]
    fn rejected_board_on_supported_platform_is_named() {
        let err = resolve_env_platform(&env("wasm", "wasm")).unwrap_err();
        assert!(
            err.starts_with("board 'wasm' cannot be built by fbuild: fbuild has no WebAssembly"),
            "{err}"
        );
    }

    /// FastLED/fbuild#2042: a Zephyr-only board with `framework = arduino`
    /// is rejected by name, as PlatformIO's "This board doesn't support
    /// arduino framework!" does; the same board with no framework is not.
    #[test]
    fn board_without_the_env_framework_is_named() {
        let mut zephyr_only = env("nordicnrf52", "nrf52833_dk");
        assert_eq!(
            resolve_env_platform(&zephyr_only),
            Ok(fbuild_core::Platform::NordicNrf52)
        );
        zephyr_only.insert("framework".to_string(), "arduino".to_string());
        assert_eq!(
            resolve_env_platform(&zephyr_only),
            Err(
                "board 'nrf52833_dk' cannot be built by fbuild: it doesn't support the \
                 arduino framework (its frameworks: zephyr)"
                    .to_string()
            )
        );
        let mut arduino = env("nordicnrf52", "nrf52840_dk");
        arduino.insert("framework".to_string(), "arduino".to_string());
        assert_eq!(
            resolve_env_platform(&arduino),
            Ok(fbuild_core::Platform::NordicNrf52)
        );
    }
}

mod reset_preemption_tests {
    //! FastLED/fbuild#2319: `POST /api/reset` must clear deploy recovery
    //! pending state (`deploy_pending_ports` and `deploy_preempted_keys`) on
    //! both success and error paths so preempted `/ws/serial-monitor` sessions
    //! do not spin for 5 minutes.
    use super::super::reset;
    use super::super::reset::reset_with_runner;
    use crate::context::DaemonContext;
    use crate::models::ResetRequest;
    use axum::Json;
    use axum::extract::State;
    use axum::http::StatusCode;
    use std::sync::Arc;

    fn fresh_ctx() -> Arc<DaemonContext> {
        let (tx, _rx) = tokio::sync::watch::channel(false);
        Arc::new(DaemonContext::new(8765, tx, "unknown".to_string()))
    }

    fn reset_request(port: &str) -> ResetRequest {
        ResetRequest {
            port: port.to_string(),
            lease_id: None,
            board: None,
            verbose: false,
            request_id: Some("req-reset-test".to_string()),
            caller_pid: None,
            caller_cwd: None,
        }
    }

    #[tokio::test]
    async fn reset_clears_deploy_recovery_pending_on_error_path() {
        let ctx = fresh_ctx();
        let (status, Json(resp)) = reset(
            State(Arc::clone(&ctx)),
            Json(reset_request("COM_RESET_TEST")),
        )
        .await;

        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert!(!resp.success);
        assert!(
            !ctx.serial_manager
                .is_deploy_recovery_pending("COM_RESET_TEST"),
            "reset error path must clear deploy_pending_ports for COM_RESET_TEST"
        );
        assert!(
            !ctx.serial_manager.is_preempted("COM_RESET_TEST").await,
            "reset error path must release preemption for COM_RESET_TEST"
        );
    }

    #[tokio::test]
    async fn reset_clears_deploy_recovery_pending_on_success_path() {
        let ctx = fresh_ctx();
        let (status, Json(resp)) = reset_with_runner(
            Arc::clone(&ctx),
            reset_request("COM_RESET_TEST"),
            |_, _, _| Ok(true),
        )
        .await;

        assert_eq!(status, StatusCode::OK);
        assert!(resp.success);
        assert!(
            !ctx.serial_manager
                .is_deploy_recovery_pending("COM_RESET_TEST"),
            "reset success path must clear deploy_pending_ports for COM_RESET_TEST"
        );
        assert!(
            !ctx.serial_manager.is_preempted("COM_RESET_TEST").await,
            "reset success path must release preemption for COM_RESET_TEST"
        );
    }

    #[tokio::test]
    async fn reset_clears_deploy_recovery_pending_on_reported_failure_path() {
        let ctx = fresh_ctx();
        let (status, Json(resp)) = reset_with_runner(
            Arc::clone(&ctx),
            reset_request("COM_RESET_TEST"),
            |_, _, _| Ok(false),
        )
        .await;

        assert_eq!(status, StatusCode::OK);
        assert!(!resp.success);
        assert!(
            !ctx.serial_manager
                .is_deploy_recovery_pending("COM_RESET_TEST"),
            "reset reported-failure path must clear deploy_pending_ports"
        );
        assert!(!ctx.serial_manager.is_preempted("COM_RESET_TEST").await);
    }

    #[tokio::test]
    async fn reset_clears_deploy_recovery_pending_on_runner_panic() {
        let ctx = fresh_ctx();
        let (status, Json(resp)) = reset_with_runner(
            Arc::clone(&ctx),
            reset_request("COM_RESET_TEST"),
            |_, _, _| panic!("simulated reset driver panic"),
        )
        .await;

        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert!(!resp.success);
        assert!(
            !ctx.serial_manager
                .is_deploy_recovery_pending("COM_RESET_TEST"),
            "reset panic path must clear deploy_pending_ports"
        );
        assert!(!ctx.serial_manager.is_preempted("COM_RESET_TEST").await);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn reset_raii_guard_clears_deploy_recovery_pending_on_cancellation() {
        let ctx = fresh_ctx();
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();

        let task_ctx = Arc::clone(&ctx);
        let handle = tokio::spawn(async move {
            reset_with_runner(task_ctx, reset_request("COM_RESET_TEST"), move |_, _, _| {
                let _ = entered_tx.send(());
                let _ = release_rx.blocking_recv();
                Ok(true)
            })
            .await
        });

        entered_rx
            .await
            .expect("blocking reset runner must start after preemption");
        assert!(
            ctx.serial_manager
                .is_deploy_recovery_pending("COM_RESET_TEST"),
            "port must be marked recovery-pending while reset is in flight"
        );
        assert!(ctx.serial_manager.is_preempted("COM_RESET_TEST").await);

        // Cancel the handler task mid-flight: the RAII guard must clear state on drop.
        handle.abort();
        let _ = handle.await;

        assert!(
            !ctx.serial_manager
                .is_deploy_recovery_pending("COM_RESET_TEST"),
            "RAII guard must clear deploy_pending_ports when reset future is cancelled"
        );
        assert!(
            !ctx.serial_manager.is_preempted("COM_RESET_TEST").await,
            "RAII guard must release preemption when reset future is cancelled"
        );

        // Unblock the detached blocking thread so it exits cleanly.
        let _ = release_tx.send(());
    }
}

mod deploy_build_params_tests {
    use super::super::deploy::build_deploy_params;
    use crate::models::DeployRequest;
    use fbuild_build::prebuilt::PrebuiltPolicy;
    use fbuild_build::shrink::ShrinkMode;
    use std::path::Path;

    #[test]
    fn deploy_build_params_propagates_shrink_and_prebuilt_libs() {
        let json = r#"{
            "project_dir": "/tmp/p",
            "environment": "esp32s3",
            "shrink": "printf",
            "prebuilt_libs": "disabled"
        }"#;
        let req: DeployRequest = serde_json::from_str(json).unwrap();
        let params = build_deploy_params(
            &req,
            Path::new("/tmp/p"),
            "esp32s3",
            fbuild_paths::get_project_build_root(Path::new("/tmp/p"))
                .join("esp32s3")
                .join("release"),
            Vec::new(),
            None,
        );
        assert_eq!(params.shrink, ShrinkMode::Printf);
        assert_eq!(params.prebuilt_libs, PrebuiltPolicy::Disabled);
    }

    #[test]
    fn deploy_build_params_defaults_when_fields_omitted() {
        let json = r#"{"project_dir": "/tmp/p"}"#;
        let req: DeployRequest = serde_json::from_str(json).unwrap();
        let params = build_deploy_params(
            &req,
            Path::new("/tmp/p"),
            "uno",
            fbuild_paths::get_project_build_root(Path::new("/tmp/p"))
                .join("uno")
                .join("release"),
            Vec::new(),
            None,
        );
        assert_eq!(params.shrink, ShrinkMode::Auto);
        assert_eq!(params.prebuilt_libs, PrebuiltPolicy::Libs);
    }
}
