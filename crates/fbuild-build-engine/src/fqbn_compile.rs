//! The builder half of recipe evaluation: which recipe, which builder
//! properties, and the spawn (FastLED/fbuild#1298, follow-up 4b).
//!
//! [`crate::fqbn_recipe`] answers "what command does this package ask for" and
//! stops, because expansion is data. Something has to decide the rest of what
//! the Arduino builder decides, and that is this module:
//!
//! - **Which recipe** a source file needs, from its extension — Arduino names
//!   one recipe per language (`recipe.c.o.pattern`, `recipe.cpp.o.pattern`,
//!   `recipe.S.o.pattern`), and there is no recipe for a sketch (`.ino`): the
//!   builder preprocesses a sketch into one `.cpp` (`#include <Arduino.h>`
//!   plus prototypes) and compiles that. [`plan_unit`] runs that stage through
//!   its single owner, [`crate::source_scanner::SourceScanner`], so a sketch
//!   built from an FQBN and one built by PlatformIO cannot disagree about tab
//!   order or prototypes.
//! - **Which sources** a package's core library has (`cores/<build.core>`,
//!   recursively, sorted), so a caller can see the source list before compiling
//!   it.
//! - **The builder-derived properties** — `build.arch`, `build.core.path`,
//!   `build.variant.path`, `build.path`, `source_file`, `object_file`,
//!   `includes` — derived from the package tree and the FQBN, never guessed.
//!   `runtime.ide.version` is **not** derived: fbuild is not an Arduino IDE,
//!   so the value stays the caller's (`--prop runtime.ide.version=10607`).
//! - **The spawn**, through [`fbuild_core::subprocess`] — the one funnel that
//!   every external command in this workspace goes through.
//!
//! Two refusal rules are inherited: a reference nothing defines is an error
//! naming it (nothing is substituted empty), and a caller property never
//! overrides a package property.

use std::collections::HashMap;
use std::path::Path;

use fbuild_core::path::NormalizedPath;
use fbuild_core::{FbuildError, Result};

use crate::fqbn::ResolvedFqbn;
use crate::fqbn_recipe::{BuildRecipe, expand_recipe};
use crate::source_scanner::SourceScanner;

fn config_error(message: impl Into<String>) -> FbuildError {
    FbuildError::ConfigError(message.into())
}

/// Directory under a package that holds its core libraries.
const CORES_DIR: &str = "cores";
/// Directory under a package that holds board variants.
const VARIANTS_DIR: &str = "variants";
/// The board property naming the core directory.
const BUILD_CORE: &str = "build.core";
/// The board property naming the variant directory.
const BUILD_VARIANT: &str = "build.variant";
/// Directory under `build.path` where the builder keeps the generated sketch
/// translation unit: `build.path/sketch/<name>.ino.cpp`.
const SKETCH_BUILD_SUBDIR: &str = "sketch";

/// `platform.txt` recipe for a C translation unit.
pub const RECIPE_C: &str = "recipe.c.o.pattern";
/// `platform.txt` recipe for a C++ translation unit.
pub const RECIPE_CPP: &str = "recipe.cpp.o.pattern";
/// `platform.txt` recipe for a preprocessed assembly unit.
pub const RECIPE_S: &str = "recipe.S.o.pattern";

/// Extensions compiled with [`RECIPE_C`].
const C_EXTENSIONS: &[&str] = &["c"];
/// Extensions compiled with [`RECIPE_CPP`].
const CPP_EXTENSIONS: &[&str] = &["cpp", "cc", "cxx"];
/// Extensions compiled with [`RECIPE_S`]: uppercase `S` only, because Arduino
/// declares no recipe for an un-preprocessed `.s`.
const ASM_EXTENSIONS: &[&str] = &["S"];

/// One compile requested from a resolved FQBN.
pub struct UnitRequest<'a> {
    /// The translation unit to compile (`wiring.c`, `Blink.cpp`, …).
    pub source: &'a Path,
    /// Where the object file goes; its directory is the recipe's `build.path`.
    pub object: &'a Path,
    /// Extra include directories (`-I`), after the package's own.
    pub extra_includes: &'a [NormalizedPath],
    /// Caller-supplied recipe properties (`runtime.ide.version`, …).
    pub caller_props: &'a HashMap<String, String>,
}

