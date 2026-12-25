//! `fbuild fqbn` — resolve an Arduino FQBN against installed packages.
//!
//! FastLED/fbuild#1298 delivered the resolver (`fbuild_build::fqbn`); this is
//! its CLI surface, so the resolution is reachable without writing Rust, and
//! so the resolver has a production caller instead of only tests. It prints
//! the normalized board properties plus `platform.txt` verbatim, and the one
//! native orchestrator the package claims (or why it claims none).
//!
//! A query downloads nothing: it consumes packages an Arduino tool has already
//! installed at
//! `<data_dir>/packages/<vendor>/hardware/<architecture>/<version>/`, which is
//! the layout `arduino-cli` and the Arduino IDE produce.
//!
//! `--install --package-index <file>` is the separate verb that populates that
//! layout from a caller-supplied package index, checksum-verifying every
//! archive before extraction (FastLED/fbuild#1298 follow-up 3). A build never
//! reaches it.
//!
//! Output is deterministic (`key=value`, sorted), so it pipes:
//!
//! ```text
//! fbuild fqbn arduino:avr:uno | grep '^board.build.mcu='
//! ```

use fbuild_build::fqbn::{Fqbn, ResolvedFqbn, resolve as resolve_fqbn};
use fbuild_build::fqbn_compile::{
    CompileOutcome, CompileUnit, UnitRequest, compile as compile_unit, core_sources, plan_unit,
};
use fbuild_build::fqbn_install;
use fbuild_build::fqbn_libraries::{LibrarySelection, plan_for_sketch};
use fbuild_build::fqbn_recipe::{BuildRecipe, expand_recipe};
use fbuild_build::fqbn_toolchain::{FqbnToolchain, resolve_toolchain};
use fbuild_core::path::NormalizedPath;
use serde_json::json;

/// One `fbuild fqbn` invocation.
pub struct FqbnQuery<'a> {
    /// The raw FQBN (`vendor:architecture:board[:menu=value,…]`).
    pub raw: &'a str,
    /// Explicit installed package version; required when several are installed.
    pub version: Option<&'a str>,
    /// Explicit Arduino data directory (overrides the environment and defaults).
    pub data_dir: Option<&'a str>,
    /// Emit one JSON document instead of `key=value` lines.
    pub json: bool,
    /// Expand this `platform.txt` recipe (`recipe.c.o.pattern`, …).
    pub recipe: Option<&'a str>,
    /// Builder-supplied recipe properties, `key=value` (`source_file`, …).
    pub props: &'a [String],
    /// Sketch whose includes drive library discovery (`…/Blink/Blink.ino`).
    pub sketch: Option<&'a str>,
    /// Extra directories that hold libraries, after the defaults.
    pub library_roots: &'a [String],
}

/// One `--compile` request: a translation unit to plan, and optionally run.
pub struct CompileQuery<'a> {
    /// The translation unit (`.c`, `.cpp`, `.S`).
    pub source: &'a str,
    /// The object file the recipe writes; its directory is `build.path`.
    pub object: &'a str,
    /// Extra `-I` directories, after the package's own.
    pub includes: &'a [String],
    /// Execute the planned command instead of only printing it.
    pub run: bool,
}

/// Entry point. Returns a process exit code: 0 resolved (and, with
/// `--compile --run`, compiled), 1 otherwise.
pub fn run(query: &FqbnQuery<'_>, compile: Option<&CompileQuery<'_>>) -> i32 {
    match prepare(query, compile) {
        Ok(prepared) => {
            crate::output::result_text(prepared.text);
            prepared.exit
        }
        Err(message) => {
            crate::output::diagnostic(format!("fqbn: {message}"));
            1
        }
    }
}

/// A rendered report plus the exit code its content implies.
struct Prepared {
    text: String,
    exit: i32,
}

/// A `--compile` request resolved into the unit that would run, and what
/// happened when `--run` asked for it.
struct Compiled {
    unit: CompileUnit,
    outcome: Option<CompileOutcome>,
}

