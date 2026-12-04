//! The flashing half of the Arduino builder: `tools.<tool>.upload.pattern`
//! (FastLED/fbuild#1298, follow-up 4g).
//!
//! A build ends with firmware images (`--objcopy`), and Arduino's *last* step
//! hands one of them to the package's uploader. The template, the tool and the
//! parameters are all the package's:
//!
//! ```text
//! boards.txt    uno.upload.tool=avrdude
//!               uno.upload.tool.default=avrdude
//!               uno.upload.protocol=arduino
//!               uno.upload.speed=115200
//! platform.txt  tools.avrdude.path={runtime.tools.avrdude.path}
//!               tools.avrdude.cmd.path={path}/bin/avrdude
//!               tools.avrdude.config.path={path}/etc/avrdude.conf
//!               tools.avrdude.upload.params.verbose=-v
//!               tools.avrdude.upload.params.quiet=-q -q
//!               tools.avrdude.upload.verify=
//!               tools.avrdude.upload.pattern="{cmd.path}" "-C{config.path}" \
//!                 {upload.verbose} {upload.verify} -p{build.mcu} \
//!                 -c{upload.protocol} "-P{serial.port}" -b{upload.speed} \
//!                 -D "-Uflash:w:{build.path}/{build.project_name}.hex:i"
//! ```
//!
//! Three decisions are the builder's, and each one is a rule rather than a
//! guess:
//!
//! - **Which tool.** `upload.tool.<protocol>` when a protocol is named (the Uno
//!   declares `upload.tool.network=arduino_ota` beside its serial uploader),
//!   else `upload.tool.default`, else `upload.tool`. A package that declares
//!   none is refused with the keys it does declare, because uploading through
//!   the wrong programme is not recoverable by reading the output.
//! - **Which port.** `{serial.port}` is never invented: the caller names it,
//!   and the plan carries it. A plan for a hypothetical device would be a
//!   command line nobody can audit.
//! - **Verbosity and verify.** `{upload.verbose}` is
//!   `tools.<tool>.upload.params.<level>` for the requested level, and
//!   `{upload.verify}` is `tools.<tool>.upload.verify` — the Arduino builder
//!   defines both, and the AVR core declares `verify` **empty**, so an empty
//!   value here is the package's own declaration, not an invented default.
//!
//! Nothing is executed by [`plan_upload`]. [`upload`] runs the planned command
//! and reports the tool's own exit code; it never retries, because a flash that
//! half-succeeded must be re-flashed deliberately, not automatically.

use std::collections::HashMap;
use std::path::Path;

use fbuild_core::path::NormalizedPath;
use fbuild_core::{FbuildError, Result};

use crate::fqbn::ResolvedFqbn;
use crate::fqbn_link::{base_props, file_stem, merge_caller};
use crate::fqbn_recipe::{BuildRecipe, expand_scoped_recipe};

fn config_error(message: impl Into<String>) -> FbuildError {
    FbuildError::ConfigError(message.into())
}

/// The board property that names the uploader for a protocol.
pub const UPLOAD_TOOL_KEY: &str = "upload.tool";
/// Name of the protocol a caller may select (`serial`, `network`, …).
pub const UPLOAD_TOOL_PREFIX: &str = "upload.tool.";
/// The protocol used when the caller names none.
pub const DEFAULT_PROTOCOL: &str = "default";
/// Prefix of a tool's patterns in `platform.txt`.
pub const TOOLS_PREFIX: &str = "tools.";
/// Suffix of the upload pattern.
pub const UPLOAD_PATTERN_SUFFIX: &str = ".upload.pattern";

/// One upload request: the image to flash, and the port to flash it on.
pub struct UploadRequest<'a> {
    /// The firmware image (`<name>.hex`, `<name>.bin`, …), never the ELF.
    pub image: &'a Path,
    /// The serial port or network address the uploader is given, e.g.
    /// `/dev/ttyACM0` or `192.168.1.50`.
    pub port: &'a str,
    /// Protocol selecting `upload.tool.<protocol>`; `None` means
    /// `upload.tool.default` (falling back to `upload.tool`).
    pub protocol: Option<&'a str>,
    /// Use `tools.<tool>.upload.params.verbose` instead of `…params.quiet`.
    pub verbose: bool,
    /// Caller-supplied properties (`runtime.ide.version`, …).
    pub caller_props: &'a HashMap<String, String>,
}