/// One expanded compile: the recipe, the file it reads, the file it writes, and
/// the include directories the command carries.
#[derive(Debug, Clone)]
pub struct CompileUnit {
    /// The recipe expanded for this board and this file.
    pub recipe: BuildRecipe,
    /// The translation unit.
    pub source: NormalizedPath,
    /// The object file the recipe writes.
    pub object: NormalizedPath,
    /// Include directories, in the order `{includes}` names them.
    pub include_dirs: Vec<NormalizedPath>,
}

impl CompileUnit {
    /// `recipe.c.o.pattern wiring.c -> wiring.o` — the identity of the unit.
    #[must_use]
    pub fn label(&self) -> String {
        format!(
            "{} {} -> {}",
            self.recipe.key,
            file_name(&self.source),
            file_name(&self.object)
        )
    }
}

/// What a spawn produced.
#[derive(Debug, Clone)]
pub struct CompileOutcome {
    /// The recipe that ran.
    pub label: String,
    /// The compiler's exit code.
    pub exit_code: i32,
    /// The compiler's standard error, for the failure message.
    pub stderr: String,
    /// The object file's size in bytes, when the compiler wrote one.
    pub object_bytes: u64,
}

impl CompileOutcome {
    /// True when the compiler exited 0 **and** wrote a non-empty object.
    ///
    /// Both halves matter: a compiler killed after opening its output leaves a
    /// zero-byte object and, on some vendors, exit 0.
    #[must_use]
    pub fn success(&self) -> bool {
        self.exit_code == 0 && self.object_bytes > 0
    }
}

/// The recipe that compiles a source file, by extension.
///
/// A `.ino` is refused by name: Arduino's builder preprocesses a sketch into a
/// `.cpp` first, and compiling the sketch as C++ would produce a different
/// translation unit (no `#include <Arduino.h>`, no prototypes).
pub fn recipe_key_for_source(source: &Path) -> Result<&'static str> {
    let extension = source
        .extension()
        .and_then(std::ffi::OsStr::to_str)
        .unwrap_or_default();
    if extension == "ino" {
        return Err(config_error(format!(
            "`{}` is an Arduino sketch, not a translation unit: it must be preprocessed into \
             a `.cpp` (`#include <Arduino.h>` plus prototypes) before a `recipe.*.o.pattern` \
             applies — [`plan_unit`] performs that stage, [`recipe_key_for_source`] only maps \
             an existing unit",
            source.display()
        )));
    }
    for (extensions, recipe) in [
        (C_EXTENSIONS, RECIPE_C),
        (CPP_EXTENSIONS, RECIPE_CPP),
        (ASM_EXTENSIONS, RECIPE_S),
    ] {
        if extensions.contains(&extension) {
            return Ok(recipe);
        }
    }
    Err(config_error(format!(
        "`{}` has extension `{}`, which maps to no Arduino compile recipe here \
         (known: {})",
        source.display(),
        if extension.is_empty() {
            "none"
        } else {
            extension
        },
        known_extensions().join(", ")
    )))
}

fn known_extensions() -> Vec<String> {
    C_EXTENSIONS
        .iter()
        .chain(CPP_EXTENSIONS)
        .chain(ASM_EXTENSIONS)
        .map(|extension| format!(".{extension}"))
        .collect()
}

/// Whether `source` is an Arduino sketch (`.ino`).
///
/// A sketch has no compile recipe of its own; [`plan_unit`] preprocesses it into
/// the single `.cpp` a `recipe.cpp.o.pattern` can compile.
#[must_use]
pub fn is_sketch_source(source: &Path) -> bool {
    source.extension().and_then(std::ffi::OsStr::to_str) == Some("ino")
}