/// One `fbuild fqbn --install --package-index <file>` invocation.
pub struct FqbnInstall<'a> {
    /// The raw FQBN (`vendor:architecture:board[:menu=value,…]`).
    pub raw: &'a str,
    /// Package version to install; required when the index offers several.
    pub version: Option<&'a str>,
    /// Explicit Arduino data directory (overrides the environment and defaults).
    pub data_dir: Option<&'a str>,
    /// Local `package_<vendor>_index.json`; the trust root for the install.
    pub index: &'a str,
    /// Emit the report as one JSON document instead of `key=value` lines.
    pub json: bool,
}

/// Entry point for `--install`. Returns a process exit code: 0 installed.
pub async fn run_install(request: &FqbnInstall<'_>) -> i32 {
    match install_and_render(request).await {
        Ok(text) => {
            crate::output::result_text(text);
            0
        }
        Err(message) => {
            crate::output::diagnostic(format!("fqbn install: {message}"));
            1
        }
    }
}

/// Plan and install in one step: no printing, no exiting, so it is testable.
///
/// The plan goes to stderr before the first download, because a vendor core
/// plus its toolchain is tens to hundreds of megabytes and a silent install
/// looks like a hang. The report (what was installed, what was already there)
/// goes to stdout, so it pipes.
pub async fn install_and_render(request: &FqbnInstall<'_>) -> Result<String, String> {
    let fqbn = Fqbn::parse(request.raw).map_err(|error| error.to_string())?;
    let data_dir = arduino_data_dir(request.data_dir)?;
    if request.index.trim().is_empty() {
        return Err("no package index given; pass --package-index <file>".to_string());
    }
    let index = NormalizedPath::from(request.index);
    let plan = fqbn_install::plan(index.as_path(), &fqbn, request.version, &data_dir)
        .map_err(|error| error.to_string())?;
    crate::output::diagnostic(plan.render());
    let report = fqbn_install::install(&plan)
        .await
        .map_err(|error| error.to_string())?;
    if request.json {
        let steps = report
            .steps
            .iter()
            .map(|step| {
                json!({
                    "target": step.target,
                    "state": if step.reused { "reused" } else { "installed" },
                    "destination": step.destination.display_slash(),
                    "bytes": step.downloaded_bytes,
                })
            })
            .collect::<Vec<_>>();
        let document = json!({ "fqbn": fqbn.canonical(), "steps": steps });
        return serde_json::to_string_pretty(&document)
            .map(|text| format!("{text}\n"))
            .map_err(|error| error.to_string());
    }
    Ok(report.render())
}

/// Resolve and format in one step: no printing, no exiting, so it is testable.
///
/// Test-facing only: the binary goes through [`prepare`] so a compile request
/// shares one render.
#[cfg(test)]
pub fn resolve_and_render(query: &FqbnQuery<'_>) -> Result<String, String> {
    prepare(query, None).map(|prepared| prepared.text)
}

/// Resolve, plan the requested compile, and run it when asked. The compile
/// section is **in-band** (`compile_error=`) because the resolution is still
/// the answer to the query; only the exit code reports that the request — not
/// the resolution — failed.
fn prepare(query: &FqbnQuery<'_>, compile: Option<&CompileQuery<'_>>) -> Result<Prepared, String> {
    let fqbn = Fqbn::parse(query.raw).map_err(|error| error.to_string())?;
    let data_dir = arduino_data_dir(query.data_dir)?;
    if !data_dir.as_path().is_dir() {
        return Err(format!(
            "Arduino data directory {} does not exist; install the package with an \
             Arduino tool or pass --arduino-data-dir",
            data_dir.display_slash()
        ));
    }
    let resolved = resolve_fqbn(data_dir.as_path(), &fqbn, query.version)
        .map_err(|error| error.to_string())?;
    let props = parse_builder_props(query.props)?;
    let selection = query
        .sketch
        .map(|sketch| discover(&resolved, &data_dir, sketch, query.library_roots));
    let library_includes = match &selection {
        Some(Ok(selection)) => selection.include_dirs(),
        _ => Vec::new(),
    };
    let compiled = compile
        .map(|request| plan_compile(&resolved, &data_dir, request, &props, &library_includes));
    let exit = match &compiled {
        None => 0,
        Some(Err(_)) => 1,
        Some(Ok(compiled)) => match &compiled.outcome {
            Some(outcome) if !outcome.success() => 1,
            _ => 0,
        },
    };
    // A discovery failure is the request's, not the resolution's: the board
    // properties are still printed, and the exit code reports the failure.
    let exit = if matches!(selection, Some(Err(_))) {
        1
    } else {
        exit
    };
    let text = if query.json {
        render_json(
            &resolved,
            &data_dir,
            query.recipe,
            &props,
            &compiled,
            &selection,
        )
    } else {
        render_text(
            &resolved,
            &data_dir,
            query.recipe,
            &props,
            &compiled,
            &selection,
        )
    };
    Ok(Prepared { text, exit })
}

