//! The whole vendor build, from an FQBN to flashable firmware (FastLED/fbuild
//! #1298, follow-up 5).
//!
//! The earlier follow-ups each answer one question the Arduino builder asks —
//! which board (4a), which recipe and command (4b), which libraries (4h), how
//! to archive and link (4c), what to convert the ELF into (4f), how to flash it
//! (4g). This module is the conductor: it walks the same stages in the same
//! order and hands each one the output of the one before, so `fbuild` can build
//! a vendor core it never knew how to drive.
//!
//! ```text
//! prebuild hooks
//! core sources  -> core/<rel>.o            (one recipe.*.o per source)
//!               -> core.a                  (recipe.ar.pattern, rebuilt)
//! libraries     -> libraries/<name>/<rel>.o
//! sketch        -> sketch/<name>.ino.cpp.o (+ the sketch's own non-.ino sources)
//! link          -> <name>.elf             (recipe.c.combine.pattern + prelink hooks)
//! objcopy       -> <name>.<ext> …           (recipe.objcopy.* in name order)
//! postbuild hooks
//! ```
//!
//! The stages are the package's, not fbuild's: every command comes from
//! `platform.txt` through [`crate::fqbn_recipe`], and the only decisions here
//! are the ones the Arduino builder also makes — where each object lives, what
//! `build.path` and `build.project_name` are, and which libraries the sketch
//! needs.
//!
//! Three rules are inherited rather than re-derived, because a second copy of a
//! rule is a second answer:
//!
//! - **Library selection** is [`crate::fqbn_libraries::plan_for_sketch`], the
//!   same resolver `--sketch` reports.
//! - **Sketch preprocessing** is [`crate::fqbn_compile::plan_unit`] on a `.ino`,
//!   which runs the shared [`crate::source_scanner`] — tab order, hoisted
//!   includes, prototypes — instead of re-implementing it.
//! - **Archive and link** are [`crate::fqbn_link`], including its numeric
//!   pre-link hook order.
//!
//! Planning and running are separate, as they are for every other step here: a
//! [`BuildPlan`] is data (units, include directories, the ELF, the images) and
//! [`build`] is the only function that spawns. That is what lets the whole
//! composition be tested without a toolchain on any host.
//!
//! Hook stages this driver runs are `prebuild`, `libraries.prebuild`,
//! `sketch.prebuild`, `linking.prelink` (inside the link), `linking.postlink`
//! and `postbuild`. A package that declares a hook in any *other* stage is
//! refused by key: a build that silently skipped a stage's hook would produce
//! firmware the vendor did not describe, and the refusal names the stage so it
//! can be implemented deliberately.

use std::collections::HashMap;
use std::path::Path;

use fbuild_core::path::NormalizedPath;
use fbuild_core::{FbuildError, Result};

use crate::fqbn::ResolvedFqbn;
use crate::fqbn_compile::{
    CompileOutcome, CompileUnit, UnitRequest, compile, core_dir, core_sources, includes_argument,
    plan_unit_in, recipe_key_for_source, variant_dir,
};
use crate::fqbn_libraries::{LibrarySelection, core_include_dirs, plan_for_sketch};
use crate::fqbn_link::{
    ArchiveOutcome, ArchivePlan, LinkOutcome, LinkPlan, archive, base_props, file_stem, link,
    merge_caller, plan_archive_pending, plan_link_pending,
};
use crate::fqbn_objcopy::{ObjcopyOutcome, ObjcopyPlan, ObjcopyRequest, objcopy, plan_objcopy};
use crate::fqbn_recipe::{BuildRecipe, expand_recipe};

fn config_error(message: impl Into<String>) -> FbuildError {
    FbuildError::ConfigError(message.into())
}

/// Subdirectory of `build.path` holding the core's objects and archive.
pub const CORE_BUILD_DIR: &str = "core";
/// Subdirectory of `build.path` holding library objects.
pub const LIBRARIES_BUILD_DIR: &str = "libraries";
/// Subdirectory of `build.path` holding the sketch's objects and generated tab.
pub const SKETCH_BUILD_DIR: &str = "sketch";
/// The core archive inside `build.path`.
pub const CORE_ARCHIVE: &str = "core.a";
/// Prefix of every hook key in `platform.txt`.
pub const HOOK_PREFIX: &str = "recipe.hooks.";
/// The suffix every hook key carries.
const HOOK_SUFFIX: &str = ".pattern";

