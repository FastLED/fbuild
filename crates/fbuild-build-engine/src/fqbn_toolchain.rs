//! The compiler a resolved FQBN's build recipes name (FastLED/fbuild#1298).
//!
//! An Arduino package does not carry its toolchain: `platform.txt` names it with
//! `{…}` references, and the compiler lives in a *tool* installed beside the
//! package. The measured Seeed core is the whole chain in three files:
//!
//! ```text
//! platform.txt  compiler.path={build.compiler_path}
//!               compiler.c.cmd={build.crossprefix}gcc
//! boards.txt    demo.build.compiler_path={runtime.tools.arm-none-eabi-gcc-7-2017q4.path}/bin/
//!               demo.build.crossprefix=arm-none-eabi-
//! on disk       <data>/packages/Seeeduino/tools/arm-none-eabi-gcc/7-2017q4/bin/arm-none-eabi-gcc
//! ```
//!
//! This module expands exactly that chain — `compiler.path` and
//! `compiler.c.cmd` — and returns the compiler executable plus the tool that
//! provides it. It is the data a `build --fqbn` needs; it evaluates no recipe
//! and executes nothing.
//!
//! Two rules are inherited from [`crate::fqbn`] rather than reinvented, because
//! a second rule for the same question is how an FQBN build starts depending on
//! what a machine happens to have installed:
//!
//! - **No version is guessed.** `{runtime.tools.<tool>.path}` with no version in
//!   the name resolves only when exactly one version of that tool is installed;
//!   several is refused, listing them, exactly as [`crate::fqbn::resolve`] does
//!   for package versions. A versioned name (`…-7-2017q4`) pins the version.
//! - **Nothing unset is invented.** A `{…}` reference that neither `boards.txt`
//!   nor `platform.txt` defines is an error naming the reference, because
//!   substituting an empty string would silently compile for another target.
//!
//! A missing compiler is **not** fatal to resolution: the caller still has the
//! board properties, so [`resolve_toolchain`] reports it as an error the same
//! way [`ResolvedFqbn::platform`] reports an unclaimed orchestrator, and the CLI
//! surfaces it in-band (`toolchain_error=`) beside a successful query.

use std::collections::HashMap;
use std::path::Path;

use fbuild_core::path::NormalizedPath;
use fbuild_core::{FbuildError, Result};

use crate::fqbn::ResolvedFqbn;

/// Directory under an Arduino data dir that holds installed tools.
pub const TOOLS_DIR: &str = "tools";
/// Directory that holds a package vendor's installed packages and tools.
const PACKAGES_DIR: &str = "packages";
/// Bounds `{…}` expansion: a `boards.txt`/`platform.txt` pair with a cycle
/// (`{a}` → `{b}` → `{a}`) must be refused, not spun on.
const MAX_EXPANSION_DEPTH: usize = 8;

/// `{runtime.platform.path}` — the package root, as the Arduino builder
/// defines it.
const RUNTIME_PLATFORM_PATH: &str = "runtime.platform.path";
/// Prefix of `{runtime.tools.<name>.path}`.
const RUNTIME_TOOL_PREFIX: &str = "runtime.tools.";
/// The only `runtime.tools.<name>.<prop>` this module expands.
const RUNTIME_TOOL_PROP_SUFFIX: &str = ".path";

fn config_error(message: impl Into<String>) -> FbuildError {
    FbuildError::ConfigError(message.into())
}

/// One installed Arduino tool: `<data>/packages/<packager>/tools/<name>/<version>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolchainTool {
    /// The packager whose `tools/` directory holds it, e.g. `Seeeduino`.
    pub packager: String,
    /// Tool name, e.g. `arm-none-eabi-gcc`.
    pub name: String,
    /// Installed tool version, e.g. `7-2017q4`.
    pub version: String,
    /// `<data>/packages/<packager>/tools/<name>/<version>`.
    pub root: NormalizedPath,
}

impl ToolchainTool {
    /// `Seeeduino:arm-none-eabi-gcc@7-2017q4` — the identity a diagnostic or a
    /// log line can be compared against.
    #[must_use]
    pub fn label(&self) -> String {
        format!("{}:{}@{}", self.packager, self.name, self.version)
    }
}

/// The compiler a package's build recipes name, and the tool providing it.
#[derive(Debug, Clone)]
pub struct FqbnToolchain {
    /// Expanded `compiler.path`.
    pub compiler_path: NormalizedPath,
    /// Expanded `compiler.c.cmd`, joined onto [`Self::compiler_path`] when the
    /// command is a bare name (which is how Arduino writes it).
    pub cc: NormalizedPath,
    /// Every tool the expansion touched, in the order it was first referenced.
    pub tools: Vec<ToolchainTool>,
}