/// Discover the libraries the sketch includes, through the resolver's own
/// entry point, and map the failure to the report's string form.
fn discover(
    resolved: &ResolvedFqbn,
    data_dir: &NormalizedPath,
    sketch: &str,
    library_roots: &[String],
) -> std::result::Result<LibrarySelection, String> {
    let roots: Vec<NormalizedPath> = library_roots
        .iter()
        .map(|root| NormalizedPath::from(root.as_str()))
        .collect();
    plan_for_sketch(
        data_dir.as_path(),
        resolved,
        std::path::Path::new(sketch),
        &roots,
    )
    .map_err(|error| error.to_string())
}

/// Plan one compile, and run it when the caller asked.
///
/// The derived builder properties (`build.arch`, `build.core.path`,
/// `build.variant.path`, `build.path`, `source_file`, `object_file`,
/// `includes`) come from [`plan_unit`]; the caller's `--prop` values supply
/// what only a build knows (`runtime.ide.version`), and a collision is refused
/// there, not resolved here.
fn plan_compile(
    resolved: &ResolvedFqbn,
    data_dir: &NormalizedPath,
    request: &CompileQuery<'_>,
    props: &std::collections::HashMap<String, String>,
    library_includes: &[NormalizedPath],
) -> Result<Compiled, String> {
    let mut includes: Vec<NormalizedPath> = request
        .includes
        .iter()
        .map(|dir| NormalizedPath::from(dir.as_str()))
        .collect();
    includes.extend(library_includes.iter().cloned());
    let unit = plan_unit(
        data_dir.as_path(),
        resolved,
        &UnitRequest {
            source: std::path::Path::new(request.source),
            object: std::path::Path::new(request.object),
            extra_includes: &includes,
            caller_props: props,
        },
    )
    .map_err(|error| error.to_string())?;
    let outcome = if request.run {
        Some(compile_unit(&unit).map_err(|error| error.to_string())?)
    } else {
        None
    };
    Ok(Compiled { unit, outcome })
}

/// List the package core library's compilable sources — the source set a
/// build feeds to `recipe.*.o.pattern`.
pub fn sources_and_render(query: &FqbnQuery<'_>) -> Result<String, String> {
    let fqbn = Fqbn::parse(query.raw).map_err(|error| error.to_string())?;
    let data_dir = arduino_data_dir(query.data_dir)?;
    let resolved = resolve_fqbn(data_dir.as_path(), &fqbn, query.version)
        .map_err(|error| error.to_string())?;
    let sources = core_sources(&resolved).map_err(|error| error.to_string())?;
    let paths: Vec<String> = sources.iter().map(NormalizedPath::display_slash).collect();
    if query.json {
        let document = json!({ "fqbn": resolved.fqbn.canonical(), "sources": paths });
        let mut text =
            serde_json::to_string_pretty(&document).map_err(|error| error.to_string())?;
        text.push('\n');
        return Ok(text);
    }
    Ok(paths
        .iter()
        .map(|path| format!("{path}\n"))
        .collect::<String>())
}

