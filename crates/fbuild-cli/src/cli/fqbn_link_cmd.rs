//! `fbuild fqbn --archive` and `--link` — the two steps after compiling that
//! turn objects into the image a board runs (FastLED/fbuild#1298, follow-up
//! 4c).
//!
//! Both steps are the package's own recipes, not fbuild's link policy:
//! `recipe.ar.pattern` appends one object at a time to the core archive, and
//! `recipe.c.combine.pattern` links the caller's objects plus that archive.
//! What this surface adds is the *decisions* around them:
//!
//! - the archive is rebuilt from exactly the given objects, so no member from
//!   an earlier build can survive into a link;
//! - the output must be `<name>.elf`, because both measured cores compose
//!   `{build.path}/{build.project_name}.elf` and a differently named request
//!   would write a file the caller did not ask for;
//! - the archive a link consumes is named by `--core-archive`, never by
//!   `--archive`. One flag that sometimes builds and sometimes links against a
//!   file would make "rebuild the archive" and "link this archive"
//!   indistinguishable from the command line, and a link that silently
//!   rebuilt its own input would discard the members the archive was built
//!   from.
//!
//! `--objcopy` is the step after the link: it converts the ELF through every
//! non-empty `recipe.objcopy.<ext>.pattern` the package declares
//! ([`fbuild_build::fqbn_objcopy`]). It names the *ELF*, not the images, so
//! one invocation may `--link` and `--objcopy` the file it just wrote.
//!
//! One step per invocation, in the order the Arduino builder runs them. A
//! report is in-band (`archive_error=` / `link_error=`) for the same reason the
//! compile section is: the resolution is still the answer to the query, and
//! only the exit code reports that the requested step failed.
//!
//! ```text
//! fbuild fqbn arduino:avr:uno --archive ./build/core.a --object ./build/*.o --run
//! fbuild fqbn arduino:avr:uno --link ./build/Blink.elf --object ./build/Blink.cpp.o \
//!   --core-archive ./build/core.a --run
//! ```

use std::collections::HashMap;

use fbuild_build::fqbn::{Fqbn, ResolvedFqbn, resolve as resolve_fqbn};
use fbuild_build::fqbn_link::{
    ArchiveOutcome, ArchivePlan, ArchiveRequest, LinkOutcome, LinkPlan, LinkRequest,
    archive as run_archive_step, link as run_link_step, plan_archive, plan_link,
};
use fbuild_build::fqbn_objcopy::{
    ObjcopyOutcome, ObjcopyPlan, ObjcopyRequest, objcopy as run_objcopy_step, plan_objcopy,
};
use fbuild_build::fqbn_upload::{
    UploadOutcome, UploadPlan, UploadRequest, plan_upload, upload as run_upload_step,
};
use fbuild_core::path::NormalizedPath;
use serde_json::json;

use super::fqbn_cmd::{FqbnQuery, arduino_data_dir, parse_builder_props};

/// One `--archive` or `--link` request: exactly one step per invocation.
pub struct BuildCli<'a> {
    /// Objects to archive or link, in the order given.
    pub objects: &'a [String],
    /// Rebuild this archive from `objects` through `recipe.ar.pattern`.
    pub archive: Option<&'a str>,
    /// Link `objects` (plus `core_archive`) into `<name>.elf`.
    pub link: Option<&'a str>,
    /// The core archive the link consumes — the file a previous `--archive`
    /// run wrote. Never rebuilt here.
    pub core_archive: Option<&'a str>,
    /// Convert this linked `<name>.elf` into the package's firmware images.
    pub objcopy: Option<&'a str>,
    /// Flash this firmware image through the package's own uploader.
    pub upload: Option<&'a str>,
    /// The port `{serial.port}` names. Required with `upload`.
    pub port: Option<&'a str>,
    /// Protocol selecting `upload.tool.<protocol>`.
    pub protocol: Option<&'a str>,
    /// Use the package's `…upload.params.verbose` level.
    pub upload_verbose: bool,
    /// Execute the planned command instead of only printing it.
    pub run: bool,
}