impl FqbnToolchain {
    /// The tool whose installed directory contains the compiler.
    ///
    /// `None` when `compiler.path` points at the package itself or at the host
    /// (`{runtime.platform.path}/tools/bin/`, `/usr/bin/`), so a caller can say
    /// "the package ships its compiler" instead of inventing a tool identity.
    #[must_use]
    pub fn provider(&self) -> Option<&ToolchainTool> {
        self.tools
            .iter()
            .find(|tool| self.cc.relative_to(&tool.root).is_some())
    }

    /// `arm-none-eabi-gcc@7-2017q4` when a tool provides the compiler, else the
    /// compiler's file name.
    #[must_use]
    pub fn label(&self) -> String {
        match self.provider() {
            Some(tool) => format!("{}@{}", tool.name, tool.version),
            None => file_name(&self.cc),
        }
    }
}

/// Resolve the compiler a package's build recipes name.
///
/// `data_dir` is the same Arduino data directory [`crate::fqbn::resolve`] was
/// given; `resolved` carries the package root and the merged `boards.txt` /
/// `platform.txt` properties.
pub fn resolve_toolchain(data_dir: &Path, resolved: &ResolvedFqbn) -> Result<FqbnToolchain> {
    let platform_txt = resolved.platform_txt.display_slash();
    let compiler_path_template = resolved
        .platform_props
        .get("compiler.path")
        .ok_or_else(|| {
            config_error(format!(
                "FQBN `{}`: {} declares no `compiler.path`, so the package names no compiler \
                 directory",
                resolved.fqbn, platform_txt
            ))
        })?;
    let cc_template = resolved
        .platform_props
        .get("compiler.c.cmd")
        .ok_or_else(|| {
            config_error(format!(
                "FQBN `{}`: {} declares no `compiler.c.cmd`, so the package names no C compiler",
                resolved.fqbn, platform_txt
            ))
        })?;

    let mut expansion = Expansion::new(data_dir, resolved);
    let compiler_path_text = expansion.expand(compiler_path_template, "compiler.path")?;
    if compiler_path_text.trim().is_empty() {
        return Err(config_error(format!(
            "FQBN `{}`: `compiler.path={compiler_path_template}` expands to an empty path",
            resolved.fqbn
        )));
    }
    let compiler_path = NormalizedPath::from(compiler_path_text.as_str());
    let cc_text = expansion.expand(cc_template, "compiler.c.cmd")?;
    if cc_text.trim().is_empty() {
        return Err(config_error(format!(
            "FQBN `{}`: `compiler.c.cmd={cc_template}` expands to an empty command",
            resolved.fqbn
        )));
    }
    let cc = if Path::new(&cc_text).is_absolute() {
        NormalizedPath::from(cc_text.as_str())
    } else {
        compiler_path.join(&cc_text)
    };
    if !cc.as_path().is_file() {
        return Err(config_error(format!(
            "FQBN `{}`: its compiler is missing at {} ({} declares compiler.path={} and \
             compiler.c.cmd={}){}",
            resolved.fqbn,
            cc.display_slash(),
            platform_txt,
            compiler_path_template,
            cc_template,
            expansion.install_hint()
        )));
    }
    Ok(FqbnToolchain {
        compiler_path,
        cc,
        tools: expansion.tools,
    })
}

fn file_name(path: &NormalizedPath) -> String {
    path.as_path()
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display_slash())
}

/// One `{…}` expansion pass over a `boards.txt` / `platform.txt` pair.
///
/// Shared with [`crate::fqbn_recipe`], which overlays the builder-supplied
/// properties a recipe names (`source_file`, `object_file`, `includes`, …)
/// onto the same map instead of growing a second expansion rule.
pub(crate) struct Expansion<'a> {
    data_dir: &'a Path,
    package: &'a ResolvedFqbn,
    /// `platform.txt` overlaid with the board's own properties — a board may
    /// override a platform default, which is how `{build.compiler_path}` flows
    /// into `compiler.path`.
    props: HashMap<String, String>,
    tools: Vec<ToolchainTool>,
    /// The last tool placeholder that failed to resolve, for the "install it"
    /// hint appended to a missing-compiler error.
    missing_tool: Option<String>,
    /// `tools.<tool>.` — set when expanding a *tool-scoped* pattern, whose
    /// values reference their siblings by short name (`{path}`, `{cmd.path}`).
    /// `None` for the package-wide `recipe.*` templates.
    scope: Option<String>,
}

impl<'a> Expansion<'a> {
    pub(crate) fn new(data_dir: &'a Path, package: &'a ResolvedFqbn) -> Self {
        let mut props = package.platform_props.clone();
        props.extend(package.board_props.clone());
        Self {
            data_dir,
            package,
            props,
            tools: Vec::new(),
            missing_tool: None,
            scope: None,
        }
    }

