//! The link half of the Arduino builder: the core archive and the executable
//! (FastLED/fbuild#1298, follow-ups 4c and 4e).
//!
//! [`crate::fqbn_compile`] turns a source into an object through the package's
//! own `recipe.*.o.pattern`. An Arduino build is not finished there — the
//! builder does three more things that are decisions, not templates:
//!
//! - **The core archive**: every object compiled from `cores/<build.core>` is
//!   appended to one archive (`core.a`) by re-running `recipe.ar.pattern` once
//!   per object. The archive is *deleted first*, because `ar rcs` appends: a
//!   stale member from an earlier build would link code that is no longer in
//!   the tree, and the linker would not say a word about it.
//! - **The executable**: `recipe.c.combine.pattern` links the caller's objects
//!   plus that one archive into `{build.path}/{build.project_name}.elf`.
//! - **The firmware images**: [`crate::fqbn_objcopy`] converts the linked
//!   ELF through every `recipe.objcopy.*.pattern` the package declares.
//! - **The pre-link hooks**: some cores compose a *build-path* input first —
//!   the Seeeduino `mbed` core runs `-E -P -x c` over
//!   `{build.variant.path}/{build.ldscript}` and then links
//!   `-T{build.path}/{build.ldscript}` — so every
//!   `recipe.hooks.linking.prelink.<n>.pattern` runs in **numeric** order
//!   before the link, and a hook that fails stops it.
//!
//! All three share the same derived-property rule as 4b: the values only a
//! build knows are derived from the package tree and the caller's paths, and a
//! `--prop` may not shadow one. `runtime.ide.version` stays the caller's,
//! because fbuild is not an Arduino IDE.
//!
//! Planning is data: a `--link` names the archive it links against, and the
//! file only has to exist when the link runs — one invocation may build the
//! archive and link it.
//!
//! The output name is not invented either: both real cores this work has been
//! proven against compose the image from `{build.path}/{build.project_name}`,
//! so the requested output must be `<name>.elf` and its stem *is*
//! `build.project_name`. A caller asking for `.bin` is refused by name rather
//! than silently getting a differently named file.

use std::collections::HashMap;
use std::path::Path;

use fbuild_core::path::NormalizedPath;
use fbuild_core::{FbuildError, Result};

use crate::fqbn::ResolvedFqbn;
use crate::fqbn_compile::{core_dir, variant_dir};
use crate::fqbn_recipe::{BuildRecipe, expand_recipe};

fn config_error(message: impl Into<String>) -> FbuildError {
    FbuildError::ConfigError(message.into())
}

/// `platform.txt` recipe that appends one object to the core archive.
pub const RECIPE_AR: &str = "recipe.ar.pattern";
/// `platform.txt` recipe that links the objects and the archive.
pub const RECIPE_COMBINE: &str = "recipe.c.combine.pattern";
/// The `platform.txt` family of hook recipes that run before the link.
///
/// Arduino writes them as `recipe.hooks.linking.prelink.<n>.pattern` and runs
/// them in **numeric** order, so `prelink.10` runs after `prelink.2`.
pub const PRELINK_HOOK_PREFIX: &str = "recipe.hooks.linking.prelink.";
/// The suffix every hook key carries.
const HOOK_PATTERN_SUFFIX: &str = ".pattern";

/// The extension a combine recipe composes, and the one this module requires.
const ELF_EXTENSION: &str = "elf";

/// One archive requested from a resolved FQBN.
pub struct ArchiveRequest<'a> {
    /// The archive `recipe.ar.pattern` writes; rebuilt from these objects only.
    pub archive: &'a Path,
    /// Objects to add, in the order given.
    pub objects: &'a [&'a Path],
    /// Caller-supplied recipe properties (`runtime.ide.version`, …).
    pub caller_props: &'a HashMap<String, String>,
}

/// One `recipe.ar.pattern` invocation: the object it adds and the command.
#[derive(Debug, Clone)]
pub struct ArchiveInvocation {
    /// The object this invocation appends.
    pub object: NormalizedPath,
    /// The recipe expanded for this object.
    pub recipe: BuildRecipe,
}

/// A planned archive: the file, and one invocation per object.
#[derive(Debug, Clone)]
pub struct ArchivePlan {
    /// The archive the invocations write.
    pub archive: NormalizedPath,
    /// One invocation per object, in caller order.
    pub invocations: Vec<ArchiveInvocation>,
}

