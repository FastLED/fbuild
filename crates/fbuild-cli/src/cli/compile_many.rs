//! `fbuild compile-many` (FastLED/fbuild#238) and the thin `fbuild ci`
//! adapter that maps `pio ci` flags onto it.

use crate::output;

/// Separator used to join `PLATFORMIO_LIB_EXTRA_DIRS` entries.
///
/// PlatformIO follows `PATH`-style conventions: ';' on Windows, ':' elsewhere.
/// Centralized here so the CLI handler and the unit tests agree.
pub fn ci_lib_extra_dirs_sep() -> &'static str {
    fbuild_core::platform::host::path_list_separator_str()
}

/// Map a single `pio ci` positional argument to a project directory.
///
/// `pio ci` lets callers point at either a sketch dir or directly at the
/// `.ino` file. fbuild's `compile-many` only takes project dirs, so a `.ino`
/// path is rewritten to its parent. Case-insensitive on the extension so
/// `Blink.INO` works on Windows where casing isn't preserved.
pub fn normalize_ci_sketch_entry(entry: &str) -> String {
    let path = std::path::Path::new(entry);
    let is_ino = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.eq_ignore_ascii_case("ino"))
        .unwrap_or(false);
    if is_ino {
        if let Some(parent) = path.parent() {
            let p = parent.to_string_lossy().to_string();
            if p.is_empty() {
                return ".".to_string();
            }
            return p;
        }
    }
    entry.to_string()
}

/// Normalize every `pio ci` positional argument.
pub fn normalize_ci_sketches(entries: &[String]) -> Vec<String> {
    entries
        .iter()
        .map(|e| normalize_ci_sketch_entry(e))
        .collect()
}

/// Build the `PLATFORMIO_*` env overlay for `fbuild ci` from `--lib` and
/// `--project-conf`. Returns an empty map when neither flag was set.
pub async fn build_ci_pio_env(
    libs: &[String],
    project_conf: Option<&str>,
) -> std::collections::HashMap<String, String> {
    let mut env = std::collections::HashMap::new();
    if !libs.is_empty() {
        let mut canonical_libs = Vec::with_capacity(libs.len());
        for lib in libs {
            let value = fbuild_core::path::canonicalize_existing(lib)
                .await
                .ok()
                .map(|p| p.as_path().to_string_lossy().to_string())
                .unwrap_or_else(|| lib.clone());
            canonical_libs.push(value);
        }
        env.insert(
            "PLATFORMIO_LIB_EXTRA_DIRS".to_string(),
            canonical_libs.join(ci_lib_extra_dirs_sep()),
        );
    }
    if let Some(conf) = project_conf {
        let canonical = fbuild_core::path::canonicalize_existing(conf)
            .await
            .ok()
            .map(|p| p.as_path().to_string_lossy().to_string())
            .unwrap_or_else(|| conf.to_string());
        env.insert("PLATFORMIO_PROJECT_CONFIG".to_string(), canonical);
    }
    env
}

pub(super) fn report_ci_build_dir(build_dir: Option<&str>) {
    if let Some(dir) = build_dir {
        output::warn(format!(
            "--build-dir {} is accepted for pio ci compatibility but not yet honored; outputs go to {}/...",
            dir,
            fbuild_paths::get_project_build_root(std::path::Path::new(".")).display()
        ));
    }
}

/// Handler for `fbuild compile-many` (FastLED/fbuild#238).
///
/// Keep both stages together in the daemon that owns the compiler cache.
pub struct CompileManyArgs {
    pub board: String,
    pub framework_jobs: Option<usize>,
    pub sketch_jobs: Option<usize>,
    pub quick: bool,
    pub release: bool,
    pub verbose: bool,
    pub shrink: fbuild_build::shrink::ShrinkMode,
    pub prebuilt_libs: fbuild_build::prebuilt::PrebuiltPolicy,
    pub diag_stage2: bool,
    pub sketches: Vec<String>,
    pub pio_env: std::collections::HashMap<String, String>,
}

