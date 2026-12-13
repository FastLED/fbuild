//! `${sysenv.<VAR>}` reference discovery for caller-env forwarding.
//!
//! The daemon does not inherit the CLI caller's shell environment, so a
//! `platformio.ini` that interpolates `${sysenv.MY_VER}` only resolves when the
//! caller forwards that exact variable over HTTP. Forwarding the caller's whole
//! environment would leak unrelated secrets into every daemon request, so the
//! CLI forwards exactly the names the project references (FastLED/fbuild#2389).
//!
//! The discovery is deliberately static: it reads the INI text (and any
//! `[platformio] extra_configs` file merged over it) and never evaluates
//! interpolation, so it also sees references inside keys that would only be
//! expanded on a later pass.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use super::extra_configs::merge_extra_configs;
use super::parser::parse_ini;

/// Prefix that marks a `${sysenv.<VAR>}` reference.
const SYSENV_PREFIX: &str = "${sysenv.";

/// Collect the unique `${sysenv.<VAR>}` names referenced by raw INI text.
///
/// Names are returned sorted; duplicates and malformed references (no closing
/// `}`) are ignored. Only identifier characters `[A-Za-z0-9_]` are accepted, so
/// `${sysenv.A-B}` yields `A`.
pub fn referenced_sysenv_vars_in_text(text: &str) -> Vec<String> {
    let mut names = BTreeSet::new();
    let mut rest = text;
    while let Some(start) = rest.find(SYSENV_PREFIX) {
        let after = &rest[start + SYSENV_PREFIX.len()..];
        let name: String = after
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
            .collect();
        if name.is_empty() {
            // `${sysenv.}` or `${sysenv.<non-ident>`: nothing to forward.
            rest = after;
            continue;
        }
        let remainder = &after[name.len()..];
        if remainder.starts_with('}') {
            names.insert(name);
        }
        rest = remainder;
    }
    names.into_iter().collect()
}

/// Collect the unique `${sysenv.<VAR>}` names referenced by `path`, including
/// every file it merges through `[platformio] extra_configs`.
pub fn referenced_sysenv_vars_in_ini(path: &Path) -> fbuild_core::Result<Vec<String>> {
    let content = std::fs::read_to_string(path).map_err(|error| {
        fbuild_core::FbuildError::ConfigError(format!("failed to read {}: {error}", path.display()))
    })?;
    let mut sections = parse_ini(&content)?;
    merge_extra_configs(path, &mut sections)?;

    let mut names = BTreeSet::new();
    for (section, options) in &sections {
        names.extend(referenced_sysenv_vars_in_text(section));
        for (key, value) in options {
            names.extend(referenced_sysenv_vars_in_text(key));
            names.extend(referenced_sysenv_vars_in_text(value));
        }
    }
    Ok(names.into_iter().collect())
}

/// Return the `names` that `caller_env` defines as non-empty values.
///
/// This is the forwarding gate: anything not named by the project is dropped,
/// so a caller's other environment variables (tokens, credentials) never reach
/// the daemon.
pub fn forward_referenced_sysenv_vars(
    names: &[String],
    caller_env: &BTreeMap<String, String>,
) -> BTreeMap<String, String> {
    names
        .iter()
        .filter_map(|name| match caller_env.get(name) {
            Some(value) if !value.is_empty() => Some((name.clone(), value.clone())),
            _ => None,
        })
        .collect()
}