/// Every compilable source in the package's core library, sorted.
///
/// Arduino compiles the whole core recursively (`cores/<build.core>`), so this
/// walks it: a vendor core that keeps a helper in a subdirectory is not
/// silently short a translation unit.
///
/// The board's **variant** directory is part of the same archive and is
/// compiled too, but only its own files: a variant ships `variant.cpp` (the
/// pin tables, `PINCOUNT_fn`, the serial-number hook) and Arduino does not
/// descend into its subdirectories. Leaving it out compiles and archives
/// cleanly and then fails at link time with `undefined reference to
/// g_APinDescription`.
pub fn core_sources(resolved: &ResolvedFqbn) -> Result<Vec<NormalizedPath>> {
    let root = core_dir(resolved)?;
    let mut found: Vec<NormalizedPath> = Vec::new();
    collect_sources(&root, &mut found)?;
    if let Some(variant) = variant_dir(resolved)? {
        collect_top_level_sources(&variant, &mut found)?;
    }
    found.sort_by(|left, right| left.as_path().cmp(right.as_path()));
    if found.is_empty() {
        return Err(config_error(format!(
            "FQBN `{}`: core library {} holds no `.c`/`.cpp`/`.S` source",
            resolved.fqbn,
            root.display_slash()
        )));
    }
    Ok(found)
}

fn collect_sources(dir: &NormalizedPath, found: &mut Vec<NormalizedPath>) -> Result<()> {
    let entries = std::fs::read_dir(dir.as_path()).map_err(|error| {
        config_error(format!(
            "FQBN core directory {} cannot be read: {error}",
            dir.display_slash()
        ))
    })?;
    for entry in entries {
        let entry = entry.map_err(|error| {
            config_error(format!(
                "FQBN core directory {} cannot be read: {error}",
                dir.display_slash()
            ))
        })?;
        let path = NormalizedPath::new(entry.path());
        if entry.path().is_dir() {
            collect_sources(&path, found)?;
        } else if recipe_key_for_source(entry.path().as_path()).is_ok() {
            found.push(path);
        }
    }
    Ok(())
}

/// The compilable files directly inside `dir` — a variant folder's own sources.
fn collect_top_level_sources(dir: &NormalizedPath, found: &mut Vec<NormalizedPath>) -> Result<()> {
    let entries = std::fs::read_dir(dir.as_path()).map_err(|error| {
        config_error(format!(
            "FQBN variant directory {} cannot be read: {error}",
            dir.display_slash()
        ))
    })?;
    for entry in entries {
        let entry = entry.map_err(|error| {
            config_error(format!(
                "FQBN variant directory {} cannot be read: {error}",
                dir.display_slash()
            ))
        })?;
        let path = entry.path();
        if path.is_dir() {
            continue;
        }
        if recipe_key_for_source(path.as_path()).is_ok() {
            found.push(NormalizedPath::new(path));
        }
    }
    Ok(())
}

/// `<package>/cores/<build.core>`, which must exist.
///
/// The board record names its core (`uno.build.core=arduino`); a package whose
/// directory is missing is refused rather than compiled with an empty include
/// path, because that failure would surface as a missing header much later.
pub(crate) fn core_dir(resolved: &ResolvedFqbn) -> Result<NormalizedPath> {
    let core = board_prop(resolved, BUILD_CORE)?;
    let dir = resolved.package.root().join(CORES_DIR).join(&core);
    if !dir.as_path().is_dir() {
        return Err(config_error(format!(
            "FQBN `{}`: board `{}` declares `{BUILD_CORE}={core}`, but {} does not exist",
            resolved.fqbn,
            resolved.fqbn.board,
            dir.display_slash()
        )));
    }
    Ok(dir)
}

/// `<package>/variants/<build.variant>`, when the board declares a variant.
///
/// A declared-but-missing variant directory is an error: a board that expects
/// `pins_arduino.h` from it would otherwise compile against the wrong one.
pub(crate) fn variant_dir(resolved: &ResolvedFqbn) -> Result<Option<NormalizedPath>> {
    let Some(variant) = resolved.board_props.get(BUILD_VARIANT) else {
        return Ok(None);
    };
    let dir = resolved.package.root().join(VARIANTS_DIR).join(variant);
    if !dir.as_path().is_dir() {
        return Err(config_error(format!(
            "FQBN `{}`: board `{}` declares `{BUILD_VARIANT}={variant}`, but {} does not exist",
            resolved.fqbn,
            resolved.fqbn.board,
            dir.display_slash()
        )));
    }
    Ok(Some(dir))
}