pub async fn run_compile_many(args: CompileManyArgs) -> fbuild_core::Result<()> {
    use fbuild_build::compile_many::CompileManyRequest;

    let CompileManyArgs {
        board,
        framework_jobs,
        sketch_jobs,
        quick,
        release,
        verbose,
        shrink,
        prebuilt_libs,
        diag_stage2,
        sketches,
        pio_env,
    } = args;

    // CI defaults to the same release profile as `fbuild build`.
    let profile = if quick && !release {
        fbuild_core::BuildProfile::Quick
    } else {
        fbuild_core::BuildProfile::Release
    };

    // The daemon's working directory need not match the CLI's.
    let mut projects = Vec::with_capacity(sketches.len());
    for sketch in &sketches {
        projects.push(std::path::PathBuf::from(
            super::build::normalize_path(sketch).await?,
        ));
    }

    let req = CompileManyRequest {
        board: board.clone(),
        sketches: projects,
        framework_jobs,
        sketch_jobs,
        profile,
        verbose,
        shrink,
        prebuilt_libs,
        pio_env,
        diag_stage2,
    };

    let effective_framework = req
        .framework_jobs
        .unwrap_or_else(fbuild_build::compile_many::default_framework_jobs);
    let effective_sketch = req
        .sketch_jobs
        .unwrap_or_else(fbuild_build::compile_many::default_sketch_jobs);
    output::progress(format!(
        "compile-many: board={} sketches={} framework_jobs={} sketch_jobs={}",
        board,
        sketches.len(),
        effective_framework,
        effective_sketch,
    ));

    let result = send_batch(&req).await?;
    report_results(&result, diag_stage2)
}

async fn send_batch(
    req: &fbuild_build::compile_many::CompileManyRequest,
) -> fbuild_core::Result<fbuild_build::compile_many::CompileManyResult> {
    #[derive(serde::Deserialize)]
    #[serde(untagged)]
    enum Reply {
        Batch {
            #[serde(flatten)]
            result: fbuild_build::compile_many::CompileManyResult,
            stderr: Option<String>,
        },
        Rejected {
            message: String,
        },
    }
    crate::daemon_client::ensure_daemon_running().await?;
    let client = crate::daemon_client::DaemonClient::new();
    match client.post_operation("/api/compile-many", req).await? {
        Reply::Batch { result, stderr } => {
            if let Some(warning) = stderr {
                crate::output::visible_warning(warning);
            }
            Ok(result)
        }
        Reply::Rejected { message } => Err(fbuild_core::FbuildError::BuildFailed(message)),
    }
}

fn report_results(
    result: &fbuild_build::compile_many::CompileManyResult,
    diag_stage2: bool,
) -> fbuild_core::Result<()> {
    use fbuild_build::compile_many::Stage;
    // Per-sketch result map suitable for the bench summary.
    output::result("");
    output::result("compile-many results:");
    for r in &result.results {
        let stage_label = match r.stage {
            Stage::Stage1Framework => "stage1",
            Stage::Stage2Sketch => "stage2",
        };
        let status = if r.success { "OK" } else { "FAIL" };
        let log_str = r
            .log_path
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "-".to_string());
        output::result(format!(
            "  [{}] {} ({:.2}s) {}  log={}  {}",
            stage_label,
            status,
            r.build_time_secs,
            r.sketch.display(),
            log_str,
            r.message,
        ));
    }
    output::result("");
    output::result(format!(
        "compile-many summary: stage1={}/{:.2}s stage2={}/{:.2}s total={:.2}s",
        result.stage1_count,
        result.stage1_secs,
        result.stage2_count,
        result.stage2_secs,
        result.total_secs,
    ));
    if diag_stage2 {
        for r in result
            .results
            .iter()
            .filter(|r| r.stage == Stage::Stage2Sketch)
        {
            output::result(
                serde_json::json!({
                    "type": "stage2",
                    "worker": r.worker_index,
                    "sketch": r.sketch.display().to_string(),
                    "env": &r.env_name,
                    "success": r.success,
                    "seed_applied": r.seed_applied,
                    "seed_secs": r.seed_time_secs,
                    "build_secs": r.build_time_secs,
                    "log": r.log_path.as_ref().map(|p| p.display().to_string()),
                })
                .to_string(),
            );
        }
    }

    if !result.all_success {
        return Err(fbuild_core::FbuildError::BuildFailed(format!(
            "compile-many: {}/{} sketches failed",
            result.results.iter().filter(|r| !r.success).count(),
            result.results.len(),
        )));
    }
    Ok(())
}