/// What running a plan produced.
#[derive(Debug, Clone)]
pub struct ArchiveOutcome {
    /// How many `ar` invocations ran before stopping.
    pub invocations: usize,
    /// The first non-zero exit code, or 0.
    pub exit_code: i32,
    /// The failing invocation's standard error, when there was one.
    pub stderr: String,
    /// The archive's size in bytes.
    pub archive_bytes: u64,
}

impl ArchiveOutcome {
    /// True when every invocation exited 0 **and** the archive is non-empty.
    #[must_use]
    pub fn success(&self) -> bool {
        self.exit_code == 0 && self.archive_bytes > 0
    }
}

/// One link requested from a resolved FQBN.
pub struct LinkRequest<'a> {
    /// The executable to write; must be named `<name>.elf`.
    pub output: &'a Path,
    /// Objects to link, in the order given.
    pub objects: &'a [&'a Path],
    /// The core archive, when the build has one.
    pub archive: Option<&'a Path>,
    /// Caller-supplied recipe properties (`runtime.ide.version`, …).
    pub caller_props: &'a HashMap<String, String>,
}

/// A planned link: the executable, its inputs, and the command.
#[derive(Debug, Clone)]
pub struct LinkPlan {
    /// The executable `recipe.c.combine.pattern` writes.
    pub output: NormalizedPath,
    /// Objects linked, in order.
    pub objects: Vec<NormalizedPath>,
    /// The core archive, when one was given.
    pub archive: Option<NormalizedPath>,
    /// The recipe expanded for this link.
    pub recipe: BuildRecipe,
    /// Pre-link hooks, in the order they must run (numeric suffix order).
    pub hooks: Vec<BuildRecipe>,
}

impl LinkPlan {
    /// `recipe.c.combine.pattern 2 object(s) -> Blink.elf`.
    #[must_use]
    pub fn label(&self) -> String {
        format!(
            "{} {} object(s) -> {}",
            self.recipe.key,
            self.objects.len(),
            file_name(&self.output)
        )
    }
}

/// What running a link produced.
#[derive(Debug, Clone)]
pub struct LinkOutcome {
    /// The recipe and its inputs, as [`LinkPlan::label`] renders them.
    pub label: String,
    /// The linker's exit code.
    pub exit_code: i32,
    /// The linker's standard error, for the failure message.
    pub stderr: String,
    /// The executable's size in bytes.
    pub output_bytes: u64,
    /// How many pre-link hooks ran before the link was attempted.
    pub hooks: usize,
}

impl LinkOutcome {
    /// True when the linker exited 0 **and** wrote a non-empty image.
    #[must_use]
    pub fn success(&self) -> bool {
        self.exit_code == 0 && self.output_bytes > 0
    }
}

/// Plan the core archive: one `recipe.ar.pattern` expansion per object.
///
/// Every object must already exist: a single `--archive` invocation consumes
/// objects a previous `--compile` wrote, and archiving an absent file would
/// silently produce an archive with fewer members than the caller named.
/// [`plan_archive_pending`] is the form a build driver uses, where the objects
/// are this plan's own outputs.
pub fn plan_archive(
    data_dir: &Path,
    resolved: &ResolvedFqbn,
    request: &ArchiveRequest<'_>,
) -> Result<ArchivePlan> {
    plan_archive_for(data_dir, resolved, request, false)
}

/// [`plan_archive`] for objects the plan itself produces (see
/// [`crate::fqbn_build`]): they are not compiled yet, so their absence is not
/// a mistake.
pub fn plan_archive_pending(
    data_dir: &Path,
    resolved: &ResolvedFqbn,
    request: &ArchiveRequest<'_>,
) -> Result<ArchivePlan> {
    plan_archive_for(data_dir, resolved, request, true)
}

fn plan_archive_for(
    data_dir: &Path,
    resolved: &ResolvedFqbn,
    request: &ArchiveRequest<'_>,
    pending: bool,
) -> Result<ArchivePlan> {
    let archive = NormalizedPath::new(request.archive);
    if request.objects.is_empty() {
        return Err(config_error(format!(
            "FQBN `{}`: an archive needs at least one object; pass --object for each compiled unit",
            resolved.fqbn
        )));
    }
    let mut invocations: Vec<ArchiveInvocation> = Vec::with_capacity(request.objects.len());
    for object in request.objects {
        let object = checked_object(resolved, object, pending)?;
        if object.as_path() == archive.as_path() {
            return Err(config_error(format!(
                "FQBN `{}`: archive {} cannot also be one of its objects",
                resolved.fqbn,
                archive.display_slash()
            )));
        }
        let mut props = base_props(resolved, &archive)?;
        archive_props(resolved, &archive, &mut props);
        props.insert("object_file".to_string(), object.display_slash());
        merge_caller(resolved, &mut props, request.caller_props)?;
        let recipe = expand_recipe(data_dir, resolved, RECIPE_AR, &props)?;
        require_names(resolved, RECIPE_AR, &recipe, &archive)?;
        invocations.push(ArchiveInvocation { object, recipe });
    }
    Ok(ArchivePlan {
        archive,
        invocations,
    })
}