fn board_prop(resolved: &ResolvedFqbn, name: &str) -> Result<String> {
    resolved.board_props.get(name).cloned().ok_or_else(|| {
        config_error(format!(
            "FQBN `{}`: board `{}` declares no `{name}`; this package's recipes cannot be \
             expanded for it",
            resolved.fqbn, resolved.fqbn.board
        ))
    })
}

/// Plan one compile: derive the builder properties, expand the recipe, and keep
/// the include list so the caller can print why an argument is there.
///
/// A `.ino` source is preprocessed first ([`plan_sketch_unit`]); everything else
/// is compiled as it stands.
pub fn plan_unit(
    data_dir: &Path,
    resolved: &ResolvedFqbn,
    request: &UnitRequest<'_>,
) -> Result<CompileUnit> {
    plan_unit_in(data_dir, resolved, request, None)
}

/// [`plan_unit`], with an explicit `build.path` for a build that spreads its
/// objects over subdirectories.
///
/// A single-unit plan infers `build.path` from the object's directory, which is
/// right when one object is the whole build. In a full build the objects live
/// under `core/`, `libraries/<name>/` and `sketch/`, yet every recipe in the
/// package must still see the one build root — Arduino's builder passes
/// `build.path` explicitly for exactly that reason. Passing `None` keeps the
/// inferred behaviour, so no caller of [`plan_unit`] changes.
pub fn plan_unit_in(
    data_dir: &Path,
    resolved: &ResolvedFqbn,
    request: &UnitRequest<'_>,
    build_path: Option<&Path>,
) -> Result<CompileUnit> {
    let source = NormalizedPath::new(request.source);
    if !request.source.is_file() {
        return Err(config_error(format!(
            "FQBN `{}`: source {} does not exist",
            resolved.fqbn,
            source.display_slash()
        )));
    }
    let object = NormalizedPath::new(request.object);
    if object.as_path() == source.as_path() {
        // Not a defect, just a likely mistake: a compiler that writes its
        // object over its input destroys the source.
        return Err(config_error(format!(
            "FQBN `{}`: object {} cannot be the source file itself",
            resolved.fqbn,
            object.display_slash()
        )));
    }
    if is_sketch_source(request.source) {
        return plan_sketch_unit(data_dir, resolved, request, build_path);
    }
    let key = recipe_key_for_source(request.source)?;
    let include_dirs = include_dirs(resolved, &source, request.extra_includes)?;
    let props = builder_props(
        resolved,
        &source,
        &object,
        &include_dirs,
        build_path,
        request.caller_props,
    )?;
    let recipe = expand_recipe(data_dir, resolved, key, &props)?;
    Ok(CompileUnit {
        recipe,
        source,
        object,
        include_dirs,
    })
}