    /// Resolve a short `{…}` reference inside the tool's own namespace.
    ///
    /// A `tools.<tool>.*` value may name a sibling by its bare name — the real
    /// Arduino AVR core writes `tools.avrdude.cmd.path={path}/bin/avrdude` and
    /// `tools.avrdude.config.path={path}/etc/avrdude.conf`, where `{path}` is
    /// `tools.avrdude.path`. Arduino's builder resolves that by looking the
    /// reference up in the tool's own property set; the package-wide map is
    /// still consulted **first**, because it is the package's own declaration
    /// and a tool may legitimately shadow nothing.
    pub(crate) fn scoped(mut self, prefix: impl Into<String>) -> Self {
        self.scope = Some(prefix.into());
        self
    }

    /// Overlay caller-supplied *builder* properties (`source_file`,
    /// `object_file`, `includes`, `build.path`, …) onto the package's own.
    ///
    /// A collision is refused rather than resolved: a builder value that
    /// shadows a `boards.txt`/`platform.txt` property would silently compile
    /// for a different target, which is the one failure mode this module
    /// exists to prevent.
    pub(crate) fn extend(
        &mut self,
        extra: &std::collections::HashMap<String, String>,
        key: &str,
    ) -> Result<()> {
        for (name, value) in extra {
            if self.props.contains_key(name) {
                return Err(config_error(format!(
                    "FQBN `{}`: `{key}` was given `{name}={value}`, but `{name}` is already \
                     defined by boards.txt/platform.txt; fbuild does not override a package \
                     property",
                    self.package.fqbn
                )));
            }
            self.props.insert(name.clone(), value.clone());
        }
        Ok(())
    }

    /// Every tool the expansion touched, in first-reference order.
    pub(crate) fn tools(&self) -> &[ToolchainTool] {
        &self.tools
    }

    /// Expand every `{…}` in `template` until none is left.
    ///
    /// One pass expands **every** reference at the current level, so the depth
    /// bound counts nesting (a value that itself contains a reference), not the
    /// number of references: an Arduino recipe names a dozen properties in one
    /// line, and a per-reference budget would refuse a perfectly ordinary
    /// `recipe.c.o.pattern` as a "cycle".
    pub(crate) fn expand(&mut self, template: &str, key: &str) -> Result<String> {
        let mut text = template.to_string();
        for _ in 0..MAX_EXPANSION_DEPTH {
            let (expanded, replaced) = self.expand_level(&text, key, template)?;
            text = expanded;
            if !replaced {
                return Ok(text);
            }
        }
        Err(config_error(format!(
            "FQBN `{}`: `{key}` value `{template}` does not finish expanding after \
             {MAX_EXPANSION_DEPTH} passes (a `{{…}}` cycle in boards.txt/platform.txt)",
            self.package.fqbn
        )))
    }

    /// One expansion pass: every `{…}` in `text` replaced, values included
    /// verbatim (a nested reference is left for the next pass).
    fn expand_level(&mut self, text: &str, key: &str, template: &str) -> Result<(String, bool)> {
        let mut out = String::with_capacity(text.len());
        let mut rest = text;
        let mut replaced = false;
        while let Some(open) = rest.find('{') {
            let Some(close) = rest[open..].find('}').map(|offset| open + offset) else {
                return Err(config_error(format!(
                    "FQBN `{}`: `{key}` value `{template}` has an unclosed `{{` at byte {open}",
                    self.package.fqbn
                )));
            };
            out.push_str(&rest[..open]);
            let reference = rest[open + 1..close].to_string();
            out.push_str(&self.reference(&reference, key, template)?);
            rest = &rest[close + 1..];
            replaced = true;
        }
        out.push_str(rest);
        Ok((out, replaced))
    }

    fn reference(&mut self, reference: &str, key: &str, template: &str) -> Result<String> {
        if reference == RUNTIME_PLATFORM_PATH {
            return Ok(self.package.package.root().display_slash());
        }
        if let Some(rest) = reference.strip_prefix(RUNTIME_TOOL_PREFIX) {
            let Some(tool) = rest.strip_suffix(RUNTIME_TOOL_PROP_SUFFIX) else {
                return Err(config_error(format!(
                    "FQBN `{}`: `{key}` value `{template}` references `{{{reference}}}`, but \
                     only `{{runtime.tools.<tool>.path}}` is expanded here",
                    self.package.fqbn
                )));
            };
            let tool = self.tool(tool, key)?;
            return Ok(tool.root.display_slash());
        }
        if let Some(value) = self.props.get(reference) {
            return Ok(value.clone());
        }
        if let Some(scope) = &self.scope {
            if let Some(value) = self.props.get(&format!("{scope}{reference}")) {
                return Ok(value.clone());
            }
        }
        let scope = self
            .scope
            .as_ref()
            .map_or(String::new(), |scope| format!(" in `{scope}`"));
        Err(config_error(format!(
            "FQBN `{}`: `{key}` value `{template}` references `{{{reference}}}`{scope}, which \
             neither boards.txt nor platform.txt defines; fbuild does not substitute an empty \
             value",
            self.package.fqbn
        )))
    }