/// The step this invocation planned, plus what running it produced.
struct Steps {
    archive: Option<ArchivePlan>,
    archive_outcome: Option<ArchiveOutcome>,
    link: Option<LinkPlan>,
    link_outcome: Option<LinkOutcome>,
    objcopy: Option<ObjcopyPlan>,
    objcopy_outcome: Option<ObjcopyOutcome>,
    upload: Option<UploadPlan>,
    upload_outcome: Option<UploadOutcome>,
}

impl Steps {
    fn succeeded(&self) -> bool {
        let archive_ok = match &self.archive_outcome {
            Some(outcome) => outcome.success(),
            None => true,
        };
        let link_ok = match &self.link_outcome {
            Some(outcome) => outcome.success(),
            None => true,
        };
        let objcopy_ok = match &self.objcopy_outcome {
            Some(outcome) => outcome.success(),
            None => true,
        };
        let upload_ok = match &self.upload_outcome {
            Some(outcome) => outcome.success(),
            None => true,
        };
        archive_ok && link_ok && objcopy_ok && upload_ok
    }
}

/// Entry point: plan the step, run it when asked, report, and return the
/// process exit code.
pub fn run_steps(query: &FqbnQuery<'_>, cli: &BuildCli<'_>) -> i32 {
    let steps = plan_and_run(query, cli);
    if query.json {
        crate::output::result_text(steps_json(query.raw, &steps));
    } else {
        crate::output::result_text(steps_text(query.raw, &steps));
    }
    match &steps {
        Ok(steps) if steps.succeeded() => 0,
        _ => 1,
    }
}

fn plan_and_run(query: &FqbnQuery<'_>, cli: &BuildCli<'_>) -> Result<Steps, String> {
    let (data_dir, resolved, props) = resolve_with_props(query)?;
    let objects: Vec<&std::path::Path> = cli
        .objects
        .iter()
        .map(|object| std::path::Path::new(object.as_str()))
        .collect();

    let archive_plan = match cli.archive {
        Some(archive) => Some(
            plan_archive(
                data_dir.as_path(),
                &resolved,
                &ArchiveRequest {
                    archive: std::path::Path::new(archive),
                    objects: &objects,
                    caller_props: &props,
                },
            )
            .map_err(|error| error.to_string())?,
        ),
        None => None,
    };
    let mut archive_outcome = None;
    if let Some(plan) = &archive_plan {
        if cli.run {
            archive_outcome = Some(run_archive_step(plan).map_err(|error| error.to_string())?);
        }
    }

    let link_plan = match cli.link {
        Some(output) => Some(
            plan_link(
                data_dir.as_path(),
                &resolved,
                &LinkRequest {
                    output: std::path::Path::new(output),
                    objects: &objects,
                    archive: cli.core_archive.map(std::path::Path::new),
                    caller_props: &props,
                },
            )
            .map_err(|error| error.to_string())?,
        ),
        None => None,
    };
    let mut link_outcome = None;
    if let Some(plan) = &link_plan {
        if cli.run {
            link_outcome = Some(run_link_step(plan).map_err(|error| error.to_string())?);
        }
    }

    let objcopy_plan = match cli.objcopy {
        Some(elf) => Some(
            plan_objcopy(
                data_dir.as_path(),
                &resolved,
                &ObjcopyRequest {
                    elf: std::path::Path::new(elf),
                    caller_props: &props,
                },
            )
            .map_err(|error| error.to_string())?,
        ),
        None => None,
    };
    let mut objcopy_outcome = None;
    if let Some(plan) = &objcopy_plan {
        if cli.run {
            objcopy_outcome = Some(run_objcopy_step(plan).map_err(|error| error.to_string())?);
        }
    }
    let (upload_plan, upload_outcome) = upload_step(&data_dir, &resolved, cli, &props)?;
    Ok(Steps {
        archive: archive_plan,
        archive_outcome,
        link: link_plan,
        link_outcome,
        objcopy: objcopy_plan,
        objcopy_outcome,
        upload: upload_plan,
        upload_outcome,
    })
}