/// The hook stages this driver runs, in the order it runs them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HookStage {
    /// Before the core is compiled.
    Prebuild,
    /// Before the libraries are compiled.
    LibrariesPrebuild,
    /// Before the sketch is compiled.
    SketchPrebuild,
    /// After the link wrote the ELF.
    LinkingPostlink,
    /// After the firmware images were written.
    Postbuild,
}

impl HookStage {
    /// The `platform.txt` stage name (`prebuild`, `sketch.prebuild`, …).
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            HookStage::Prebuild => "prebuild",
            HookStage::LibrariesPrebuild => "libraries.prebuild",
            HookStage::SketchPrebuild => "sketch.prebuild",
            HookStage::LinkingPostlink => "linking.postlink",
            HookStage::Postbuild => "postbuild",
        }
    }

    fn from_str(stage: &str) -> Option<Self> {
        match stage {
            "prebuild" => Some(HookStage::Prebuild),
            "libraries.prebuild" => Some(HookStage::LibrariesPrebuild),
            "sketch.prebuild" => Some(HookStage::SketchPrebuild),
            "linking.postlink" => Some(HookStage::LinkingPostlink),
            "postbuild" => Some(HookStage::Postbuild),
            _ => None,
        }
    }
}

/// The stage whose hook the link already runs (`plan_link`), so this driver
/// must neither run it a second time nor refuse it.
const PRELINK_STAGE: &str = "linking.prelink";

/// One hook, expanded for this build.
#[derive(Debug, Clone)]
pub struct PlannedHook {
    /// The stage it belongs to.
    pub stage: HookStage,
    /// The `platform.txt` key it came from, for a failure that names it.
    pub key: String,
    /// The expanded command.
    pub recipe: BuildRecipe,
}

/// A fully planned build: every unit, and the steps that consume them.
#[derive(Debug)]
pub struct BuildPlan {
    /// `build.path`.
    pub build_dir: NormalizedPath,
    /// The sketch's primary tab.
    pub sketch: NormalizedPath,
    /// `build.project_name` — the sketch's name.
    pub project_name: String,
    /// The libraries the sketch needs, by name.
    pub libraries: Vec<String>,
    /// Headers the sketch includes that nothing provides; the compiler has the
    /// last word, so these are reported, not refused.
    pub unresolved: Vec<String>,
    /// `core/<rel>.o` units, in source order.
    pub core_units: Vec<CompileUnit>,
    /// `libraries/<name>/<rel>.o` units.
    pub library_units: Vec<CompileUnit>,
    /// The generated sketch tab plus the sketch's own non-`.ino` sources.
    pub sketch_units: Vec<CompileUnit>,
    /// `core.a`, rebuilt from exactly `core_units`.
    pub core_archive: ArchivePlan,
    /// `<name>.elf` from the sketch and library objects plus the archive.
    pub link: LinkPlan,
    /// The firmware images converted from the ELF.
    pub objcopy: ObjcopyPlan,
    /// Hooks, in the order they must run.
    pub hooks: Vec<PlannedHook>,
}

impl BuildPlan {
    /// Every object the link consumes, in link order.
    #[must_use]
    pub fn link_objects(&self) -> Vec<NormalizedPath> {
        self.sketch_units
            .iter()
            .chain(self.library_units.iter())
            .map(|unit| unit.object.clone())
            .collect()
    }
}

/// One build requested from a resolved FQBN.
pub struct BuildRequest<'a> {
    /// The sketch's primary tab, `<dir>/<dir>.ino`.
    pub sketch: &'a Path,
    /// `build.path`: every object, the archive, the ELF and the images.
    pub build_dir: &'a Path,
    /// Extra directories that hold libraries, after the package's own.
    pub library_roots: &'a [NormalizedPath],
    /// Caller-supplied recipe properties (`runtime.ide.version`, …).
    pub caller_props: &'a HashMap<String, String>,
}