/// Plan the compile of an Arduino sketch.
///
/// A sketch is not a translation unit: the builder concatenates the sketch
/// directory's `.ino` tabs (primary tab first), prepends `#include <Arduino.h>`
/// when the core provides it plus the auto-generated prototype block, and
/// compiles the result with `recipe.cpp.o.pattern`. Those rules live in
/// [`SourceScanner`] — the same code that preprocesses a PlatformIO sketch —
/// and are reused here instead of re-derived, so both build paths cannot drift
/// apart about tab order, hoisted includes or prototypes.
///
/// Planning a sketch **writes** `build.path/sketch/<name>.ino.cpp`, exactly as
/// the Arduino builder does; the rest of the plan is data, as for any unit.
/// The generated file's directory is **not** the sketch directory, so the
/// sketch directory is kept in the include list: a quoted `#include "foo.h"`
/// from a tab must still resolve next to that tab (Arduino copies the sketch's
/// headers into `build.path/sketch`; naming the sketch directory reaches the
/// same files without copying them).
fn plan_sketch_unit(
    data_dir: &Path,
    resolved: &ResolvedFqbn,
    request: &UnitRequest<'_>,
    build_path_override: Option<&Path>,
) -> Result<CompileUnit> {
    let sketch_dir = NormalizedPath::new(request.source.parent().ok_or_else(|| {
        config_error(format!(
            "FQBN `{}`: sketch {} has no parent directory to preprocess",
            resolved.fqbn,
            request.source.display()
        ))
    })?);
    let object = NormalizedPath::new(request.object);
    // The generated tab lives under the **build root**, not under the object's
    // own directory: in a full build the object sits in `build/sketch/`, and
    // appending `sketch/` to that would nest it one level deeper than Arduino
    // puts it. The object's directory is the build root only for a lone
    // single-unit plan, which is why it is the fallback.
    let build_root = match build_path_override {
        Some(root) => NormalizedPath::new(root),
        None => object
            .as_path()
            .parent()
            .map(NormalizedPath::new)
            .ok_or_else(|| {
                config_error(format!(
                    "FQBN `{}`: object {} has no parent directory, so there is no `build.path` \
                     for the generated sketch",
                    resolved.fqbn,
                    object.display_slash()
                ))
            })?,
    };
    let generated_dir = build_root.join(SKETCH_BUILD_SUBDIR);

    let core = core_dir(resolved)?;
    let variant = variant_dir(resolved)?;
    let mut include_roots: Vec<&Path> = vec![core.as_path()];
    if let Some(variant) = variant.as_ref() {
        include_roots.push(variant.as_path());
    }

    // The scanner owns `.ino` discovery, tab order and prototype generation; it
    // writes the generated `.cpp` into `generated_dir` and returns it first.
    let scanner = SourceScanner::new(sketch_dir.as_path(), generated_dir.as_path());
    let sources = scanner.scan_sketch_sources_filtered_with_include_roots(None, &include_roots)?;

    let generated = sources
        .into_iter()
        .find(|path| {
            path.file_name()
                .and_then(std::ffi::OsStr::to_str)
                .is_some_and(|name| name.ends_with(".ino.cpp"))
        })
        .ok_or_else(|| {
            let main_cpp = sketch_dir.join("main.cpp");
            if main_cpp.as_path().is_file() {
                config_error(format!(
                    "FQBN `{}`: cannot preprocess {} — the sketch {} holds a `main.cpp` beside its `.ino` tabs, so no `.ino.cpp` is generated and the sketch content is compiled through that `main.cpp`",
                    resolved.fqbn,
                    request.source.display(),
                    sketch_dir.display_slash()
                ))
            } else {
                config_error(format!(
                    "FQBN `{}`: sketch {} produced no `.ino.cpp`; the preprocessing stage \
                     needs at least one `.ino` tab in {}",
                    resolved.fqbn,
                    request.source.display(),
                    sketch_dir.display_slash()
                ))
            }
        })?;
    let generated = NormalizedPath::new(generated);

    let mut dirs = vec![core];
    if let Some(variant) = variant {
        dirs.push(variant);
    }
    dirs.push(sketch_dir);
    dirs.push(generated_dir);
    let include_dirs = finish_include_dirs(resolved, dirs, request.extra_includes)?;

    let props = builder_props(
        resolved,
        &generated,
        &object,
        &include_dirs,
        build_path_override,
        request.caller_props,
    )?;
    let recipe = expand_recipe(data_dir, resolved, RECIPE_CPP, &props)?;
    Ok(CompileUnit {
        recipe,
        source: generated,
        object,
        include_dirs,
    })
}

/// The `-I` directories a unit compiles with: the core, the board's variant,
/// the source's own directory, then the caller's.
fn include_dirs(
    resolved: &ResolvedFqbn,
    source: &NormalizedPath,
    extra: &[NormalizedPath],
) -> Result<Vec<NormalizedPath>> {
    let mut dirs = vec![core_dir(resolved)?];
    if let Some(variant) = variant_dir(resolved)? {
        dirs.push(variant);
    }
    if let Some(parent) = source.as_path().parent() {
        dirs.push(NormalizedPath::new(parent));
    }
    finish_include_dirs(resolved, dirs, extra)
}