/// Plan the executable: one `recipe.c.combine.pattern` expansion.
///
/// Every object must already exist; [`plan_link_pending`] is the build
/// driver's form, where the objects are compiled by the same plan.
pub fn plan_link(
    data_dir: &Path,
    resolved: &ResolvedFqbn,
    request: &LinkRequest<'_>,
) -> Result<LinkPlan> {
    plan_link_for(data_dir, resolved, request, false)
}

/// [`plan_link`] for objects the plan itself produces (see
/// [`crate::fqbn_build`]).
pub fn plan_link_pending(
    data_dir: &Path,
    resolved: &ResolvedFqbn,
    request: &LinkRequest<'_>,
) -> Result<LinkPlan> {
    plan_link_for(data_dir, resolved, request, true)
}

fn plan_link_for(
    data_dir: &Path,
    resolved: &ResolvedFqbn,
    request: &LinkRequest<'_>,
    pending: bool,
) -> Result<LinkPlan> {
    let output = NormalizedPath::new(request.output);
    require_elf(resolved, &output)?;
    if request.objects.is_empty() {
        return Err(config_error(format!(
            "FQBN `{}`: a link needs at least one object; pass --object for each compiled unit",
            resolved.fqbn
        )));
    }
    let mut objects: Vec<NormalizedPath> = Vec::with_capacity(request.objects.len());
    for object in request.objects {
        let object = checked_object(resolved, object, pending)?;
        if object.as_path() == output.as_path() {
            return Err(config_error(format!(
                "FQBN `{}`: output {} cannot also be one of its objects",
                resolved.fqbn,
                output.display_slash()
            )));
        }
        objects.push(object);
    }
    // Before execution the archive is data: one invocation may build it and
    // link it in the same run, so a missing file is only an error when the
    // link actually needs it.
    let archive = request.archive.map(NormalizedPath::new);
    let mut props = base_props(resolved, &output)?;
    props.insert("build.project_name".to_string(), file_stem(&output));
    props.insert("object_files".to_string(), object_files_argument(&objects));
    if let Some(archive) = &archive {
        archive_props(resolved, archive, &mut props);
    }
    merge_caller(resolved, &mut props, request.caller_props)?;
    let recipe = expand_recipe(data_dir, resolved, RECIPE_COMBINE, &props)?;
    require_names(resolved, RECIPE_COMBINE, &recipe, &output)?;
    if let Some(archive) = &archive {
        require_names(resolved, RECIPE_COMBINE, &recipe, archive)?;
    }
    // The hooks see the same properties as the link, so a hook can compose
    // exactly the path the combine recipe names.
    let hooks = prelink_hooks(data_dir, resolved, &props)?;
    Ok(LinkPlan {
        output,
        objects,
        archive,
        recipe,
        hooks,
    })
}

/// Every `recipe.hooks.linking.prelink.<n>.pattern`, expanded in numeric order.
///
/// A package without hooks plans none. The order is numeric, not lexical:
/// `prelink.10` must run after `prelink.2`, which a string sort would reverse.
fn prelink_hooks(
    data_dir: &Path,
    resolved: &ResolvedFqbn,
    props: &HashMap<String, String>,
) -> Result<Vec<BuildRecipe>> {
    let mut numbered: Vec<(u32, String)> = Vec::new();
    for key in resolved.platform_props.keys() {
        let Some(middle) = key
            .strip_prefix(PRELINK_HOOK_PREFIX)
            .and_then(|rest| rest.strip_suffix(HOOK_PATTERN_SUFFIX))
        else {
            continue;
        };
        let Ok(order) = middle.parse::<u32>() else {
            continue;
        };
        numbered.push((order, key.clone()));
    }
    numbered.sort_by_key(|(order, _)| *order);
    let mut hooks: Vec<BuildRecipe> = Vec::with_capacity(numbered.len());
    for (_, key) in numbered {
        hooks.push(expand_recipe(data_dir, resolved, &key, props)?);
    }
    Ok(hooks)
}

