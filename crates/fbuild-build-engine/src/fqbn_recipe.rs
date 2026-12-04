//! Expand a resolved FQBN's `platform.txt` build recipe into the command it
//! names (FastLED/fbuild#1298, follow-up 4's first half).
//!
//! A resolved FQBN exposes two property maps and the toolchain its recipes
//! name (see [`crate::fqbn`] and [`crate::fqbn_toolchain`]). A build needs one
//! more thing: the *command*. Arduino writes that as a template in
//! `platform.txt`, e.g. the real Arduino AVR core:
//!
//! ```text
//! recipe.c.o.pattern="{compiler.path}{compiler.c.cmd}" {compiler.c.flags} \
//!   -mmcu={build.mcu} -DF_CPU={build.f_cpu} -DARDUINO={runtime.ide.version} \
//!   ... {includes} "{source_file}" -o "{object_file}"
//! ```
//!
//! This module expands that template and splits the result into an `argv`, so
//! a caller can *run* the compile without a shell, and without guessing which
//! words the quotes were protecting.
//!
//! What it does **not** do:
//!
//! - **Nothing is executed.** Expansion is data. Running the command, deciding
//!   what `{includes}` holds, and ordering sources is the builder's job.
//! - **No property is invented.** A reference that `boards.txt`, `platform.txt`
//!   and the caller together do not define is an error naming the reference —
//!   including the ones the Arduino builder derives itself (`build.arch`,
//!   `source_file`, …), because inventing `build.arch` from a `Platform` is
//!   exactly the kind of second rule this line of work refuses to add. The
//!   caller passes them (`--prop build.arch=AVR`), which also makes the values
//!   a build used auditable.
//! - **No shell parsing.** Only `"` groups; a backslash is a literal
//!   character, because Arduino recipes carry Windows paths inside quotes and
//!   a C-style escape rule would eat them.
//!
//! Two refusal rules are inherited, not reinvented: [`crate::fqbn_toolchain`]'s
//! expansion rules for `{…}` (no version guessed, nothing unset substituted),
//! and the collision rule here for a builder property that shadows a package
//! property.

use std::collections::HashMap;
use std::path::Path;

use fbuild_core::{FbuildError, Result};

use crate::fqbn::ResolvedFqbn;
use crate::fqbn_toolchain::{Expansion, ToolchainTool};

fn config_error(message: impl Into<String>) -> FbuildError {
    FbuildError::ConfigError(message.into())
}

/// The prefix every build recipe property carries in `platform.txt`.
pub const RECIPE_PREFIX: &str = "recipe.";

/// One recipe expanded for one board: the template, the command it became, and
/// that command as separate arguments.
#[derive(Debug, Clone)]
pub struct BuildRecipe {
    /// The `platform.txt` property that was expanded, e.g. `recipe.c.o.pattern`.
    pub key: String,
    /// The template, verbatim, as `platform.txt` declares it.
    pub template: String,
    /// The expanded command line, quotes preserved — what Arduino would run
    /// through a shell.
    pub command: String,
    /// The same command split into arguments, ready for a process spawn with no
    /// shell in between.
    pub argv: Vec<String>,
    /// Every installed tool the expansion resolved, in first-reference order.
    pub tools: Vec<ToolchainTool>,
}

impl BuildRecipe {
    /// `argv[0]` — the executable the recipe names, when the recipe names one.
    #[must_use]
    pub fn program(&self) -> Option<&str> {
        self.argv.first().map(String::as_str)
    }
}

/// Expand `key` (a `platform.txt` recipe) for a resolved FQBN.
///
/// `builder_props` are the values only a build knows — `source_file`,
/// `object_file`, `includes`, `build.path`, `build.project_name`, `build.arch`.
/// Passing one that the package already defines is refused.
pub fn expand_recipe(
    data_dir: &Path,
    resolved: &ResolvedFqbn,
    key: &str,
    builder_props: &HashMap<String, String>,
) -> Result<BuildRecipe> {
    expand_with_scope(data_dir, resolved, key, builder_props, None)
}

/// Expand a **tool-scoped** pattern: `tools.<tool>.<…>.pattern`.
///
/// A tool's own values name their siblings by short name — the real Arduino AVR
/// core writes `tools.avrdude.cmd.path={path}/bin/avrdude` and
/// `tools.avrdude.upload.pattern="{cmd.path}" "-C{config.path}" …` — so the
/// expansion has to fall back to the `tools.<tool>.` namespace for a reference
/// the package does not define globally. Everything else is
/// [`expand_recipe`]: nothing is executed, no property is invented.
pub fn expand_scoped_recipe(
    data_dir: &Path,
    resolved: &ResolvedFqbn,
    key: &str,
    builder_props: &HashMap<String, String>,
    scope: &str,
) -> Result<BuildRecipe> {
    expand_with_scope(data_dir, resolved, key, builder_props, Some(scope))
}