/// Entry point for `--sources`.
pub fn run_sources(query: &FqbnQuery<'_>) -> i32 {
    match sources_and_render(query) {
        Ok(text) => {
            crate::output::result_text(text);
            0
        }
        Err(message) => {
            crate::output::diagnostic(format!("fqbn sources: {message}"));
            1
        }
    }
}

/// `--prop key=value` pairs, in the order given.
///
/// A malformed pair is a caller error (exit 1) rather than an in-band report:
/// a property the caller meant to pass but misspelled would otherwise expand
/// into a command that silently omits it.
pub(crate) fn parse_builder_props(
    raw: &[String],
) -> Result<std::collections::HashMap<String, String>, String> {
    let mut props = std::collections::HashMap::new();
    for pair in raw {
        let Some((name, value)) = pair.split_once('=') else {
            return Err(format!(
                "--prop `{pair}` is not `key=value`; pass e.g. --prop source_file=/w/Blink.c"
            ));
        };
        if name.trim().is_empty() {
            return Err(format!(
                "--prop `{pair}` has an empty property name; pass e.g. --prop source_file=…"
            ));
        }
        props.insert(name.trim().to_string(), value.trim().to_string());
    }
    Ok(props)
}

/// Expand the requested recipe, or say why it cannot be expanded. In-band for
/// the same reason as the orchestrator and toolchain: the properties remain
/// the answer to the query.
fn recipe_of(
    resolved: &ResolvedFqbn,
    data_dir: &NormalizedPath,
    key: Option<&str>,
    props: &std::collections::HashMap<String, String>,
) -> Option<Result<BuildRecipe, String>> {
    let key = key?;
    Some(expand_recipe(data_dir.as_path(), resolved, key, props).map_err(|error| error.to_string()))
}

/// The resolution as `key=value` lines: identity first, then the two property
/// maps under `board.` / `platform.`, each sorted by key.
fn render_text(
    resolved: &ResolvedFqbn,
    data_dir: &NormalizedPath,
    recipe_key: Option<&str>,
    props: &std::collections::HashMap<String, String>,
    compiled: &Option<Result<Compiled, String>>,
    libraries: &Option<std::result::Result<LibrarySelection, String>>,
) -> String {
    let mut out = String::new();
    push_pair(&mut out, "fqbn", &resolved.fqbn.canonical());
    push_pair(
        &mut out,
        "package",
        &resolved.package.root().display_slash(),
    );
    push_pair(&mut out, "vendor", resolved.package.vendor());
    push_pair(&mut out, "architecture", resolved.package.architecture());
    push_pair(&mut out, "board_id", &resolved.fqbn.board);
    push_pair(&mut out, "package_version", resolved.package.version());
    match orchestrator_name(resolved) {
        Ok(name) => push_pair(&mut out, "orchestrator", &name),
        Err(reason) => push_pair(&mut out, "orchestrator_error", &reason),
    }
    match toolchain_of(resolved, data_dir) {
        Ok(toolchain) => {
            push_pair(&mut out, "toolchain", &toolchain.label());
            push_pair(&mut out, "compiler", &toolchain.cc.display_slash());
        }
        Err(reason) => push_pair(&mut out, "toolchain_error", &reason),
    }
    match recipe_of(resolved, data_dir, recipe_key, props) {
        Some(Ok(recipe)) => {
            push_pair(&mut out, "recipe", &recipe.key);
            push_pair(&mut out, "command", &recipe.command);
        }
        Some(Err(reason)) => push_pair(&mut out, "recipe_error", &reason),
        None => {}
    }
    push_compile_text(&mut out, compiled);
    push_libraries_text(&mut out, libraries);
    out.push_str("# board properties (boards.txt, with the FQBN's menus applied)\n");
    push_sorted(&mut out, "board.", &resolved.board_props);
    out.push_str("# platform properties (platform.txt, verbatim)\n");
    push_sorted(&mut out, "platform.", &resolved.platform_props);
    out
}