/// Build the archive from exactly these objects.
///
/// The archive is removed first: `ar rcs` appends, so an existing file would
/// keep members from a previous build and the link would pick up code that is
/// no longer in the tree. Arduino's builder deletes it for the same reason.
pub fn archive(plan: &ArchivePlan) -> Result<ArchiveOutcome> {
    if let Some(parent) = plan.archive.as_path().parent() {
        std::fs::create_dir_all(parent).map_err(|error| {
            config_error(format!(
                "cannot create the archive directory {}: {error}",
                parent.display()
            ))
        })?;
    }
    remove_stale(&plan.archive, "archive before rebuilding it")?;
    let mut ran = 0;
    for invocation in &plan.invocations {
        let args: Vec<&str> = invocation.recipe.argv.iter().map(String::as_str).collect();
        let output = fbuild_core::subprocess::run_command_blocking(&args, None, None, None)?;
        ran += 1;
        if output.exit_code != 0 {
            return Ok(ArchiveOutcome {
                invocations: ran,
                exit_code: output.exit_code,
                stderr: output.stderr,
                archive_bytes: size_of(&plan.archive),
            });
        }
    }
    Ok(ArchiveOutcome {
        invocations: ran,
        exit_code: 0,
        stderr: String::new(),
        archive_bytes: size_of(&plan.archive),
    })
}

/// Link the planned objects (and archive) through the workspace's subprocess
/// funnel; success is exit 0 **and** a non-empty image.
pub fn link(plan: &LinkPlan) -> Result<LinkOutcome> {
    if let Some(parent) = plan.output.as_path().parent() {
        std::fs::create_dir_all(parent).map_err(|error| {
            config_error(format!(
                "cannot create the output directory {}: {error}",
                parent.display()
            ))
        })?;
    }
    if let Some(archive) = &plan.archive {
        if !archive.as_path().is_file() {
            return Err(config_error(format!(
                "archive {} does not exist; build it first (`fbuild fqbn <FQBN> --archive <a> \
                 --object <obj>… --run`) or pass --archive in the same invocation",
                archive.display_slash()
            )));
        }
    }
    // A stale image is removed for the same reason as a stale archive: a
    // linker killed after opening its output, or one that exits 0 without
    // writing, would otherwise be measured against a file from an earlier
    // build.
    remove_stale(&plan.output, "image before linking it")?;
    // Pre-link hooks first, in order: a hook that fails leaves no image, and
    // the link must not run against a half-composed input.
    for (index, hook) in plan.hooks.iter().enumerate() {
        let args: Vec<&str> = hook.argv.iter().map(String::as_str).collect();
        let output = fbuild_core::subprocess::run_command_blocking(&args, None, None, None)
            .map_err(|error| {
                config_error(format!(
                    "pre-link hook `{}` could not run: {error}",
                    hook.key
                ))
            })?;
        let ran = index + 1;
        if output.exit_code != 0 {
            return Ok(LinkOutcome {
                label: plan.label(),
                exit_code: output.exit_code,
                stderr: format!(
                    "pre-link hook `{}` exited {}; the link did not run\n{}",
                    hook.key,
                    output.exit_code,
                    output.stderr.trim_end()
                ),
                output_bytes: 0,
                hooks: ran,
            });
        }
    }
    let args: Vec<&str> = plan.recipe.argv.iter().map(String::as_str).collect();
    let output = fbuild_core::subprocess::run_command_blocking(&args, None, None, None)?;
    Ok(LinkOutcome {
        label: plan.label(),
        exit_code: output.exit_code,
        stderr: output.stderr,
        output_bytes: size_of(&plan.output),
        hooks: plan.hooks.len(),
    })
}

/// `archive_file` and `archive_file_path`, where the package does not define
/// them itself.
///
/// The real Arduino AVR core defines
/// `archive_file_path={build.path}/{archive_file}` and names it in both
/// recipes, so deriving that property would collide with the package — and
/// `archive_file` (the bare name, `core.a`) is the builder's, not the
/// package's. So: derive only what is missing, and let
/// [`require_names`] prove the command still names the archive the caller
/// asked for.
fn archive_props(
    resolved: &ResolvedFqbn,
    archive: &NormalizedPath,
    props: &mut HashMap<String, String>,
) {
    if !defined_by_package(resolved, "archive_file") {
        props.insert("archive_file".to_string(), file_name(archive));
    }
    if !defined_by_package(resolved, "archive_file_path") {
        props.insert("archive_file_path".to_string(), archive.display_slash());
    }
}

fn defined_by_package(resolved: &ResolvedFqbn, name: &str) -> bool {
    resolved.platform_props.contains_key(name) || resolved.board_props.contains_key(name)
}