fn expand_with_scope(
    data_dir: &Path,
    resolved: &ResolvedFqbn,
    key: &str,
    builder_props: &HashMap<String, String>,
    scope: Option<&str>,
) -> Result<BuildRecipe> {
    let template = resolve_template(resolved, key)?;
    let mut expansion = Expansion::new(data_dir, resolved);
    if let Some(scope) = scope {
        expansion = expansion.scoped(scope);
    }
    expansion.extend(builder_props, key)?;
    let command = expansion.expand(&template, key)?;
    if command.trim().is_empty() {
        return Err(config_error(format!(
            "FQBN `{}`: `{key}={template}` expands to an empty command",
            resolved.fqbn
        )));
    }
    let argv = split_command(&command).map_err(|reason| {
        config_error(format!(
            "FQBN `{}`: `{key}` expands to `{command}`, which cannot be split into arguments: \
             {reason}",
            resolved.fqbn
        ))
    })?;
    Ok(BuildRecipe {
        key: key.to_string(),
        template,
        command,
        argv,
        tools: expansion.tools().to_vec(),
    })
}

/// The `recipe.<…>` properties a package declares, sorted — the answer to
/// "which recipe should I name?".
#[must_use]
pub fn recipe_keys(resolved: &ResolvedFqbn) -> Vec<String> {
    let mut keys: Vec<String> = resolved
        .platform_props
        .keys()
        .filter(|name| name.starts_with(RECIPE_PREFIX))
        .cloned()
        .collect();
    keys.sort();
    keys
}

fn resolve_template(resolved: &ResolvedFqbn, key: &str) -> Result<String> {
    if !key.starts_with(RECIPE_PREFIX) && !key.starts_with(TOOL_PREFIX) {
        return Err(config_error(format!(
            "FQBN `{}`: `{key}` is not a build recipe; recipes are named `{RECIPE_PREFIX}…` \
             (`{}` declares {})",
            resolved.fqbn,
            resolved.package.architecture(),
            summarize(&names(resolved))
        )));
    }
    resolved.platform_props.get(key).cloned().ok_or_else(|| {
        config_error(format!(
            "FQBN `{}`: {} declares no `{key}` (declared recipes: {})",
            resolved.fqbn,
            resolved.platform_txt.display_slash(),
            summarize(&recipe_keys(resolved))
        ))
    })
}

/// Prefix of a tool's own patterns in `platform.txt`
/// (`tools.avrdude.upload.pattern`). A tool pattern is not a `recipe.*`, so it
/// is expanded by [`expand_scoped_recipe`], which resolves `{path}` and friends
/// inside the tool's namespace.
pub const TOOL_PREFIX: &str = "tools.";

/// Every pattern name a package declares, `recipe.*` and `tools.*` alike — the
/// list a "which key did you mean" diagnostic shows.
fn names(resolved: &ResolvedFqbn) -> Vec<String> {
    let mut keys: Vec<String> = resolved
        .platform_props
        .keys()
        .filter(|name| {
            name.starts_with(RECIPE_PREFIX)
                || (name.starts_with(TOOL_PREFIX) && name.ends_with(PATTERN_TAIL))
        })
        .cloned()
        .collect();
    keys.sort();
    keys
}

/// Suffix every pattern property carries.
const PATTERN_TAIL: &str = ".pattern";

fn summarize(keys: &[String]) -> String {
    const SHOWN: usize = 6;
    if keys.is_empty() {
        return "no recipes".to_string();
    }
    if keys.len() <= SHOWN {
        return keys.join(", ");
    }
    format!("{}, … ({} total)", keys[..SHOWN].join(", "), keys.len())
}

/// Split an expanded recipe into arguments.
///
/// Arduino recipes quote with `"` only: whitespace separates arguments, a
/// quoted run is one argument (possibly empty), and a backslash is an ordinary
/// character — `"-IC:\\Arduino\\libraries"` must survive as the path it looks
/// like. An unterminated quote is refused rather than guessed at, because
/// guessing would compile a different file than the package asked for.
pub fn split_command(command: &str) -> std::result::Result<Vec<String>, String> {
    let mut args: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut in_argument = false;
    let mut quoted = false;
    for character in command.chars() {
        match character {
            '"' => {
                in_argument = true;
                quoted = !quoted;
            }
            _ if character.is_whitespace() && !quoted => {
                if in_argument {
                    args.push(std::mem::take(&mut current));
                    in_argument = false;
                }
            }
            _ => {
                in_argument = true;
                current.push(character);
            }
        }
    }
    if quoted {
        return Err("a `\"` is never closed".to_string());
    }
    if in_argument {
        args.push(current);
    }
    Ok(args)
}

#[cfg(test)]
#[path = "fqbn_recipe_tests.rs"]
mod tests;