/// A planned upload: the tool, the image, and the command that would run.
#[derive(Debug, Clone)]
pub struct UploadPlan {
    /// The image the uploader reads.
    pub image: NormalizedPath,
    /// The uploader selected from `upload.tool[.<protocol>]`.
    pub tool: String,
    /// The `platform.txt` key that was expanded.
    pub key: String,
    /// The port the command names.
    pub port: String,
    /// The recipe, expanded for this board, image and port.
    pub recipe: BuildRecipe,
}

impl UploadPlan {
    /// `avrdude uploads Blink.hex to /dev/ttyACM0`.
    #[must_use]
    pub fn label(&self) -> String {
        format!(
            "{} uploads {} to {}",
            self.tool,
            self.image.as_path().file_name().map_or_else(
                || self.image.display_slash(),
                |name| name.to_string_lossy().into_owned()
            ),
            self.port
        )
    }
}

/// What running a plan produced.
#[derive(Debug, Clone)]
pub struct UploadOutcome {
    /// The uploader's exit code.
    pub exit_code: i32,
    /// The uploader's standard output.
    pub stdout: String,
    /// The uploader's standard error.
    pub stderr: String,
}

impl UploadOutcome {
    /// True when the uploader reported success.
    #[must_use]
    pub fn success(&self) -> bool {
        self.exit_code == 0
    }
}

/// Plan the upload of `request.image` through the package's own uploader.
pub fn plan_upload(
    data_dir: &Path,
    resolved: &ResolvedFqbn,
    request: &UploadRequest<'_>,
) -> Result<UploadPlan> {
    let image = NormalizedPath::new(request.image);
    require_image(&image)?;
    let tool = select_tool(resolved, request.protocol)?;
    let key = format!("{TOOLS_PREFIX}{tool}{UPLOAD_PATTERN_SUFFIX}");
    require_pattern(resolved, &tool, &key)?;
    let port = require_port(resolved, request.port)?;
    let mut props = base_props(resolved, &image)?;
    props.insert("build.project_name".to_string(), file_stem(&image));
    props.insert("serial.port".to_string(), port.clone());
    props.insert("serial.port.file".to_string(), port_file(&port));
    upload_params(resolved, &tool, request.verbose, &mut props);
    merge_caller(resolved, &mut props, request.caller_props)?;
    let recipe = expand_scoped_recipe(
        data_dir,
        resolved,
        &key,
        &props,
        &format!("{TOOLS_PREFIX}{tool}."),
    )?;
    require_mentions(resolved, &key, &recipe, &image)?;
    Ok(UploadPlan {
        image,
        tool,
        key,
        port,
        recipe,
    })
}

/// Run the plan; the exit code is the uploader's, and nothing is retried.
pub fn upload(plan: &UploadPlan) -> Result<UploadOutcome> {
    if !plan.image.as_path().is_file() {
        return Err(config_error(format!(
            "{} does not exist; build it first (`fbuild fqbn <FQBN> --objcopy <name>.elf --run`)",
            plan.image.display_slash()
        )));
    }
    let args: Vec<&str> = plan.recipe.argv.iter().map(String::as_str).collect();
    let output = fbuild_core::subprocess::run_command_blocking(&args, None, None, None)
        .map_err(|error| config_error(format!("`{}` could not run: {error}", plan.key)))?;
    Ok(UploadOutcome {
        exit_code: output.exit_code,
        stdout: output.stdout,
        stderr: output.stderr,
    })
}