/// The expanded command must name `path` as one of its arguments.
///
/// This is what keeps a package-composed path honest: the AVR core composes
/// `{build.path}/{archive_file}`, so an archive requested anywhere else would
/// be written somewhere the caller did not ask for. Refusing here is better
/// than trusting the template.
pub(crate) fn require_names(
    resolved: &ResolvedFqbn,
    key: &str,
    recipe: &BuildRecipe,
    path: &NormalizedPath,
) -> Result<()> {
    let wanted = path.display_slash();
    if recipe.argv.contains(&wanted) {
        return Ok(());
    }
    Err(config_error(format!(
        "FQBN `{}`: `{key}` expands to a command that does not name {} (the package composes \
         that path itself: `{}`)",
        resolved.fqbn, wanted, recipe.template
    )))
}

/// The properties both halves derive from the package and the output path.
///
/// `build.path` is the output's directory, `build.arch` the package's own
/// architecture uppercased, and the two `.path` values are directories this
/// package actually has — the same derivation the compile half makes.
pub(crate) fn base_props(
    resolved: &ResolvedFqbn,
    output: &NormalizedPath,
) -> Result<HashMap<String, String>> {
    let mut props: HashMap<String, String> = HashMap::new();
    props.insert(
        "build.arch".to_string(),
        resolved.package.architecture().to_ascii_uppercase(),
    );
    props.insert(
        "build.core.path".to_string(),
        core_dir(resolved)?.display_slash(),
    );
    if let Some(variant) = variant_dir(resolved)? {
        props.insert("build.variant.path".to_string(), variant.display_slash());
    }
    if let Some(parent) = output.as_path().parent() {
        props.insert(
            "build.path".to_string(),
            NormalizedPath::new(parent).display_slash(),
        );
    }
    Ok(props)
}

pub(crate) fn merge_caller(
    resolved: &ResolvedFqbn,
    props: &mut HashMap<String, String>,
    caller: &HashMap<String, String>,
) -> Result<()> {
    for (name, value) in caller {
        if props.contains_key(name) {
            return Err(config_error(format!(
                "FQBN `{}`: `--prop {name}={value}` collides with a builder-derived value for \
                 this step; `{name}` is derived from the package and the output path, so it is \
                 not a caller property",
                resolved.fqbn
            )));
        }
    }
    for (name, value) in caller {
        props.insert(name.clone(), value.clone());
    }
    Ok(())
}

/// The combine recipe composes `{build.path}/{build.project_name}.elf`, so a
/// differently named output would be written somewhere the caller did not ask
/// for.
fn require_elf(resolved: &ResolvedFqbn, output: &NormalizedPath) -> Result<()> {
    let extension = output
        .as_path()
        .extension()
        .and_then(std::ffi::OsStr::to_str)
        .unwrap_or_default();
    if extension == ELF_EXTENSION {
        return Ok(());
    }
    Err(config_error(format!(
        "FQBN `{}`: the link output must be named `<name>.elf` — `{RECIPE_COMBINE}` composes \
         `{{build.path}}/{{build.project_name}}.elf`, so {} would name a different file",
        resolved.fqbn,
        output.display_slash()
    )))
}

fn checked_object(resolved: &ResolvedFqbn, object: &Path, pending: bool) -> Result<NormalizedPath> {
    let object = NormalizedPath::new(object);
    if !pending && !object.as_path().is_file() {
        return Err(config_error(format!(
            "FQBN `{}`: object {} does not exist; compile it first (`fbuild fqbn <FQBN> \
             --compile <src> --object <obj> --run`)",
            resolved.fqbn,
            object.display_slash()
        )));
    }
    Ok(object)
}

/// `{object_files}` — one quoted path per object, in caller order.
fn object_files_argument(objects: &[NormalizedPath]) -> String {
    objects
        .iter()
        .map(|object| format!("\"{}\"", object.display_slash()))
        .collect::<Vec<String>>()
        .join(" ")
}

/// Remove a file this step is about to write, so a stale one cannot be
/// mistaken for this step's output.
pub(crate) fn remove_stale(path: &NormalizedPath, what: &str) -> Result<()> {
    match std::fs::remove_file(path.as_path()) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(config_error(format!(
            "cannot remove the stale {what} ({}): {error}",
            path.display_slash()
        ))),
    }
}

pub(crate) fn size_of(path: &NormalizedPath) -> u64 {
    std::fs::metadata(path.as_path())
        .map(|metadata| metadata.len())
        .unwrap_or(0)
}

fn file_name(path: &NormalizedPath) -> String {
    path.as_path()
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display_slash())
}

pub(crate) fn file_stem(path: &NormalizedPath) -> String {
    path.as_path()
        .file_stem()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| file_name(path))
}

#[cfg(test)]
#[path = "fqbn_link_tests.rs"]
mod tests;