    /// Resolve `{runtime.tools.<placeholder>.path}` to an installed tool.
    ///
    /// `placeholder` is either a bare tool name or `<name>-<version>` — the
    /// Arduino builder publishes both spellings, and vendor cores use the
    /// versioned one to pin their toolchain.
    fn tool(&mut self, placeholder: &str, key: &str) -> Result<&ToolchainTool> {
        let own = self.candidates(placeholder, Some(self.package.package.vendor()));
        let matches = if own.is_empty() {
            self.candidates(placeholder, None)
        } else {
            own
        };
        match matches.len() {
            0 => {
                self.missing_tool = Some(placeholder.to_string());
                Err(config_error(format!(
                    "FQBN `{}`: `{key}` needs tool `{placeholder}`, which is not installed under \
                     {}{}",
                    self.package.fqbn,
                    self.tools_root(self.package.package.vendor())
                        .display_slash(),
                    self.installed_tool_hint(placeholder)
                )))
            }
            1 => {
                let tool = matches.into_iter().next().unwrap_or_else(|| unreachable!());
                if !self.tools.contains(&tool) {
                    self.tools.push(tool.clone());
                }
                Ok(self
                    .tools
                    .iter()
                    .find(|known| **known == tool)
                    .unwrap_or_else(|| unreachable!()))
            }
            _ => Err(config_error(format!(
                "FQBN `{}`: `{key}` needs tool `{placeholder}`, and {} installed tools match it \
                 ({}); install exactly one version or name the version in the package",
                self.package.fqbn,
                matches.len(),
                matches
                    .iter()
                    .map(ToolchainTool::label)
                    .collect::<Vec<String>>()
                    .join(", ")
            ))),
        }
    }

    /// Installed tools matching `placeholder`, optionally only under one
    /// packager.
    fn candidates(&self, placeholder: &str, packager: Option<&str>) -> Vec<ToolchainTool> {
        let mut found: Vec<ToolchainTool> = Vec::new();
        let packagers = match packager {
            Some(only) => vec![only.to_string()],
            None => directory_names(&self.packages_root()),
        };
        for packager in packagers {
            let tools_root = self.tools_root(&packager);
            for name in directory_names(&tools_root) {
                for version in directory_names(&tools_root.join(&name)) {
                    if placeholder == name || placeholder == format!("{name}-{version}") {
                        found.push(ToolchainTool {
                            root: tools_root.join(&name).join(&version),
                            packager: packager.clone(),
                            name: name.clone(),
                            version,
                        });
                    }
                }
            }
        }
        found
    }

    fn packages_root(&self) -> NormalizedPath {
        NormalizedPath::new(self.data_dir).join(PACKAGES_DIR)
    }

    fn tools_root(&self, packager: &str) -> NormalizedPath {
        self.packages_root().join(packager).join(TOOLS_DIR)
    }

    fn installed_tool_hint(&self, placeholder: &str) -> String {
        let root = self.tools_root(self.package.package.vendor());
        let names = directory_names(&root);
        if names.is_empty() {
            return format!(
                " (no tools are installed for `{}`)",
                self.package.package.vendor()
            );
        }
        let matching: Vec<String> = names
            .iter()
            .filter(|name| placeholder.starts_with(name.as_str()))
            .cloned()
            .collect();
        if matching.is_empty() {
            return format!(" (installed tools: {})", names.join(", "));
        }
        format!(
            " (installed versions of {}: {})",
            matching.join(", "),
            matching
                .iter()
                .flat_map(|name| directory_names(&root.join(name)))
                .collect::<Vec<String>>()
                .join(", ")
        )
    }

    /// Where to install the tool a missing compiler needs, when a
    /// `{runtime.tools.*}` reference is what named it.
    fn install_hint(&self) -> String {
        match &self.missing_tool {
            Some(tool) => format!(
                "; install tool `{tool}` under {}",
                self.tools_root(self.package.package.vendor())
                    .display_slash()
            ),
            None => String::new(),
        }
    }
}

/// Directory names under `root`, sorted; a missing directory is an empty list.
fn directory_names(root: &NormalizedPath) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(root.as_path()) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .filter_map(|entry| entry.ok())
        .filter(|entry| entry.path().is_dir())
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

#[cfg(test)]
#[path = "fqbn_toolchain_tests.rs"]
mod tests;