/// Append the caller's include directories, refusing one that does not exist,
/// and drop duplicates (a directory named twice would be passed twice).
fn finish_include_dirs(
    resolved: &ResolvedFqbn,
    mut dirs: Vec<NormalizedPath>,
    extra: &[NormalizedPath],
) -> Result<Vec<NormalizedPath>> {
    for dir in extra {
        if !dir.as_path().is_dir() {
            return Err(config_error(format!(
                "FQBN `{}`: include directory {} does not exist",
                resolved.fqbn,
                dir.display_slash()
            )));
        }
        dirs.push(dir.clone());
    }
    let mut seen: Vec<String> = Vec::new();
    dirs.retain(|dir| {
        let key = dir.display_slash();
        if seen.contains(&key) {
            return false;
        }
        seen.push(key);
        true
    });
    Ok(dirs)
}

/// The builder-derived recipe properties for one unit.
///
/// Everything here is *derived*, not invented: `build.arch` is the package's
/// own architecture uppercased (Arduino's definition), the two `.path`
/// properties are directories this package actually has, and the file
/// properties are the caller's two paths. `runtime.ide.version` is absent on
/// purpose — it is the Arduino IDE's version, which fbuild is not, so the
/// caller passes it and a recipe that needs it fails naming it.
fn builder_props(
    resolved: &ResolvedFqbn,
    source: &NormalizedPath,
    object: &NormalizedPath,
    include_dirs: &[NormalizedPath],
    build_path: Option<&Path>,
    caller: &HashMap<String, String>,
) -> Result<HashMap<String, String>> {
    let mut props: HashMap<String, String> = HashMap::new();
    let core = core_dir(resolved)?;
    props.insert(
        "build.arch".to_string(),
        resolved.package.architecture().to_ascii_uppercase(),
    );
    props.insert("build.core.path".to_string(), core.display_slash());
    if let Some(variant) = variant_dir(resolved)? {
        props.insert("build.variant.path".to_string(), variant.display_slash());
    }
    if let Some(root) = build_path {
        props.insert(
            "build.path".to_string(),
            NormalizedPath::new(root).display_slash(),
        );
    } else if let Some(parent) = object.as_path().parent() {
        props.insert(
            "build.path".to_string(),
            NormalizedPath::new(parent).display_slash(),
        );
    }
    props.insert("source_file".to_string(), source.display_slash());
    props.insert("object_file".to_string(), object.display_slash());
    props.insert("includes".to_string(), includes_argument(include_dirs));
    for (name, value) in caller {
        if props.contains_key(name) {
            return Err(config_error(format!(
                "FQBN `{}`: `--prop {name}={value}` collides with a builder-derived value for \
                 this compile; `{name}` is derived from the package and the source, so it is \
                 not a caller property",
                resolved.fqbn
            )));
        }
        props.insert(name.clone(), value.clone());
    }
    Ok(props)
}

/// `{includes}` — one quoted `-I` per directory.
///
/// Quoting is the recipe grammar's, not the shell's (see
/// [`crate::fqbn_recipe::split_command`]): a directory with a space survives as
/// one argument, and a Windows path keeps its backslashes.
pub(crate) fn includes_argument(dirs: &[NormalizedPath]) -> String {
    dirs.iter()
        .map(|dir| format!("-I\"{}\"", dir.display_slash()))
        .collect::<Vec<String>>()
        .join(" ")
}

/// Run a planned unit through the workspace's single subprocess funnel.
///
/// Nothing is executed by [`plan_unit`]; this is the only function that spawns,
/// and it creates the object's directory first so a fresh build tree works.
pub fn compile(unit: &CompileUnit) -> Result<CompileOutcome> {
    if let Some(parent) = unit.object.as_path().parent() {
        std::fs::create_dir_all(parent).map_err(|error| {
            config_error(format!(
                "cannot create the object directory {}: {error}",
                parent.display()
            ))
        })?;
    }
    let args: Vec<&str> = unit.recipe.argv.iter().map(String::as_str).collect();
    let output = fbuild_core::subprocess::run_command_blocking(&args, None, None, None)?;
    let object_bytes = std::fs::metadata(unit.object.as_path())
        .map(|metadata| metadata.len())
        .unwrap_or(0);
    Ok(CompileOutcome {
        label: unit.label(),
        exit_code: output.exit_code,
        stderr: output.stderr,
        object_bytes,
    })
}

fn file_name(path: &NormalizedPath) -> String {
    path.as_path()
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display_slash())
}

#[cfg(test)]
#[path = "fqbn_compile_tests.rs"]
mod tests;