/// Plan — and, with `--run`, execute — the upload step.
///
/// Split out of [`plan_and_run`] because the uploader carries two decisions the
/// other steps do not (which tool, which port) and the function is already at
/// the clippy line bound.
fn upload_step(
    data_dir: &NormalizedPath,
    resolved: &ResolvedFqbn,
    cli: &BuildCli<'_>,
    props: &HashMap<String, String>,
) -> Result<(Option<UploadPlan>, Option<UploadOutcome>), String> {
    let Some(image) = cli.upload else {
        return Ok((None, None));
    };
    let plan = plan_upload(
        data_dir.as_path(),
        resolved,
        &UploadRequest {
            image: std::path::Path::new(image),
            port: cli.port.unwrap_or_default(),
            protocol: cli.protocol,
            verbose: cli.upload_verbose,
            caller_props: props,
        },
    )
    .map_err(|error| error.to_string())?;
    if !cli.run {
        return Ok((Some(plan), None));
    }
    let outcome = run_upload_step(&plan).map_err(|error| error.to_string())?;
    Ok((Some(plan), Some(outcome)))
}

/// Resolve the FQBN and parse the caller's `--prop` pairs, in one place so the
/// two steps cannot drift on how a property list is read.
pub(crate) fn resolve_with_props(
    query: &FqbnQuery<'_>,
) -> Result<(NormalizedPath, ResolvedFqbn, HashMap<String, String>), String> {
    let fqbn = Fqbn::parse(query.raw).map_err(|error| error.to_string())?;
    let data_dir = arduino_data_dir(query.data_dir)?;
    if !data_dir.as_path().is_dir() {
        return Err(format!(
            "Arduino data directory {} does not exist; install the package with an Arduino tool \
             or pass --arduino-data-dir",
            data_dir.display_slash()
        ));
    }
    let resolved = resolve_fqbn(data_dir.as_path(), &fqbn, query.version)
        .map_err(|error| error.to_string())?;
    let props = parse_builder_props(query.props)?;
    Ok((data_dir, resolved, props))
}

fn steps_text(raw: &str, steps: &Result<Steps, String>) -> String {
    let mut out = String::new();
    push_pair(&mut out, "fqbn", raw);
    let steps = match steps {
        Ok(steps) => steps,
        Err(reason) => {
            push_pair(&mut out, "archive_link_error", reason);
            return out;
        }
    };
    push_archive_text(&mut out, steps);
    push_link_text(&mut out, steps);
    push_objcopy_text(&mut out, steps);
    push_upload_text(&mut out, steps);
    out
}

fn push_upload_text(out: &mut String, steps: &Steps) {
    let Some(plan) = &steps.upload else {
        return;
    };
    push_pair(out, "upload_image", &plan.image.display_slash());
    push_pair(out, "upload_tool", &plan.tool);
    push_pair(out, "upload_recipe", &plan.key);
    push_pair(out, "upload_port", &plan.port);
    push_pair(out, "upload_command", &plan.recipe.command);
    let Some(outcome) = &steps.upload_outcome else {
        return;
    };
    push_pair(out, "upload_exit", &outcome.exit_code.to_string());
    if !outcome.success() {
        let detail = if outcome.stderr.trim().is_empty() {
            outcome.stdout.trim_end()
        } else {
            outcome.stderr.trim_end()
        };
        if !detail.is_empty() {
            out.push_str("# uploader output\n");
            out.push_str(detail);
            out.push('\n');
        }
    }
}

