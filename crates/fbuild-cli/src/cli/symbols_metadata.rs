//! Tool-metadata resolution for `fbuild symbols` / `fbuild bloat`.
//!
//! Split out of `symbols_cmd.rs` (the LOC gate caps a `.rs` at 1000 lines):
//! everything here turns a `build_info*.json` beside the ELF into the one
//! environment's toolchain paths. `symbols_cmd.rs` keeps the CLI surface.

use std::collections::BTreeMap;
use std::path::Path;

use fbuild_core::path::NormalizedPath;
use fbuild_core::{FbuildError, Result};
use serde::Deserialize;

use super::symbols_verbosity::Verbosity;

/// Project only the tool metadata: PlatformIO aliases do not carry all native
/// BuildInfo fields, and requiring compiler/build flags silently lost graphs.
#[derive(Default, Deserialize)]
pub(super) struct SymbolToolMetadata {
    #[serde(default)]
    pub(super) prog_path: String,
    #[serde(default)]
    pub(super) nm_path: String,
    #[serde(default)]
    pub(super) cppfilt_path: String,
    #[serde(default)]
    pub(super) objdump_path: String,
    #[serde(default)]
    pub(super) aliases: BTreeMap<String, String>,
}

impl SymbolToolMetadata {
    pub(super) fn tool(&self, alias: &str, direct: &str) -> Option<NormalizedPath> {
        let value = if direct.is_empty() {
            self.aliases.get(alias).map(String::as_str)?
        } else {
            direct
        };
        (!value.is_empty()).then(|| NormalizedPath::new(value))
    }
}

pub(super) fn elf_environment(elf: &Path) -> Option<&str> {
    // Build profiles may add `release` / `quick` beneath the environment
    // directory. A profile name sitting directly under `build/` is therefore
    // NOT an environment — reading it as one both names the wrong thing and
    // makes a sole-environment `build_info.json` look ambiguous
    // (FastLED/fbuild#2660).
    elf.parent()?.ancestors().find_map(|directory| {
        let name = directory.file_name()?.to_str()?;
        (directory.parent()?.file_name()? == "build" && !is_build_profile_name(name))
            .then_some(name)
    })
}

/// True when `name` is a build-profile directory (`release`, `quick`), not an
/// environment name.
pub(super) fn is_build_profile_name(name: &str) -> bool {
    fbuild_core::BuildProfile::ALL
        .iter()
        .any(|profile| profile.as_dir_name() == name)
}

pub(super) fn metadata_error(path: &Path, reason: impl std::fmt::Display) -> FbuildError {
    FbuildError::BuildFailed(format!(
        "symbols: invalid tool metadata {}: {reason}",
        path.display()
    ))
}