/// What the run produced, and where it stopped.
#[derive(Debug, Default)]
pub struct BuildOutcome {
    /// How many core, library and sketch units compiled.
    pub core_units: usize,
    /// Library units compiled.
    pub library_units: usize,
    /// Sketch units compiled.
    pub sketch_units: usize,
    /// The core archive's size, when it was written.
    pub archive_bytes: u64,
    /// The ELF's size, when the link ran.
    pub elf_bytes: u64,
    /// Every firmware image's size, in plan order (as many as exist).
    pub image_bytes: Vec<u64>,
    /// How many hooks ran.
    pub hooks: usize,
    /// The first failure, if the build stopped.
    pub failure: Option<BuildFailure>,
}

impl BuildOutcome {
    /// True when no stage failed.
    #[must_use]
    pub fn success(&self) -> bool {
        self.failure.is_none()
    }
}

/// The stage a build stopped at, and that stage's own error text.
#[derive(Debug)]
pub struct BuildFailure {
    /// The stage (`core compile`, `core archive`, `link`, `objcopy`, `hook`).
    pub stage: &'static str,
    /// The tool's exit code, or 0 when it never ran.
    pub exit_code: i32,
    /// What the tool said, with the step's label.
    pub detail: String,
}

/// Plan the whole build. Writes the generated sketch tab, as the Arduino
/// builder does, and nothing else.
pub fn plan_build(
    data_dir: &Path,
    resolved: &ResolvedFqbn,
    request: &BuildRequest<'_>,
) -> Result<BuildPlan> {
    let sketch = NormalizedPath::new(request.sketch);
    if !sketch.as_path().is_file() {
        return Err(config_error(format!(
            "FQBN `{}`: sketch {} does not exist",
            resolved.fqbn,
            sketch.display_slash()
        )));
    }
    require_sketch_name(resolved, &sketch)?;
    let build_dir = NormalizedPath::new(request.build_dir);
    std::fs::create_dir_all(build_dir.as_path()).map_err(|error| {
        config_error(format!(
            "FQBN `{}`: build directory {} cannot be created: {error}",
            resolved.fqbn,
            build_dir.display_slash()
        ))
    })?;
    let project_name = file_stem(&sketch);
    let elf = build_dir.join(format!("{project_name}.elf"));

    // Discovery first: a missing library must be named before 25 core units
    // are compiled, and the include list it returns is an input to every
    // library unit as well as to the sketch.
    let selection = plan_for_sketch(data_dir, resolved, sketch.as_path(), request.library_roots)?;
    let library_includes = selection.include_dirs();
    let core_includes = core_include_dirs(resolved)?;
    let mut includes: Vec<NormalizedPath> = core_includes.clone();
    for dir in &library_includes {
        if !includes.iter().any(|seen| seen.as_path() == dir.as_path()) {
            includes.push(dir.clone());
        }
    }

    let hooks = plan_hooks(data_dir, resolved, &elf, &includes, request.caller_props)?;
    let core_units = plan_core_units(data_dir, resolved, &build_dir, &includes, request)?;
    let core_archive = plan_archive_pending(
        data_dir,
        resolved,
        &crate::fqbn_link::ArchiveRequest {
            archive: build_dir.join(CORE_ARCHIVE).as_path(),
            objects: &core_units
                .iter()
                .map(|unit| unit.object.as_path())
                .collect::<Vec<&Path>>(),
            caller_props: request.caller_props,
        },
    )?;
    let library_units = plan_library_units(
        data_dir, resolved, &build_dir, &selection, &includes, request,
    )?;
    let sketch_units =
        plan_sketch_units(data_dir, resolved, &build_dir, &sketch, &includes, request)?;
    let link_objects: Vec<&Path> = sketch_units
        .iter()
        .chain(library_units.iter())
        .map(|unit| unit.object.as_path())
        .collect();
    let link_plan = plan_link_pending(
        data_dir,
        resolved,
        &crate::fqbn_link::LinkRequest {
            output: elf.as_path(),
            objects: &link_objects,
            archive: Some(build_dir.join(CORE_ARCHIVE).as_path()),
            caller_props: request.caller_props,
        },
    )?;
    let objcopy_plan = plan_objcopy(
        data_dir,
        resolved,
        &ObjcopyRequest {
            elf: elf.as_path(),
            caller_props: request.caller_props,
        },
    )?;
    Ok(BuildPlan {
        build_dir,
        sketch,
        project_name,
        libraries: selection
            .libraries
            .iter()
            .map(|library| library.name.clone())
            .collect(),
        unresolved: selection.unresolved.clone(),
        core_units,
        library_units,
        sketch_units,
        core_archive,
        link: link_plan,
        objcopy: objcopy_plan,
        hooks,
    })
}