fn push_objcopy_text(out: &mut String, steps: &Steps) {
    let Some(plan) = &steps.objcopy else {
        return;
    };
    push_pair(out, "objcopy_elf", &plan.elf.display_slash());
    push_pair(out, "objcopy_images", &plan.images.len().to_string());
    for (index, image) in plan.images.iter().enumerate() {
        push_pair(
            out,
            &format!("objcopy_image.{index}"),
            &image.path.display_slash(),
        );
        push_pair(out, &format!("objcopy_recipe.{index}"), &image.recipe.key);
        push_pair(
            out,
            &format!("objcopy_command.{index}"),
            &image.recipe.command,
        );
    }
    let Some(outcome) = &steps.objcopy_outcome else {
        return;
    };
    push_pair(out, "objcopy_invocations", &outcome.invocations.to_string());
    push_pair(out, "objcopy_exit", &outcome.exit_code.to_string());
    push_pair(out, "objcopy_written", &outcome.written.to_string());
    for (index, bytes) in outcome.image_bytes.iter().enumerate() {
        push_pair(out, &format!("objcopy_bytes.{index}"), &bytes.to_string());
    }
    if !outcome.success() && !outcome.stderr.trim().is_empty() {
        out.push_str("# objcopy stderr\n");
        out.push_str(outcome.stderr.trim_end());
        out.push('\n');
    }
}

fn push_archive_text(out: &mut String, steps: &Steps) {
    let Some(plan) = &steps.archive else {
        return;
    };
    push_pair(out, "archive_file", &plan.archive.display_slash());
    push_pair(out, "archive_recipe", "recipe.ar.pattern");
    push_pair(out, "archive_objects", &plan.invocations.len().to_string());
    for (index, invocation) in plan.invocations.iter().enumerate() {
        push_pair(
            out,
            &format!("archive_object.{index}"),
            &invocation.object.display_slash(),
        );
        push_pair(
            out,
            &format!("archive_command.{index}"),
            &invocation.recipe.command,
        );
    }
    let Some(outcome) = &steps.archive_outcome else {
        return;
    };
    push_pair(out, "archive_invocations", &outcome.invocations.to_string());
    push_pair(out, "archive_exit", &outcome.exit_code.to_string());
    push_pair(out, "archive_bytes", &outcome.archive_bytes.to_string());
    if !outcome.success() && !outcome.stderr.trim().is_empty() {
        out.push_str("# archive stderr\n");
        out.push_str(outcome.stderr.trim_end());
        out.push('\n');
    }
}

fn push_link_text(out: &mut String, steps: &Steps) {
    let Some(plan) = &steps.link else {
        return;
    };
    push_pair(out, "link_output", &plan.output.display_slash());
    push_pair(out, "link_recipe", "recipe.c.combine.pattern");
    push_pair(out, "link_objects", &plan.objects.len().to_string());
    for (index, object) in plan.objects.iter().enumerate() {
        push_pair(
            out,
            &format!("link_object.{index}"),
            &object.display_slash(),
        );
    }
    if let Some(archive) = &plan.archive {
        push_pair(out, "link_archive", &archive.display_slash());
    }
    push_pair(out, "link_hooks", &plan.hooks.len().to_string());
    for (index, hook) in plan.hooks.iter().enumerate() {
        push_pair(out, &format!("link_hook.{index}"), &hook.command);
    }
    push_pair(out, "link_command", &plan.recipe.command);
    let Some(outcome) = &steps.link_outcome else {
        return;
    };
    push_pair(out, "link_exit", &outcome.exit_code.to_string());
    push_pair(out, "link_bytes", &outcome.output_bytes.to_string());
    push_pair(out, "link_hooks_run", &outcome.hooks.to_string());
    if !outcome.success() && !outcome.stderr.trim().is_empty() {
        out.push_str("# linker stderr\n");
        out.push_str(outcome.stderr.trim_end());
        out.push('\n');
    }
}

fn steps_json(raw: &str, steps: &Result<Steps, String>) -> String {
    let document = match steps {
        Ok(steps) => json!({
            "fqbn": raw,
            "archive": steps.archive.as_ref().map(|plan| archive_json(plan, steps)),
            "link": steps.link.as_ref().map(|plan| link_json(plan, steps)),
            "objcopy": steps.objcopy.as_ref().map(|plan| objcopy_json(plan, steps)),
            "upload": steps.upload.as_ref().map(|plan| upload_json(plan, steps)),
            "archive_link_error": serde_json::Value::Null,
        }),
        Err(reason) => json!({
            "fqbn": raw,
            "archive": serde_json::Value::Null,
            "link": serde_json::Value::Null,
            "objcopy": serde_json::Value::Null,
            "upload": serde_json::Value::Null,
            "archive_link_error": reason,
        }),
    };
    let mut text = serde_json::to_string_pretty(&document).unwrap_or_default();
    text.push('\n');
    text
}