/// The tool named by `upload.tool.<protocol>`, else `upload.tool.default`,
/// else `upload.tool`.
///
/// A board property wins over a platform one, which is already how
/// [`ResolvedFqbn`] overlays them; the lookup here is only about *which key*.
fn select_tool(resolved: &ResolvedFqbn, protocol: Option<&str>) -> Result<String> {
    let protocol = protocol.filter(|name| !name.trim().is_empty());
    let mut wanted: Vec<String> = Vec::with_capacity(2);
    if let Some(protocol) = protocol {
        wanted.push(format!("{UPLOAD_TOOL_PREFIX}{protocol}"));
    }
    wanted.push(format!("{UPLOAD_TOOL_PREFIX}{DEFAULT_PROTOCOL}"));
    wanted.push(UPLOAD_TOOL_KEY.to_string());
    for key in &wanted {
        if let Some(tool) = property(resolved, key) {
            return Ok(tool.trim().to_string()).and_then(|tool| {
                if tool.is_empty() {
                    Err(config_error(format!(
                        "FQBN `{}`: `{key}` is declared empty; name the uploader it selects",
                        resolved.fqbn
                    )))
                } else {
                    Ok(tool)
                }
            });
        }
    }
    let named = protocol.map_or(String::new(), |p| format!(" for protocol `{p}`"));
    Err(config_error(format!(
        "FQBN `{}`: the board declares no {named} uploader — expected one of {} (declared: {})",
        resolved.fqbn,
        wanted.join(", "),
        summarize(&declared_tool_keys(resolved))
    )))
}

/// The pattern a package must declare to upload through `tool`.
fn require_pattern(resolved: &ResolvedFqbn, tool: &str, key: &str) -> Result<()> {
    match property(resolved, key) {
        Some(template) if !template.trim().is_empty() => Ok(()),
        Some(_) => Err(config_error(format!(
            "FQBN `{}`: `{key}` is declared empty, so the `{tool}` uploader has no command \
             (declared upload patterns: {})",
            resolved.fqbn,
            summarize(&upload_patterns(resolved))
        ))),
        None => Err(config_error(format!(
            "FQBN `{}`: {} declares no `{key}` (declared upload patterns: {})",
            resolved.fqbn,
            resolved.platform_txt.display_slash(),
            summarize(&upload_patterns(resolved))
        ))),
    }
}

/// `{serial.port}` is the caller's, never a default.
fn require_port(resolved: &ResolvedFqbn, port: &str) -> Result<String> {
    let port = port.trim();
    if port.is_empty() {
        return Err(config_error(format!(
            "FQBN `{}`: the upload command names `{{serial.port}}`; pass the port or address to \
             flash (e.g. --port /dev/ttyACM0). fbuild does not invent one — a port that is not \
             the caller's is a command line nobody can audit",
            resolved.fqbn
        )));
    }
    Ok(port.to_string())
}

/// `{upload.verbose}` and `{upload.verify}`, as the package declares them.
///
/// `verify` is inserted even when the package declares it **empty**: the AVR
/// core says `tools.avrdude.upload.verify=` and expects `-V` to come from the
/// IDE, so an empty `{upload.verify}` is the package's own value. `verbose` is
/// only inserted when the requested level is declared — otherwise the expansion
/// must fail by name, not silently drop the flag.
fn upload_params(
    resolved: &ResolvedFqbn,
    tool: &str,
    verbose: bool,
    props: &mut HashMap<String, String>,
) {
    let level = if verbose { "verbose" } else { "quiet" };
    let key = format!("{TOOLS_PREFIX}{tool}.upload.params.{level}");
    if let Some(value) = property(resolved, &key) {
        props.insert("upload.verbose".to_string(), value);
    }
    let verify = format!("{TOOLS_PREFIX}{tool}.upload.verify");
    if let Some(value) = property(resolved, &verify) {
        props.insert("upload.verify".to_string(), value);
    }
}