pub(super) async fn read_tool_metadata(
    path: &Path,
    elf: &Path,
    environment: Option<&str>,
    verbosity: Verbosity,
) -> Result<SymbolToolMetadata> {
    let bytes = fbuild_core::fs::read(path)
        .await
        .map_err(|e| metadata_error(path, e))?;
    let mut envs: BTreeMap<String, SymbolToolMetadata> =
        serde_json::from_slice(&bytes).map_err(|e| metadata_error(path, e))?;
    if envs.is_empty() {
        return Err(metadata_error(path, "no environments"));
    }
    if let Some(wanted) = environment {
        if !envs.contains_key(wanted) {
            return Err(metadata_error(
                path,
                format!(
                    "--environment {wanted} is not one of them; {}",
                    environment_summary(path, &envs)
                ),
            ));
        }
        return envs
            .remove(wanted)
            .ok_or_else(|| metadata_error(path, "selected environment is missing"));
    }
    let mut matches = Vec::new();
    let canonical_elf = fbuild_core::path::canonicalize_existing(elf).await.ok();
    for (name, info) in &envs {
        if info.prog_path.is_empty() {
            continue;
        }
        // A flashable image (`firmware.hex`, `.bin`) stands for the ELF it
        // was made from, which the linker leaves beside it (#2614).
        let image = Path::new(&info.prog_path);
        let linked_elf = image.with_extension("elf");
        let mut names_elf = false;
        for program in [image, linked_elf.as_path()] {
            let candidate = if program.is_absolute() {
                program.to_path_buf()
            } else {
                path.parent().unwrap_or(Path::new(".")).join(program)
            };
            let same_lexical_path = fbuild_core::path::NormalizedPath::new(program)
                == fbuild_core::path::NormalizedPath::new(elf);
            let same_existing_path = match &canonical_elf {
                Some(elf_identity) => fbuild_core::path::canonicalize_existing(candidate)
                    .await
                    .ok()
                    .is_some_and(|identity| &identity == elf_identity),
                None => false,
            };
            names_elf |= same_lexical_path || same_existing_path;
        }
        if names_elf {
            matches.push(name.clone());
        }
    }
    let selected = match matches.as_slice() {
        [name] => name.clone(),
        [] => match elf_environment(elf).filter(|name| envs.contains_key(*name)) {
            Some(name) => name.to_string(),
            // The layout carries no environment segment (`--build-info`
            // handing an explicit file, or `build/<profile>/firmware.elf`):
            // a sole environment is unambiguous, so use it and say so.
            None if envs.len() == 1 => {
                let only = envs
                    .keys()
                    .next()
                    .cloned()
                    .ok_or_else(|| metadata_error(path, "no environments"))?;
                verbosity.note(format!(
                    "symbols: {} names no environment for {}; using its only one: {only}",
                    path.display(),
                    elf.display()
                ));
                only
            }
            None => {
                return Err(metadata_error(
                    path,
                    format!(
                        "no environment matches {}; {}; pass --environment <name>, \
                         --build-info <path>, or the ELF under build/<env>/firmware.elf",
                        elf.display(),
                        environment_summary(path, &envs)
                    ),
                ));
            }
        },
        many => {
            return Err(metadata_error(
                path,
                format!(
                    "{} environments match {}; pass --environment <name>; {}",
                    many.len(),
                    elf.display(),
                    environment_summary(path, &envs)
                ),
            ));
        }
    };
    envs.remove(&selected)
        .ok_or_else(|| metadata_error(path, "selected environment is missing"))
}

/// `prog_path` / `nm_path` per environment, so a resolution failure names what
/// the metadata actually offers instead of only the file it came from.
pub(super) fn environment_summary(
    path: &Path,
    envs: &BTreeMap<String, SymbolToolMetadata>,
) -> String {
    let rows = envs
        .iter()
        .map(|(name, info)| {
            if info.prog_path.is_empty() {
                format!("{name} (no prog_path)")
            } else {
                format!("{name} -> {}", info.prog_path)
            }
        })
        .collect::<Vec<_>>()
        .join(", ");
    format!("{} lists: {rows}", path.display())
}

pub(super) fn discover_tool_metadata(elf: &Path) -> Result<Option<NormalizedPath>> {
    let mut cursor = elf.parent();
    while let Some(dir) = cursor {
        if let Some(env) = elf_environment(elf) {
            let matching = dir.join(format!("build_info_{env}.json"));
            if matching.is_file() {
                return Ok(Some(NormalizedPath::new(matching)));
            }
        }
        let generic = dir.join("build_info.json");
        if generic.is_file() {
            return Ok(Some(NormalizedPath::new(generic)));
        }
        let mut candidates = Vec::new();
        if let Ok(entries) = std::fs::read_dir(dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_file()
                    && path
                        .file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|name| {
                            name.starts_with("build_info_") && name.ends_with(".json")
                        })
                {
                    candidates.push(path);
                }
            }
        }
        match candidates.len() {
            0 => {}
            1 => return Ok(candidates.pop().map(NormalizedPath::new)),
            _ => {
                return Err(metadata_error(
                    dir,
                    "ambiguous build_info_<env>.json files; pass --build-info",
                ));
            }
        }
        cursor = dir.parent();
    }
    Ok(None)
}