/// The orchestrator the package claims, or the reason it claims none.
///
/// The name is the [`fbuild_core::Platform`] serialized identity
/// (`atmelavr`, `espressif32`, …) — the same token the daemon uses for
/// orchestrator dispatch — so the line can be compared in a script, not just
/// read. A vendor core whose `build.mcu` names a CPU core (`cortex-m4`)
/// claims nothing; its refusal is reported as `orchestrator_error` while the
/// query itself still succeeds, because the properties remain the answer.
fn orchestrator_name(resolved: &ResolvedFqbn) -> Result<String, String> {
    let platform = resolved.platform().map_err(|error| error.to_string())?;
    let serialized = serde_json::to_string(&platform).map_err(|error| error.to_string())?;
    Ok(serialized.trim_matches('"').to_string())
}

/// The compiler the package's own recipes name, or why it cannot be named.
///
/// Reported in-band for the same reason as the orchestrator: the board
/// properties are the answer to the query, and a package whose toolchain is not
/// installed is still a package an FQBN names correctly. A caller that is about
/// to build reads `toolchain_error=` and stops.
fn toolchain_of(
    resolved: &ResolvedFqbn,
    data_dir: &NormalizedPath,
) -> Result<FqbnToolchain, String> {
    resolve_toolchain(data_dir.as_path(), resolved).map_err(|error| error.to_string())
}

fn toolchain_json(toolchain: &FqbnToolchain) -> serde_json::Value {
    let tools: Vec<serde_json::Value> = toolchain
        .tools
        .iter()
        .map(|tool| {
            json!({
                "packager": tool.packager,
                "name": tool.name,
                "version": tool.version,
                "path": tool.root.display_slash(),
            })
        })
        .collect();
    json!({
        "label": toolchain.label(),
        "compiler": toolchain.cc.display_slash(),
        "compiler_path": toolchain.compiler_path.display_slash(),
        "tools": tools,
    })
}

fn recipe_json(recipe: &BuildRecipe) -> serde_json::Value {
    json!({
        "key": recipe.key,
        "template": recipe.template,
        "command": recipe.command,
        "argv": recipe.argv,
        "tools": recipe
            .tools
            .iter()
            .map(|tool| tool.label())
            .collect::<Vec<String>>(),
    })
}

/// The library-discovery section of the text report: what the sketch includes
/// selected, what has no provider, and why discovery failed (in-band, because
/// the board properties remain the answer to the query).
fn push_libraries_text(
    out: &mut String,
    libraries: &Option<std::result::Result<LibrarySelection, String>>,
) {
    let Some(result) = libraries else {
        return;
    };
    let selection = match result {
        Ok(selection) => selection,
        Err(reason) => {
            push_pair(out, "library_error", reason);
            return;
        }
    };
    push_pair(out, "library_count", &selection.libraries.len().to_string());
    for (index, library) in selection.libraries.iter().enumerate() {
        push_pair(out, &format!("library.{index}"), &library.name);
        push_pair(
            out,
            &format!("library_root.{index}"),
            &library.root.display_slash(),
        );
        for (position, dir) in library.include_dirs.iter().enumerate() {
            push_pair(
                out,
                &format!("library_include.{index}.{position}"),
                &dir.display_slash(),
            );
        }
        for (position, source) in library.sources.iter().enumerate() {
            push_pair(
                out,
                &format!("library_source.{index}.{position}"),
                &source.display_slash(),
            );
        }
    }
    push_pair(
        out,
        "unresolved_header_count",
        &selection.unresolved.len().to_string(),
    );
    for (index, header) in selection.unresolved.iter().enumerate() {
        push_pair(out, &format!("unresolved_header.{index}"), header);
    }
}