/// The expanded command must name `image` — as part of an argument, not as a
/// whole one.
///
/// Unlike an archive or a link output, a flash tool is handed the image inside
/// a larger argument: the real AVR recipe ends `-Uflash:w:{build.path}/\
/// {build.project_name}.hex:i`, where `:i` (Intel HEX) is part of the same
/// token. Requiring exact equality would refuse every real AVR upload, so the
/// rule is that some argument *contains* the image path, bounded on both sides
/// by something that cannot be part of a path — start/end of the argument, or
/// `:`, `=`, a quote, a space. A recipe that names a different file still
/// fails, and `Blink.hex` does not match `Blink.hex.bak`.
fn require_mentions(
    resolved: &ResolvedFqbn,
    key: &str,
    recipe: &BuildRecipe,
    image: &NormalizedPath,
) -> Result<()> {
    let wanted = image.display_slash();
    if recipe
        .argv
        .iter()
        .any(|argument| mentions(argument, &wanted))
    {
        return Ok(());
    }
    Err(config_error(format!(
        "FQBN `{}`: `{key}` expands to a command that does not name {} (the package composes \
         that path itself: `{}`)",
        resolved.fqbn, wanted, recipe.template
    )))
}

fn mentions(argument: &str, path: &str) -> bool {
    let mut from = 0;
    while let Some(offset) = argument[from..].find(path) {
        let start = from + offset;
        let end = start + path.len();
        let before_is_path = argument[..start]
            .chars()
            .next_back()
            .is_some_and(is_path_character);
        let after_is_path = argument[end..]
            .chars()
            .next()
            .is_some_and(is_path_character);
        if !before_is_path && !after_is_path {
            return true;
        }
        from = end;
    }
    false
}

/// Characters that may extend a path token. `:` is excluded on purpose: it is
/// the `-Uflash:w:<path>:i` separator, not part of the file name.
fn is_path_character(character: char) -> bool {
    character.is_ascii_alphanumeric() || matches!(character, '.' | '_' | '-' | '/' | '\\')
}

/// The image must exist and must not be the ELF: a board flashes the converted
/// image, and naming the ELF would produce a command that runs and fails.
fn require_image(image: &NormalizedPath) -> Result<()> {
    if !image.as_path().is_file() {
        return Err(config_error(format!(
            "{} does not exist; convert the linked ELF first (`fbuild fqbn <FQBN> --objcopy \
             <name>.elf --run`) and name the image it wrote",
            image.display_slash()
        )));
    }
    if image
        .as_path()
        .extension()
        .and_then(std::ffi::OsStr::to_str)
        == Some("elf")
    {
        return Err(config_error(format!(
            "{} is an ELF; an uploader flashes the image the `recipe.objcopy.*` step wrote \
             (`.hex`, `.bin`, …), not the ELF",
            image.display_slash()
        )));
    }
    Ok(())
}

/// `{serial.port.file}` — the last path component of the port.
fn port_file(port: &str) -> String {
    Path::new(port).file_name().map_or_else(
        || port.to_string(),
        |name| name.to_string_lossy().into_owned(),
    )
}

fn property(resolved: &ResolvedFqbn, key: &str) -> Option<String> {
    resolved
        .board_props
        .get(key)
        .or_else(|| resolved.platform_props.get(key))
        .cloned()
}

fn declared_tool_keys(resolved: &ResolvedFqbn) -> Vec<String> {
    let mut keys: Vec<String> = resolved
        .board_props
        .keys()
        .chain(resolved.platform_props.keys())
        .filter(|key| *key == UPLOAD_TOOL_KEY || key.starts_with(UPLOAD_TOOL_PREFIX))
        .cloned()
        .collect();
    keys.sort();
    keys.dedup();
    keys
}

fn upload_patterns(resolved: &ResolvedFqbn) -> Vec<String> {
    let mut keys: Vec<String> = resolved
        .platform_props
        .keys()
        .filter(|key| key.starts_with(TOOLS_PREFIX) && key.ends_with(UPLOAD_PATTERN_SUFFIX))
        .cloned()
        .collect();
    keys.sort();
    keys
}

fn summarize(keys: &[String]) -> String {
    const SHOWN: usize = 6;
    if keys.is_empty() {
        return "none".to_string();
    }
    if keys.len() <= SHOWN {
        return keys.join(", ");
    }
    format!("{}, … ({} total)", keys[..SHOWN].join(", "), keys.len())
}

#[cfg(test)]
#[path = "fqbn_upload_tests.rs"]
mod tests;