/// [`plan_build`], then run every stage in order.
///
/// A stage failure is returned **in band**: the plan was valid and the build
/// ran, so the outcome says which stage stopped it and with what text. Only a
/// plan that cannot be made at all is an `Err`.
pub fn build(
    data_dir: &Path,
    resolved: &ResolvedFqbn,
    request: &BuildRequest<'_>,
) -> Result<BuildOutcome> {
    let plan = plan_build(data_dir, resolved, request)?;
    let mut outcome = BuildOutcome::default();
    let mut stage = HookStage::Prebuild;
    if let Some(failure) = run_hooks(&plan, stage, &mut outcome)? {
        outcome.failure = Some(failure);
        return Ok(outcome);
    }
    for unit in &plan.core_units {
        let compiled = compile(unit)?;
        outcome.core_units += 1;
        if !compiled.success() {
            outcome.failure = Some(compile_failure("core compile", &compiled));
            return Ok(outcome);
        }
    }
    let archived = archive(&plan.core_archive)?;
    outcome.archive_bytes = archived.archive_bytes;
    if !archived.success() {
        outcome.failure = Some(archive_failure(&archived));
        return Ok(outcome);
    }
    stage = HookStage::LibrariesPrebuild;
    if let Some(failure) = run_hooks(&plan, stage, &mut outcome)? {
        outcome.failure = Some(failure);
        return Ok(outcome);
    }
    for unit in &plan.library_units {
        let compiled = compile(unit)?;
        outcome.library_units += 1;
        if !compiled.success() {
            outcome.failure = Some(compile_failure("library compile", &compiled));
            return Ok(outcome);
        }
    }
    stage = HookStage::SketchPrebuild;
    if let Some(failure) = run_hooks(&plan, stage, &mut outcome)? {
        outcome.failure = Some(failure);
        return Ok(outcome);
    }
    for unit in &plan.sketch_units {
        let compiled = compile(unit)?;
        outcome.sketch_units += 1;
        if !compiled.success() {
            outcome.failure = Some(compile_failure("sketch compile", &compiled));
            return Ok(outcome);
        }
    }
    let linked = link(&plan.link)?;
    outcome.elf_bytes = linked.output_bytes;
    if !linked.success() {
        outcome.failure = Some(link_failure(&linked));
        return Ok(outcome);
    }
    stage = HookStage::LinkingPostlink;
    if let Some(failure) = run_hooks(&plan, stage, &mut outcome)? {
        outcome.failure = Some(failure);
        return Ok(outcome);
    }
    let converted = objcopy(&plan.objcopy)?;
    outcome.image_bytes = if converted.image_bytes.is_empty() {
        plan.objcopy
            .images
            .iter()
            .filter_map(|image| std::fs::metadata(image.path.as_path()).ok())
            .map(|metadata| metadata.len())
            .collect()
    } else {
        converted.image_bytes.clone()
    };
    if !converted.success() {
        outcome.failure = Some(objcopy_failure(&converted));
        return Ok(outcome);
    }
    stage = HookStage::Postbuild;
    if let Some(failure) = run_hooks(&plan, stage, &mut outcome)? {
        outcome.failure = Some(failure);
        return Ok(outcome);
    }
    Ok(outcome)
}

fn compile_failure(stage: &'static str, outcome: &CompileOutcome) -> BuildFailure {
    BuildFailure {
        stage,
        exit_code: outcome.exit_code,
        detail: format!(
            "`{}` exited {} and wrote no object\n{}",
            outcome.label,
            outcome.exit_code,
            outcome.stderr.trim_end()
        ),
    }
}

