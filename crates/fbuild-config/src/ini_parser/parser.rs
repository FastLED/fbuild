//! Raw INI parsing and `[env:*]` inheritance resolution.

use std::collections::HashMap;
use std::collections::HashSet;

use regex::Regex;

use super::values::{parse_list_values, strip_inline_comment};
use super::variables::{SysEnvLookup, resolve_variable};

/// Parse raw INI content into sections.
pub(super) fn parse_ini(
    content: &str,
) -> fbuild_core::Result<HashMap<String, HashMap<String, String>>> {
    let mut sections: HashMap<String, HashMap<String, String>> = HashMap::new();
    let mut current_section: Option<String> = None;
    let mut current_key: Option<String> = None;
    let mut current_value = String::new();

    for line in content.lines() {
        let trimmed = line.trim();

        // Skip empty lines and pure comment lines
        if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with(';') {
            // If we're accumulating a multi-line value and hit a blank line,
            // that ends the multi-line value
            if trimmed.is_empty() && current_key.is_some() {
                if let (Some(ref section), Some(ref key)) = (&current_section, &current_key) {
                    let section_map = sections.entry(section.clone()).or_default();
                    section_map.insert(key.clone(), current_value.trim().to_string());
                    current_key = None;
                    current_value.clear();
                }
            }
            continue;
        }

        // Section header: [section_name] (with optional trailing inline comment)
        if trimmed.starts_with('[') {
            let header = strip_inline_comment(trimmed);
            if let Some(inner) = header.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
                // Flush previous key-value
                if let (Some(ref section), Some(ref key)) = (&current_section, &current_key) {
                    let section_map = sections.entry(section.clone()).or_default();
                    section_map.insert(key.clone(), current_value.trim().to_string());
                    current_key = None;
                    current_value.clear();
                }

                current_section = Some(inner.trim().to_string());
                continue;
            }
        }

        // Continuation line (starts with whitespace) — append to current value
        if (line.starts_with(' ') || line.starts_with('\t')) && current_key.is_some() {
            let val = strip_inline_comment(trimmed);
            if !current_value.is_empty() {
                current_value.push('\n');
            }
            current_value.push_str(&val);
            continue;
        }

        // Key = value line
        if let Some(eq_pos) = trimmed.find('=') {
            // Flush previous key-value
            if let (Some(ref section), Some(ref key)) = (&current_section, &current_key) {
                let section_map = sections.entry(section.clone()).or_default();
                section_map.insert(key.clone(), current_value.trim().to_string());
            }

            let key = trimmed[..eq_pos].trim().to_string();
            let value = strip_inline_comment(trimmed[eq_pos + 1..].trim());

            current_key = Some(key);
            current_value = value;
        }
    }

    // Flush last key-value
    if let (Some(ref section), Some(ref key)) = (&current_section, &current_key) {
        let section_map = sections.entry(section.clone()).or_default();
        section_map.insert(key.clone(), current_value.trim().to_string());
    }

    Ok(sections)
}

/// Resolve all `[env:*]` sections with inheritance.
pub(super) fn resolve_all_envs(
    sections: &HashMap<String, HashMap<String, String>>,
    sysenv: &SysEnvLookup<'_>,
) -> fbuild_core::Result<HashMap<String, HashMap<String, String>>> {
    let mut resolved = HashMap::new();

    // Find all env:* sections
    let env_names: Vec<String> = sections
        .keys()
        .filter_map(|k| k.strip_prefix("env:").map(|s| s.to_string()))
        .collect();

    for env_name in &env_names {
        let config = resolve_env(sections, env_name, &mut HashSet::new())?;
        // Apply variable substitution
        let substituted = substitute_vars(sections, &config, sysenv);
        resolved.insert(env_name.clone(), substituted);
    }

    Ok(resolved)
}

