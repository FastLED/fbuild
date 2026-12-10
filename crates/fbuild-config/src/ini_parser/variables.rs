//! `${section.key}` and `${sysenv.<VAR>}` variable reference resolution.

use std::collections::{BTreeMap, HashMap, HashSet};

use super::values::parse_list_values;

/// Source of environment variables for `${sysenv.<VAR>}` interpolation.
pub(super) enum SysEnvLookup<'a> {
    /// Check `PioEnvOverrides` first, then fall back to `std::env::var`.
    OverridesOrProcess(&'a BTreeMap<String, String>),
    /// Check `PioEnvOverrides` first, then an explicit env map (never reads `std::env::var`).
    OverridesOrMap(&'a BTreeMap<String, String>, &'a HashMap<String, String>),
}

impl SysEnvLookup<'_> {
    fn get(&self, var_name: &str) -> Option<String> {
        if var_name.is_empty() {
            return None;
        }
        match self {
            Self::OverridesOrProcess(overrides) => overrides
                .get(var_name)
                .cloned()
                .or_else(|| std::env::var(var_name).ok()),
            Self::OverridesOrMap(overrides, map) => overrides
                .get(var_name)
                .or_else(|| map.get(var_name))
                .cloned(),
        }
    }
}

/// Resolve a variable reference like `"sysenv.VAR"`, `"section.key"`, or `"env:name.key"`.
pub(super) fn resolve_variable(
    sections: &HashMap<String, HashMap<String, String>>,
    current_config: &HashMap<String, String>,
    reference: &str,
    sysenv: &SysEnvLookup<'_>,
) -> String {
    // PlatformIO's reserved `${sysenv.<VAR>}` prefix resolves from the environment
    // (or empty string when unset) before consulting INI sections.
    if let Some(var_name) = reference.strip_prefix("sysenv.") {
        return sysenv.get(var_name).unwrap_or_default();
    }

    // Try "section.key" format
    if let Some(dot_pos) = reference.find('.') {
        let section_ref = &reference[..dot_pos];
        let key = &reference[dot_pos + 1..];

        // Try env:name format
        let section_name = if section_ref.starts_with("env:") {
            section_ref.to_string()
        } else {
            // Could be env:name or just a section name
            let as_env = format!("env:{}", section_ref);
            if sections.contains_key(&as_env) {
                as_env
            } else {
                section_ref.to_string()
            }
        };

        // Look up the key, following the `extends` chain if needed
        if let Some(val) = resolve_section_key(sections, &section_name, key, &mut HashSet::new()) {
            return val;
        }
    }

    // Try as a key in the current config
    if let Some(val) = current_config.get(reference) {
        return val.clone();
    }

    // Unresolved — return as-is
    format!("${{{}}}", reference)
}

/// Look up a key in a section, following `extends` chains.
fn resolve_section_key(
    sections: &HashMap<String, HashMap<String, String>>,
    section_name: &str,
    key: &str,
    visiting: &mut HashSet<String>,
) -> Option<String> {
    if !visiting.insert(section_name.to_string()) {
        return None; // circular extends
    }

    let result = (|| {
        let section = sections.get(section_name)?;

        // Direct lookup
        if let Some(val) = section.get(key) {
            return Some(val.clone());
        }

        // Follow extends chain (later parents override earlier ones)
        if let Some(extends) = section.get("extends") {
            for parent_ref in parse_list_values(extends).into_iter().rev() {
                let stripped = parent_ref.strip_prefix("env:").unwrap_or(&parent_ref);
                let as_env = format!("env:{}", stripped);
                let parent_name = if sections.contains_key(&as_env) {
                    as_env
                } else {
                    stripped.to_string()
                };

                if let Some(val) = resolve_section_key(sections, &parent_name, key, visiting) {
                    return Some(val);
                }
            }
        }

        // `[env:*]` sections inherit defaults from the base `[env]` section
        if section_name.starts_with("env:") {
            if let Some(val) = sections.get("env").and_then(|env| env.get(key)) {
                return Some(val.clone());
            }
        }

        None
    })();

    visiting.remove(section_name);
    result
}