fn archive_json(plan: &ArchivePlan, steps: &Steps) -> serde_json::Value {
    json!({
        "file": plan.archive.display_slash(),
        "recipe": "recipe.ar.pattern",
        "objects": plan
            .invocations
            .iter()
            .map(|invocation| invocation.object.display_slash())
            .collect::<Vec<String>>(),
        "commands": plan
            .invocations
            .iter()
            .map(|invocation| invocation.recipe.command.clone())
            .collect::<Vec<String>>(),
        "outcome": steps.archive_outcome.as_ref().map(archive_outcome_json),
    })
}

fn link_json(plan: &LinkPlan, steps: &Steps) -> serde_json::Value {
    json!({
        "output": plan.output.display_slash(),
        "recipe": "recipe.c.combine.pattern",
        "objects": plan
            .objects
            .iter()
            .map(NormalizedPath::display_slash)
            .collect::<Vec<String>>(),
        "archive": plan.archive.as_ref().map(NormalizedPath::display_slash),
        "hooks": plan
            .hooks
            .iter()
            .map(|hook| hook.command.clone())
            .collect::<Vec<String>>(),
        "command": plan.recipe.command,
        "argv": plan.recipe.argv,
        "outcome": steps.link_outcome.as_ref().map(link_outcome_json),
    })
}

fn archive_outcome_json(outcome: &ArchiveOutcome) -> serde_json::Value {
    json!({
        "invocations": outcome.invocations,
        "exit_code": outcome.exit_code,
        "archive_bytes": outcome.archive_bytes,
        "success": outcome.success(),
        "stderr": outcome.stderr,
    })
}

fn link_outcome_json(outcome: &LinkOutcome) -> serde_json::Value {
    json!({
        "label": outcome.label,
        "exit_code": outcome.exit_code,
        "output_bytes": outcome.output_bytes,
        "hooks": outcome.hooks,
        "success": outcome.success(),
        "stderr": outcome.stderr,
    })
}

fn objcopy_json(plan: &ObjcopyPlan, steps: &Steps) -> serde_json::Value {
    json!({
        "elf": plan.elf.display_slash(),
        "images": plan
            .images
            .iter()
            .map(|image| json!({
                "path": image.path.display_slash(),
                "recipe": image.recipe.key,
                "command": image.recipe.command,
            }))
            .collect::<Vec<serde_json::Value>>(),
        "outcome": steps.objcopy_outcome.as_ref().map(objcopy_outcome_json),
    })
}

fn upload_json(plan: &UploadPlan, steps: &Steps) -> serde_json::Value {
    json!({
        "image": plan.image.display_slash(),
        "tool": plan.tool,
        "recipe": plan.key,
        "port": plan.port,
        "command": plan.recipe.command,
        "argv": plan.recipe.argv,
        "outcome": steps.upload_outcome.as_ref().map(upload_outcome_json),
    })
}

fn upload_outcome_json(outcome: &UploadOutcome) -> serde_json::Value {
    json!({
        "exit_code": outcome.exit_code,
        "success": outcome.success(),
        "stdout": outcome.stdout,
        "stderr": outcome.stderr,
    })
}

fn objcopy_outcome_json(outcome: &ObjcopyOutcome) -> serde_json::Value {
    json!({
        "invocations": outcome.invocations,
        "exit_code": outcome.exit_code,
        "images": outcome.images,
        "written": outcome.written,
        "image_bytes": outcome.image_bytes,
        "success": outcome.success(),
        "stderr": outcome.stderr,
    })
}

fn push_pair(out: &mut String, key: &str, value: &str) {
    out.push_str(key);
    out.push('=');
    out.push_str(value);
    out.push('\n');
}

#[cfg(test)]
#[path = "fqbn_link_cmd_tests.rs"]
mod tests;