/// Merge all parent sections listed in an `extends` value into `config`
/// in declaration order (later parents override earlier ones).
fn apply_extends(
    sections: &HashMap<String, HashMap<String, String>>,
    extends: &str,
    visiting: &mut HashSet<String>,
    config: &mut HashMap<String, String>,
) -> fbuild_core::Result<()> {
    for parent_ref in parse_list_values(extends) {
        // `extends` can reference `env:name` or bare `name`.
        let parent_name = parent_ref.strip_prefix("env:").unwrap_or(&parent_ref);

        let parent_config = if sections.contains_key(&format!("env:{}", parent_name)) {
            resolve_env(sections, parent_name, visiting)?
        } else if sections.contains_key(parent_name) {
            resolve_section(sections, parent_name, visiting)?
        } else {
            continue;
        };

        for (k, v) in parent_config {
            config.insert(k, v);
        }
    }

    Ok(())
}

/// Resolve a single environment's config, following `extends` chains.
pub(super) fn resolve_env(
    sections: &HashMap<String, HashMap<String, String>>,
    env_name: &str,
    visiting: &mut HashSet<String>,
) -> fbuild_core::Result<HashMap<String, String>> {
    let visit_key = format!("env:{}", env_name);
    if !visiting.insert(visit_key.clone()) {
        return Err(fbuild_core::FbuildError::ConfigError(format!(
            "circular extends dependency for env:{}",
            env_name
        )));
    }

    let result = (|| {
        let section = sections.get(&visit_key).ok_or_else(|| {
            fbuild_core::FbuildError::ConfigError(format!(
                "environment '{}' not found in config",
                env_name
            ))
        })?;

        // Start with base [env] section if it exists
        let mut config: HashMap<String, String> = sections.get("env").cloned().unwrap_or_default();

        // Apply extends (parent values, then child overrides)
        if let Some(extends) = section.get("extends") {
            apply_extends(sections, extends, visiting, &mut config)?;
        }

        // Apply this environment's values (override parents)
        for (k, v) in section {
            if k != "extends" {
                config.insert(k.clone(), v.clone());
            }
        }

        Ok(config)
    })();

    visiting.remove(&visit_key);
    result
}

/// Resolve a non-env section's config, following `extends` chains.
pub(super) fn resolve_section(
    sections: &HashMap<String, HashMap<String, String>>,
    section_name: &str,
    visiting: &mut HashSet<String>,
) -> fbuild_core::Result<HashMap<String, String>> {
    let visit_key = format!("section:{}", section_name);
    if !visiting.insert(visit_key.clone()) {
        return Err(fbuild_core::FbuildError::ConfigError(format!(
            "circular extends dependency for section '{}'",
            section_name
        )));
    }

    let result = (|| {
        let section = sections.get(section_name).cloned().unwrap_or_default();
        let mut config = HashMap::new();

        // Follow extends chain
        if let Some(extends) = section.get("extends") {
            apply_extends(sections, extends, visiting, &mut config)?;
        }

        // Apply this section's own values (override parents)
        for (k, v) in &section {
            if k != "extends" {
                config.insert(k.clone(), v.clone());
            }
        }

        Ok(config)
    })();

    visiting.remove(&visit_key);
    result
}

/// Apply `${section.key}` and `${sysenv.<VAR>}` variable substitution.
pub(super) fn substitute_vars(
    sections: &HashMap<String, HashMap<String, String>>,
    config: &HashMap<String, String>,
    sysenv: &SysEnvLookup<'_>,
) -> HashMap<String, String> {
    let re = Regex::new(r"\$\{([^}]+)\}")
        .expect("fbuild-config: ini variable substitution regex is a valid pattern");
    let max_depth = 10;
    let mut result = config.clone();

    for (_key, value) in result.iter_mut() {
        let mut current = value.clone();
        for _ in 0..max_depth {
            let next = re
                .replace_all(&current, |caps: &regex::Captures| {
                    let reference = &caps[1];
                    resolve_variable(sections, config, reference, sysenv)
                })
                .to_string();

            if next == current {
                break;
            }
            current = next;
        }
        *value = current;
    }

    result
}