fn archive_failure(outcome: &ArchiveOutcome) -> BuildFailure {
    BuildFailure {
        stage: "core archive",
        exit_code: outcome.exit_code,
        detail: format!(
            "`{}` exited {} after {} invocation(s)\n{}",
            crate::fqbn_link::RECIPE_AR,
            outcome.exit_code,
            outcome.invocations,
            outcome.stderr.trim_end()
        ),
    }
}

fn link_failure(outcome: &LinkOutcome) -> BuildFailure {
    BuildFailure {
        stage: "link",
        exit_code: outcome.exit_code,
        detail: format!(
            "`{}` exited {}\n{}",
            outcome.label,
            outcome.exit_code,
            outcome.stderr.trim_end()
        ),
    }
}

fn objcopy_failure(outcome: &ObjcopyOutcome) -> BuildFailure {
    BuildFailure {
        stage: "objcopy",
        exit_code: outcome.exit_code,
        detail: format!(
            "{} of {} firmware image(s) written after {} step(s)\n{}",
            outcome.written,
            outcome.images,
            outcome.invocations,
            outcome.stderr.trim_end()
        ),
    }
}

/// Run one stage's hooks, in planned order; the first failure stops the build.
fn run_hooks(
    plan: &BuildPlan,
    stage: HookStage,
    outcome: &mut BuildOutcome,
) -> Result<Option<BuildFailure>> {
    for hook in plan.hooks.iter().filter(|hook| hook.stage == stage) {
        let args: Vec<&str> = hook.recipe.argv.iter().map(String::as_str).collect();
        let ran = fbuild_core::subprocess::run_command_blocking(&args, None, None, None)
            .map_err(|error| config_error(format!("hook `{}` could not run: {error}", hook.key)))?;
        outcome.hooks += 1;
        if ran.exit_code != 0 {
            return Ok(Some(BuildFailure {
                stage: "hook",
                exit_code: ran.exit_code,
                detail: format!(
                    "`{}` ({} hook) exited {}\n{}",
                    hook.key,
                    stage.as_str(),
                    ran.exit_code,
                    ran.stderr.trim_end()
                ),
            }));
        }
    }
    Ok(None)
}

/// `dir/<dir>.ino` — the sketch folder's primary tab must carry its name.
///
/// The Arduino builder derives `build.project_name` from the folder and
/// compiles the tab of the same name; a mismatch would name the ELF after one
/// file and compile another, so it is refused with both names.
fn require_sketch_name(resolved: &ResolvedFqbn, sketch: &NormalizedPath) -> Result<()> {
    let stem = file_stem(sketch);
    let folder = sketch
        .as_path()
        .parent()
        .and_then(Path::file_name)
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    if stem != folder {
        return Err(config_error(format!(
            "FQBN `{}`: sketch {} is not `<dir>/<dir>.ino` (folder `{folder}`, file `{stem}.ino`); \
             Arduino's builder names the build after the folder and compiles the tab of the same \
             name",
            resolved.fqbn,
            sketch.display_slash()
        )));
    }
    Ok(())
}

/// One object path per source, under `build.path/<area>/`, mirroring the
/// source's own relative path.
fn object_path(
    resolved: &ResolvedFqbn,
    build_dir: &NormalizedPath,
    area: &str,
    base: &NormalizedPath,
    source: &NormalizedPath,
) -> Result<NormalizedPath> {
    let relative = source.relative_to(base).ok_or_else(|| {
        config_error(format!(
            "FQBN `{}`: source {} is not below {}",
            resolved.fqbn,
            source.display_slash(),
            base.display_slash()
        ))
    })?;
    Ok(build_dir
        .join(area)
        .join(format!("{}.o", relative.display_slash())))
}

