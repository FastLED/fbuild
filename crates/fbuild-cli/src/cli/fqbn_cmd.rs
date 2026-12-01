//! `fbuild fqbn` — resolve an Arduino FQBN against installed packages.
//!
//! FastLED/fbuild#1298 delivered the resolver (`fbuild_build::fqbn`); this is
//! its CLI surface, so the resolution is reachable without writing Rust, and
//! so the resolver has a production caller instead of only tests. It prints
//! the normalized board properties plus `platform.txt` verbatim — exactly the
//! input the FQBN → orchestrator mapping (follow-up 2) has to consume.
//!
//! Nothing is downloaded: the command consumes packages an Arduino tool has
//! already installed at
//! `<data_dir>/packages/<vendor>/hardware/<architecture>/<version>/`, which is
//! the layout `arduino-cli` and the Arduino IDE produce.
//!
//! Output is deterministic (`key=value`, sorted), so it pipes:
//!
//! ```text
//! fbuild fqbn arduino:avr:uno | grep '^board.build.mcu='
//! ```

use fbuild_build::fqbn::{Fqbn, ResolvedFqbn, resolve as resolve_fqbn};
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
}

/// Entry point. Returns a process exit code: 0 resolved, 1 not.
pub fn run(query: &FqbnQuery<'_>) -> i32 {
    match resolve_and_render(query) {
        Ok(text) => {
            print!("{text}");
            0
        }
        Err(message) => {
            eprintln!("fqbn: {message}");
            1
        }
    }
}

/// Resolve and format in one step: no printing, no exiting, so it is testable.
pub fn resolve_and_render(query: &FqbnQuery<'_>) -> Result<String, String> {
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
    Ok(if query.json {
        render_json(&resolved)
    } else {
        render_text(&resolved)
    })
}

/// The resolution as `key=value` lines: identity first, then the two property
/// maps under `board.` / `platform.`, each sorted by key.
fn render_text(resolved: &ResolvedFqbn) -> String {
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
    out.push_str("# board properties (boards.txt, with the FQBN's menus applied)\n");
    push_sorted(&mut out, "board.", &resolved.board_props);
    out.push_str("# platform properties (platform.txt, verbatim)\n");
    push_sorted(&mut out, "platform.", &resolved.platform_props);
    out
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
fn render_json(resolved: &ResolvedFqbn) -> String {
    let document = json!({
        "fqbn": resolved.fqbn.canonical(),
        "package": resolved.package.root().display_slash(),
        "vendor": resolved.package.vendor(),
        "architecture": resolved.package.architecture(),
        "board_id": resolved.fqbn.board,
        "package_version": resolved.package.version(),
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
fn arduino_data_dir(explicit: Option<&str>) -> Result<NormalizedPath, String> {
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
#[path = "fqbn_cmd_tests.rs"]
mod tests;