/// The compile section of the text report: the plan, then what ran.
fn push_compile_text(out: &mut String, compiled: &Option<Result<Compiled, String>>) {
    let Some(result) = compiled else {
        return;
    };
    let compiled = match result {
        Ok(compiled) => compiled,
        Err(reason) => {
            push_pair(out, "compile_error", reason);
            return;
        }
    };
    push_pair(out, "compile_source", &compiled.unit.source.display_slash());
    push_pair(out, "compile_object", &compiled.unit.object.display_slash());
    push_pair(out, "compile_recipe", &compiled.unit.recipe.key);
    for (index, dir) in compiled.unit.include_dirs.iter().enumerate() {
        push_pair(
            out,
            &format!("compile_include.{index}"),
            &dir.display_slash(),
        );
    }
    push_pair(out, "compile_command", &compiled.unit.recipe.command);
    let Some(outcome) = &compiled.outcome else {
        return;
    };
    push_pair(out, "compile_exit", &outcome.exit_code.to_string());
    push_pair(
        out,
        "compile_object_bytes",
        &outcome.object_bytes.to_string(),
    );
    if !outcome.success() && !outcome.stderr.trim().is_empty() {
        out.push_str("# compiler stderr\n");
        out.push_str(outcome.stderr.trim_end());
        out.push('\n');
    }
}

fn compile_json(unit: &CompileUnit) -> serde_json::Value {
    json!({
        "source": unit.source.display_slash(),
        "object": unit.object.display_slash(),
        "recipe": unit.recipe.key,
        "includes": unit
            .include_dirs
            .iter()
            .map(NormalizedPath::display_slash)
            .collect::<Vec<String>>(),
        "command": unit.recipe.command,
        "argv": unit.recipe.argv,
        "tools": unit
            .recipe
            .tools
            .iter()
            .map(|tool| tool.label())
            .collect::<Vec<String>>(),
    })
}