fn plan_core_units(
    data_dir: &Path,
    resolved: &ResolvedFqbn,
    build_dir: &NormalizedPath,
    includes: &[NormalizedPath],
    request: &BuildRequest<'_>,
) -> Result<Vec<CompileUnit>> {
    let core = core_dir(resolved)?;
    let variant = variant_dir(resolved)?;
    let mut units: Vec<CompileUnit> = Vec::new();
    for source in core_sources(resolved)? {
        // A variant source keeps its own folder under `core/variant/`, so two
        // files with the same name in the core and the variant never collide.
        // `relative_to` is the workspace's path ancestry test: a raw
        // `starts_with` compares components as written, so a canonicalized vs
        // raw spelling silently misplaces the object (#952).
        let in_variant = variant
            .as_ref()
            .filter(|variant| source.relative_to(variant).is_some());
        let (area, base) = match in_variant {
            Some(variant) => (format!("{CORE_BUILD_DIR}/variant"), variant.clone()),
            None => (CORE_BUILD_DIR.to_string(), core.clone()),
        };
        let object = object_path(resolved, build_dir, &area, &base, &source)?;
        units.push(plan_unit_in(
            data_dir,
            resolved,
            &UnitRequest {
                source: source.as_path(),
                object: object.as_path(),
                extra_includes: includes,
                caller_props: request.caller_props,
            },
            Some(build_dir.as_path()),
        )?);
    }
    Ok(units)
}

fn plan_library_units(
    data_dir: &Path,
    resolved: &ResolvedFqbn,
    build_dir: &NormalizedPath,
    selection: &LibrarySelection,
    includes: &[NormalizedPath],
    request: &BuildRequest<'_>,
) -> Result<Vec<CompileUnit>> {
    let mut units: Vec<CompileUnit> = Vec::new();
    for library in &selection.libraries {
        for source in &library.sources {
            let object = object_path(
                resolved,
                build_dir,
                &format!("{LIBRARIES_BUILD_DIR}/{}", library.name),
                &library.root,
                source,
            )?;
            units.push(plan_unit_in(
                data_dir,
                resolved,
                &UnitRequest {
                    source: source.as_path(),
                    object: object.as_path(),
                    extra_includes: includes,
                    caller_props: request.caller_props,
                },
                Some(build_dir.as_path()),
            )?);
        }
    }
    Ok(units)
}

fn plan_sketch_units(
    data_dir: &Path,
    resolved: &ResolvedFqbn,
    build_dir: &NormalizedPath,
    sketch: &NormalizedPath,
    includes: &[NormalizedPath],
    request: &BuildRequest<'_>,
) -> Result<Vec<CompileUnit>> {
    let mut units: Vec<CompileUnit> = Vec::new();
    let generated_object = build_dir
        .join(SKETCH_BUILD_DIR)
        .join(format!("{}.ino.cpp.o", file_stem(sketch)));
    units.push(plan_unit_in(
        data_dir,
        resolved,
        &UnitRequest {
            source: sketch.as_path(),
            object: generated_object.as_path(),
            extra_includes: includes,
            caller_props: request.caller_props,
        },
        Some(build_dir.as_path()),
    )?);
    let sketch_dir = NormalizedPath::new(sketch.as_path().parent().ok_or_else(|| {
        config_error(format!(
            "FQBN `{}`: sketch {} has no parent directory",
            resolved.fqbn,
            sketch.display_slash()
        ))
    })?);
    for source in sketch_own_sources(&sketch_dir)? {
        let object = object_path(resolved, build_dir, SKETCH_BUILD_DIR, &sketch_dir, &source)?;
        units.push(plan_unit_in(
            data_dir,
            resolved,
            &UnitRequest {
                source: source.as_path(),
                object: object.as_path(),
                extra_includes: includes,
                caller_props: request.caller_props,
            },
            Some(build_dir.as_path()),
        )?);
    }
    Ok(units)
}

/// The sketch's own compilable files, besides its `.ino` tabs: the top level
/// plus `src/`, recursively — the same set the Arduino builder compiles.
fn sketch_own_sources(sketch_dir: &NormalizedPath) -> Result<Vec<NormalizedPath>> {
    let mut found: Vec<NormalizedPath> = Vec::new();
    let entries = std::fs::read_dir(sketch_dir.as_path()).map_err(|error| {
        config_error(format!(
            "sketch directory {} cannot be read: {error}",
            sketch_dir.display_slash()
        ))
    })?;
    for entry in entries {
        let entry = entry.map_err(|error| {
            config_error(format!(
                "sketch directory {} cannot be read: {error}",
                sketch_dir.display_slash()
            ))
        })?;
        let path = NormalizedPath::new(entry.path());
        if path.as_path().is_dir() {
            if entry.file_name().to_string_lossy() == "src" {
                collect_sources(&path, &mut found)?;
            }
            continue;
        }
        if recipe_key_for_source(path.as_path()).is_ok() {
            found.push(path);
        }
    }
    found.sort_by(|left, right| left.as_path().cmp(right.as_path()));
    Ok(found)
}

