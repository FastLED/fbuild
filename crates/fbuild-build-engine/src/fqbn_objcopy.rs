//! The firmware-image half of the Arduino builder: the steps that run *after*
//! the link (FastLED/fbuild#1298, follow-up 4f).
//!
//! A linker writes an ELF, but a board does not flash an ELF. Arduino's builder
//! converts the linked image through every non-empty
//! `recipe.objcopy.<ext>.pattern` the package declares — the AVR core writes
//! both a `.hex` and a `.eep`, and the Seeeduino `mbed` core writes a `.bin`
//! (plus a `.zip` it builds from that `.bin`'s sibling `.hex`).
//!
//! Two decisions are the builder's, not the template's:
//!
//! - **Order.** Arduino's handler map is keyed by the suffix, so the steps run
//!   in **name order** (`bin`, `eep`, `hex`, `zip`). That is not cosmetic: a
//!   step may consume an earlier step's output — `mbed`'s
//!   `recipe.objcopy.zip.pattern` packages `{build.project_name}.hex`, not the
//!   ELF — so `hex` has to run before `zip`.
//! - **An empty recipe is not a recipe.** `Seeeduino:mbed@2.9.3` declares
//!   `recipe.objcopy.eep.pattern=` with no value. Arduino skips it; a planner
//!   that expanded it would refuse with "expands to an empty command" on a
//!   perfectly good package.
//!
//! The output path is derived, never guessed: every real recipe composes
//! `{build.path}/{build.project_name}.<ext>`, and the linked ELF's stem *is*
//! `build.project_name` (see [`crate::fqbn_link`]). Each expansion must name
//! that path, so a recipe that writes somewhere else is refused by name rather
//! than reported as a file the caller did not ask for.

use std::collections::HashMap;
use std::path::Path;

use fbuild_core::path::NormalizedPath;
use fbuild_core::{FbuildError, Result};

use crate::fqbn::ResolvedFqbn;
use crate::fqbn_link::{base_props, file_stem, merge_caller, remove_stale, require_names, size_of};
use crate::fqbn_recipe::{BuildRecipe, expand_recipe, recipe_keys};

fn config_error(message: impl Into<String>) -> FbuildError {
    FbuildError::ConfigError(message.into())
}

/// Prefix of the `platform.txt` recipes that convert the linked ELF.
pub const OBJCOPY_PREFIX: &str = "recipe.objcopy.";
/// Suffix every objcopy key carries; the text between the two is the extension.
pub const PATTERN_SUFFIX: &str = ".pattern";

/// The ELF whose firmware images are requested.
pub struct ObjcopyRequest<'a> {
    /// The linked `<name>.elf`; its stem is `build.project_name`.
    pub elf: &'a Path,
    /// Caller-supplied recipe properties (`runtime.ide.version`, …).
    pub caller_props: &'a HashMap<String, String>,
}

/// One firmware image: where it is written and the recipe that writes it.
#[derive(Debug, Clone)]
pub struct ObjcopyImage {
    /// `{build.path}/{build.project_name}.<ext>`.
    pub path: NormalizedPath,
    /// The recipe expanded for this image.
    pub recipe: BuildRecipe,
}

/// A planned conversion: the ELF, and one expansion per declared extension.
#[derive(Debug, Clone)]
pub struct ObjcopyPlan {
    /// The linked image every step reads (directly or through an earlier step).
    pub elf: NormalizedPath,
    /// The images, in the order they must be produced.
    pub images: Vec<ObjcopyImage>,
}

impl ObjcopyPlan {
    /// `recipe.objcopy.* 3 image(s) from Blink.elf`.
    #[must_use]
    pub fn label(&self) -> String {
        format!(
            "objcopy {} image(s) from {}",
            self.images.len(),
            self.elf.as_path().file_name().map_or_else(
                || self.elf.display_slash(),
                |name| name.to_string_lossy().into_owned()
            )
        )
    }
}

/// What running a plan produced.
#[derive(Debug, Clone)]
pub struct ObjcopyOutcome {
    /// How many steps ran before stopping.
    pub invocations: usize,
    /// The first non-zero exit code, or 0.
    pub exit_code: i32,
    /// The failing step's standard error, when there was one.
    pub stderr: String,
    /// The images the plan declared.
    pub images: usize,
    /// How many of those exist after the run.
    pub written: usize,
    /// The size of every image that exists, in plan order.
    pub image_bytes: Vec<u64>,
}

impl ObjcopyOutcome {
    /// True when every step exited 0 **and** every declared image exists.
    ///
    /// Exists, not non-empty: the real AVR `recipe.objcopy.eep.pattern` runs
    /// for every sketch and writes a zero-byte `.eep` when the program has no
    /// EEPROM data. A step that exits 0 and writes *nothing at all* is the
    /// failure worth catching — a stale or absent image would otherwise be
    /// reported as this run's output.
    #[must_use]
    pub fn success(&self) -> bool {
        self.exit_code == 0 && self.images > 0 && self.written == self.images
    }
}