fn outcome_json(outcome: &CompileOutcome) -> serde_json::Value {
    json!({
        "label": outcome.label,
        "exit_code": outcome.exit_code,
        "object_bytes": outcome.object_bytes,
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

fn push_sorted(out: &mut String, prefix: &str, props: &std::collections::HashMap<String, String>) {
    let mut entries: Vec<(&String, &String)> = props.iter().collect();
    entries.sort_by(|left, right| left.0.cmp(right.0));
    for (key, value) in entries {
        push_pair(out, &format!("{prefix}{key}"), value);
    }
}

/// The same resolution as one JSON document. `board_properties` is what the
/// native orchestrators consume; `platform_properties` keeps `{…}` references
/// unexpanded, because recipe evaluation is a separate decision.
fn render_json(
    resolved: &ResolvedFqbn,
    data_dir: &NormalizedPath,
    recipe_key: Option<&str>,
    props: &std::collections::HashMap<String, String>,
    compiled: &Option<Result<Compiled, String>>,
    libraries: &Option<std::result::Result<LibrarySelection, String>>,
) -> String {
    let (orchestrator, orchestrator_error) = match orchestrator_name(resolved) {
        Ok(name) => (Some(name), None),
        Err(reason) => (None, Some(reason)),
    };
    let (toolchain, toolchain_error) = match toolchain_of(resolved, data_dir) {
        Ok(found) => (toolchain_json(&found), None),
        Err(reason) => (serde_json::Value::Null, Some(reason)),
    };
    let (recipe, recipe_error) = match recipe_of(resolved, data_dir, recipe_key, props) {
        Some(Ok(expanded)) => (recipe_json(&expanded), None),
        Some(Err(reason)) => (serde_json::Value::Null, Some(reason)),
        None => (serde_json::Value::Null, None),
    };
    let (compile, compile_error, compile_result) = match compiled {
        Some(Ok(compiled)) => (
            compile_json(&compiled.unit),
            None,
            compiled.outcome.as_ref().map(outcome_json),
        ),
        Some(Err(reason)) => (serde_json::Value::Null, Some(reason.clone()), None),
        None => (serde_json::Value::Null, None, None),
    };
    let (library_selection, library_error) = match libraries {
        Some(Ok(selection)) => {
            let entries: Vec<serde_json::Value> = selection
                .libraries
                .iter()
                .map(|library| {
                    json!({
                        "name": library.name,
                        "root": library.root.display_slash(),
                        "include_dirs": library
                            .include_dirs
                            .iter()
                            .map(NormalizedPath::display_slash)
                            .collect::<Vec<String>>(),
                        "sources": library
                            .sources
                            .iter()
                            .map(NormalizedPath::display_slash)
                            .collect::<Vec<String>>(),
                    })
                })
                .collect();
            (
                json!({
                    "libraries": entries,
                    "unresolved_headers": selection.unresolved,
                }),
                None,
            )
        }
        Some(Err(reason)) => (serde_json::Value::Null, Some(reason.clone())),
        None => (serde_json::Value::Null, None),
    };
    let document = json!({
        "fqbn": resolved.fqbn.canonical(),
        "package": resolved.package.root().display_slash(),
        "vendor": resolved.package.vendor(),
        "architecture": resolved.package.architecture(),
        "board_id": resolved.fqbn.board,
        "package_version": resolved.package.version(),
        "orchestrator": orchestrator,
        "orchestrator_error": orchestrator_error,
        "toolchain": toolchain,
        "toolchain_error": toolchain_error,
        "recipe": recipe,
        "recipe_error": recipe_error,
        "compile": compile,
        "compile_error": compile_error,
        "compile_result": compile_result,
        "libraries": library_selection,
        "library_error": library_error,
        "board_properties": resolved.board_props,
        "platform_properties": resolved.platform_props,
    });
    let mut text = serde_json::to_string_pretty(&document).unwrap_or_default();
    text.push('\n');
    text
}

/// The Arduino data directory.
///
/// An explicit `--arduino-data-dir` or `ARDUINO_DIRECTORIES_DATA` is
/// **authoritative**, even when the path does not exist: the diagnostic has to
/// name what the caller asked for, not silently resolve some other install.
/// Only without either do the conventional locations apply, first one that
/// exists winning; when none exists the first is returned so the error names
/// where fbuild looked.
pub(crate) fn arduino_data_dir(explicit: Option<&str>) -> Result<NormalizedPath, String> {
    let requested = explicit
        .filter(|dir| !dir.is_empty())
        .map(str::to_string)
        .or_else(|| non_empty(std::env::var("ARDUINO_DIRECTORIES_DATA")));
    if let Some(requested) = requested {
        return Ok(NormalizedPath::from(requested));
    }

    let conventional = conventional_data_dirs(
        non_empty(std::env::var("LOCALAPPDATA")),
        non_empty(std::env::var("HOME")),
        non_empty(std::env::var("USERPROFILE")),
    );
    if let Some(found) = conventional.iter().find(|path| path.as_path().is_dir()) {
        return Ok(found.clone());
    }
    conventional.into_iter().next().ok_or_else(|| {
        "cannot determine the Arduino data directory (no HOME/USERPROFILE); \
         pass --arduino-data-dir"
            .to_string()
    })
}

fn non_empty(value: Result<String, std::env::VarError>) -> Option<String> {
    value.ok().filter(|text| !text.is_empty())
}

/// The conventional install locations in priority order — `Windows`
/// `LOCALAPPDATA\Arduino15` before the POSIX `~/.arduino15`; a host without one
/// simply skips it. Kept pure so the order is testable without mutating the
/// process environment.
fn conventional_data_dirs(
    localappdata: Option<String>,
    home: Option<String>,
    userprofile: Option<String>,
) -> Vec<NormalizedPath> {
    let mut candidates: Vec<NormalizedPath> = Vec::new();
    if let Some(base) = &localappdata {
        candidates.push(NormalizedPath::from(base.as_str()).join("Arduino15"));
    }
    for base in [&home, &userprofile].into_iter().flatten() {
        candidates.push(NormalizedPath::from(base.as_str()).join(".arduino15"));
    }
    candidates
}

#[cfg(test)]
#[path = "fqbn_cmd_library_tests.rs"]
mod library_tests;
#[cfg(test)]
#[path = "fqbn_cmd_tests.rs"]
mod tests;