fn collect_sources(dir: &NormalizedPath, found: &mut Vec<NormalizedPath>) -> Result<()> {
    let entries = std::fs::read_dir(dir.as_path()).map_err(|error| {
        config_error(format!(
            "sketch source directory {} cannot be read: {error}",
            dir.display_slash()
        ))
    })?;
    for entry in entries {
        let entry = entry.map_err(|error| {
            config_error(format!(
                "sketch source directory {} cannot be read: {error}",
                dir.display_slash()
            ))
        })?;
        let path = NormalizedPath::new(entry.path());
        if path.as_path().is_dir() {
            collect_sources(&path, found)?;
        } else if recipe_key_for_source(path.as_path()).is_ok() {
            found.push(path);
        }
    }
    Ok(())
}

/// Every hook this driver runs, in stage order, plus a refusal for any hook in
/// a stage it does not implement.
fn plan_hooks(
    data_dir: &Path,
    resolved: &ResolvedFqbn,
    elf: &NormalizedPath,
    includes: &[NormalizedPath],
    caller_props: &HashMap<String, String>,
) -> Result<Vec<PlannedHook>> {
    let mut props = base_props(resolved, elf)?;
    props.insert("build.project_name".to_string(), file_stem(elf));
    props.insert("includes".to_string(), includes_argument(includes));
    merge_caller(resolved, &mut props, caller_props)?;
    let mut numbered: Vec<(HookStage, u32, String)> = Vec::new();
    for key in resolved.platform_props.keys() {
        let Some(rest) = key
            .strip_prefix(HOOK_PREFIX)
            .and_then(|rest| rest.strip_suffix(HOOK_SUFFIX))
        else {
            continue;
        };
        let (stage, order) = match rest.rsplit_once('.') {
            Some((stage, order)) => match order.parse::<u32>() {
                Ok(order) => (stage, order),
                // `prebuild.foo` is not a numbered hook this driver knows.
                Err(_) => (rest, 0),
            },
            None => (rest, 0),
        };
        if stage == PRELINK_STAGE {
            continue; // `plan_link` runs these with the link's own properties.
        }
        let Some(stage) = HookStage::from_str(stage) else {
            return Err(config_error(format!(
                "FQBN `{}`: `{key}` is a hook in stage `{stage}`, which this build driver does not \
                 run; it runs {} (and `{PRELINK_STAGE}` through the link). Implement the stage \
                 deliberately rather than building firmware the package did not describe",
                resolved.fqbn,
                hook_stage_list()
            )));
        };
        numbered.push((stage, order, key.clone()));
    }
    // Stage order first, then the package's numeric order within a stage.
    let stage_order = |stage: HookStage| match stage {
        HookStage::Prebuild => 0,
        HookStage::LibrariesPrebuild => 1,
        HookStage::SketchPrebuild => 2,
        HookStage::LinkingPostlink => 3,
        HookStage::Postbuild => 4,
    };
    numbered.sort_by_key(|(stage, order, _)| (stage_order(*stage), *order));
    let mut hooks: Vec<PlannedHook> = Vec::with_capacity(numbered.len());
    for (stage, _, key) in numbered {
        hooks.push(PlannedHook {
            stage,
            recipe: expand_recipe(data_dir, resolved, &key, &props)?,
            key,
        });
    }
    Ok(hooks)
}

fn hook_stage_list() -> String {
    [
        HookStage::Prebuild,
        HookStage::LibrariesPrebuild,
        HookStage::SketchPrebuild,
        HookStage::LinkingPostlink,
        HookStage::Postbuild,
    ]
    .iter()
    .map(|stage| format!("`{}`", stage.as_str()))
    .collect::<Vec<String>>()
    .join(", ")
}

#[cfg(test)]
#[path = "fqbn_build_tests.rs"]
mod tests;