/// Plan the conversion of `request.elf` into every image the package declares.
pub fn plan_objcopy(
    data_dir: &Path,
    resolved: &ResolvedFqbn,
    request: &ObjcopyRequest<'_>,
) -> Result<ObjcopyPlan> {
    let elf = NormalizedPath::new(request.elf);
    require_elf(resolved, &elf)?;
    let extensions = objcopy_extensions(resolved);
    if extensions.is_empty() {
        return Err(config_error(format!(
            "FQBN `{}`: {} declares no non-empty `{OBJCOPY_PREFIX}<ext>{PATTERN_SUFFIX}` recipe, \
             so there is no firmware image to convert {} into (declared recipes: {})",
            resolved.fqbn,
            resolved.platform_txt.display_slash(),
            elf.display_slash(),
            summarize_recipes(resolved)
        )));
    }
    let Some(parent) = elf.as_path().parent() else {
        return Err(config_error(format!(
            "FQBN `{}`: {} has no directory to write the firmware images next to",
            resolved.fqbn,
            elf.display_slash()
        )));
    };
    let parent = NormalizedPath::new(parent);
    let stem = file_stem(&elf);
    let mut props = base_props(resolved, &elf)?;
    props.insert("build.project_name".to_string(), stem.clone());
    merge_caller(resolved, &mut props, request.caller_props)?;
    let mut images: Vec<ObjcopyImage> = Vec::with_capacity(extensions.len());
    for extension in extensions {
        let key = format!("{OBJCOPY_PREFIX}{extension}{PATTERN_SUFFIX}");
        let path = parent.join(format!("{stem}.{extension}"));
        if path.as_path() == elf.as_path() {
            return Err(config_error(format!(
                "FQBN `{}`: `{key}` would overwrite its own input {}; the extension must differ \
                 from the link's",
                resolved.fqbn,
                elf.display_slash()
            )));
        }
        let recipe = expand_recipe(data_dir, resolved, &key, &props)?;
        require_names(resolved, &key, &recipe, &path)?;
        images.push(ObjcopyImage { path, recipe });
    }
    Ok(ObjcopyPlan { elf, images })
}

/// Run the plan; a step that fails stops the chain and names its key.
pub fn objcopy(plan: &ObjcopyPlan) -> Result<ObjcopyOutcome> {
    if !plan.elf.as_path().is_file() {
        return Err(config_error(format!(
            "{} does not exist; link it first (`fbuild fqbn <FQBN> --link <name>.elf … --run`) or \
             pass --objcopy in the same invocation as --link",
            plan.elf.display_slash()
        )));
    }
    let mut image_bytes: Vec<u64> = Vec::with_capacity(plan.images.len());
    let mut written = 0;
    for (index, image) in plan.images.iter().enumerate() {
        // A stale image is removed for the same reason a stale archive is: a
        // step that exits 0 without writing must not be measured against a
        // file from an earlier build.
        remove_stale(&image.path, "firmware image before writing it")?;
        let args: Vec<&str> = image.recipe.argv.iter().map(String::as_str).collect();
        let output = fbuild_core::subprocess::run_command_blocking(&args, None, None, None)
            .map_err(|error| {
                config_error(format!("`{}` could not run: {error}", image.recipe.key))
            })?;
        if output.exit_code != 0 {
            return Ok(ObjcopyOutcome {
                invocations: index + 1,
                exit_code: output.exit_code,
                stderr: format!(
                    "`{}` exited {}; no image was written for it\n{}",
                    image.recipe.key,
                    output.exit_code,
                    output.stderr.trim_end()
                ),
                images: plan.images.len(),
                written,
                image_bytes,
            });
        }
        let path = &image.path;
        if path.as_path().is_file() {
            written += 1;
            image_bytes.push(size_of(path));
        } else {
            return Ok(ObjcopyOutcome {
                invocations: index + 1,
                exit_code: 0,
                stderr: format!(
                    "`{}` exited 0 but wrote no {}",
                    image.recipe.key,
                    path.display_slash()
                ),
                images: plan.images.len(),
                written,
                image_bytes,
            });
        }
    }
    Ok(ObjcopyOutcome {
        invocations: plan.images.len(),
        exit_code: 0,
        stderr: String::new(),
        images: plan.images.len(),
        written,
        image_bytes,
    })
}

/// Every `<ext>` with a non-empty `recipe.objcopy.<ext>.pattern`, sorted.
///
/// Sorted because Arduino's handler map is keyed by the suffix: `bin`, `eep`,
/// `hex`, `zip`. Order matters — the `zip` step packages the `.hex`, not the
/// ELF, so `hex` must run first.
fn objcopy_extensions(resolved: &ResolvedFqbn) -> Vec<String> {
    let mut extensions: Vec<String> = resolved
        .platform_props
        .iter()
        .filter(|(_, value)| !value.trim().is_empty())
        .filter_map(|(key, _)| {
            key.strip_prefix(OBJCOPY_PREFIX)
                .and_then(|rest| rest.strip_suffix(PATTERN_SUFFIX))
                .filter(|extension| !extension.is_empty())
                .map(str::to_string)
        })
        .collect();
    extensions.sort();
    extensions
}

fn summarize_recipes(resolved: &ResolvedFqbn) -> String {
    const SHOWN: usize = 6;
    let keys = recipe_keys(resolved);
    if keys.is_empty() {
        return "no recipes".to_string();
    }
    if keys.len() <= SHOWN {
        return keys.join(", ");
    }
    format!("{}, … ({} total)", keys[..SHOWN].join(", "), keys.len())
}

/// The conversion reads the image the link wrote, so the input must be
/// `<name>.elf` — an extension is the last thing a caller may get wrong here.
fn require_elf(resolved: &ResolvedFqbn, elf: &NormalizedPath) -> Result<()> {
    if elf.as_path().extension().and_then(std::ffi::OsStr::to_str) == Some("elf") {
        return Ok(());
    }
    Err(config_error(format!(
        "FQBN `{}`: the objcopy step converts the linked `<name>.elf`, not {}",
        resolved.fqbn,
        elf.display_slash()
    )))
}

#[cfg(test)]
#[path = "fqbn_objcopy_tests.rs"]
mod tests;
