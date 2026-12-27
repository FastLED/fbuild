//! `fbuild fqbn <FQBN> --build <DIR> --sketch <dir>/<name>.ino` — the whole
//! vendor build in one invocation (FastLED/fbuild#1298, follow-up 5).
//!
//! The earlier flags are stages: `--compile`, `--archive`, `--link`,
//! `--objcopy` and `--upload` each plan or run one step, so the caller carries
//! every intermediate file between them. `--build` is the driver that walks
//! those same stages in the package's order — core, archive, libraries, sketch,
//! link, images — with the same recipes and the same rules, and stops at the
//! first stage that fails, naming it.
//!
//! `--build` is the one step that runs by default: a plan over every unit of a
//! core is a wall of text nobody asked for, and the point of the flag is the
//! firmware it produces. `--json` renders the same report as one document.
//!
//! ```text
//! fbuild fqbn arduino:avr:uno --sketch Blink/Blink.ino --build ./out \
//!   --prop runtime.ide.version=10607
//! ```

use fbuild_build::fqbn_build::{BuildOutcome, BuildRequest, build};
use fbuild_core::path::NormalizedPath;
use serde_json::json;

use super::fqbn_cmd::FqbnQuery;
use super::fqbn_link_cmd::resolve_with_props;

/// One `--build` request.
pub struct BuildRunCli<'a> {
    /// `build.path`: every object, the core archive, the ELF and the images.
    pub build_dir: &'a str,
}

/// Entry point: build, report, and return the process exit code.
pub fn run(query: &FqbnQuery<'_>, cli: &BuildRunCli<'_>) -> i32 {
    let outcome = run_build(query, cli);
    if query.json {
        crate::output::result_text(render_json(query, cli, &outcome));
    } else {
        crate::output::result_text(render_text(query, cli, &outcome));
    }
    match &outcome {
        Ok(outcome) if outcome.success() => 0,
        _ => 1,
    }
}

fn run_build(
    query: &FqbnQuery<'_>,
    cli: &BuildRunCli<'_>,
) -> std::result::Result<BuildOutcome, String> {
    let (data_dir, resolved, props) = resolve_with_props(query)?;
    let sketch = query
        .sketch
        .ok_or_else(|| "--build needs --sketch <dir>/<name>.ino".to_string())?;
    let roots: Vec<NormalizedPath> = query
        .library_roots
        .iter()
        .map(|root| NormalizedPath::from(root.as_str()))
        .collect();
    build(
        data_dir.as_path(),
        &resolved,
        &BuildRequest {
            sketch: std::path::Path::new(sketch),
            build_dir: std::path::Path::new(cli.build_dir),
            library_roots: &roots,
            caller_props: &props,
        },
    )
    .map_err(|error| error.to_string())
}

fn push_pair(out: &mut String, key: &str, value: &str) {
    out.push_str(key);
    out.push('=');
    out.push_str(value);
    out.push('\n');
}

fn render_text(
    query: &FqbnQuery<'_>,
    cli: &BuildRunCli<'_>,
    outcome: &std::result::Result<BuildOutcome, String>,
) -> String {
    let mut out = String::new();
    push_pair(&mut out, "fqbn", query.raw);
    push_pair(&mut out, "build_dir", cli.build_dir);
    let outcome = match outcome {
        Ok(outcome) => outcome,
        Err(reason) => {
            push_pair(&mut out, "build_error", reason);
            return out;
        }
    };
    push_pair(&mut out, "core_units", &outcome.core_units.to_string());
    push_pair(
        &mut out,
        "library_units",
        &outcome.library_units.to_string(),
    );
    push_pair(&mut out, "sketch_units", &outcome.sketch_units.to_string());
    push_pair(
        &mut out,
        "archive_bytes",
        &outcome.archive_bytes.to_string(),
    );
    push_pair(&mut out, "elf_bytes", &outcome.elf_bytes.to_string());
    for (index, bytes) in outcome.image_bytes.iter().enumerate() {
        push_pair(
            &mut out,
            &format!("image_bytes.{index}"),
            &bytes.to_string(),
        );
    }
    push_pair(&mut out, "hooks_run", &outcome.hooks.to_string());
    match &outcome.failure {
        None => push_pair(&mut out, "build_exit", "0"),
        Some(failure) => {
            push_pair(&mut out, "build_stage", failure.stage);
            push_pair(&mut out, "build_exit_code", &failure.exit_code.to_string());
            push_pair(&mut out, "build_error", &failure.detail);
            push_pair(&mut out, "build_exit", "1");
        }
    }
    out
}

fn render_json(
    query: &FqbnQuery<'_>,
    cli: &BuildRunCli<'_>,
    outcome: &std::result::Result<BuildOutcome, String>,
) -> String {
    let mut document = serde_json::Map::new();
    document.insert("fqbn".to_string(), json!(query.raw));
    document.insert("build_dir".to_string(), json!(cli.build_dir));
    match outcome {
        Ok(outcome) => {
            document.insert("core_units".to_string(), json!(outcome.core_units));
            document.insert("library_units".to_string(), json!(outcome.library_units));
            document.insert("sketch_units".to_string(), json!(outcome.sketch_units));
            document.insert("archive_bytes".to_string(), json!(outcome.archive_bytes));
            document.insert("elf_bytes".to_string(), json!(outcome.elf_bytes));
            document.insert("image_bytes".to_string(), json!(outcome.image_bytes));
            document.insert("hooks_run".to_string(), json!(outcome.hooks));
            document.insert(
                "build_exit".to_string(),
                json!(if outcome.success() { 0 } else { 1 }),
            );
            if let Some(failure) = &outcome.failure {
                document.insert("build_stage".to_string(), json!(failure.stage));
                document.insert("build_exit_code".to_string(), json!(failure.exit_code));
                document.insert("build_error".to_string(), json!(failure.detail));
            }
        }
        Err(reason) => {
            document.insert("build_error".to_string(), json!(reason));
            document.insert("build_exit".to_string(), json!(1));
        }
    }
    let mut text = serde_json::to_string_pretty(&document).unwrap_or_else(|_| "{}".to_string());
    text.push('\n');
    text
}

#[cfg(test)]
#[path = "fqbn_build_cmd_tests.rs"]
mod tests;
