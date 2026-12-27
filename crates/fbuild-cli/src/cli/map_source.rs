//! `--map` / `--no-map`, shared by `fbuild symbols` and `fbuild bloat`.

use std::path::Path;

use fbuild_build::symbol_analyzer::default_map_path;
use fbuild_core::path::NormalizedPath;

use crate::output;

#[derive(Debug, Clone, Default, clap::Args)]
pub struct MapSource {
    /// Path to the linker map (auto-detected beside the ELF if omitted). A map
    /// that does not describe the ELF is an error.
    #[arg(long)]
    map: Option<String>,
    /// Do not use a linker map: archive and object names stay empty.
    #[arg(long, conflicts_with = "map")]
    no_map: bool,
}

impl MapSource {
    /// The map to analyze `elf_path` with. Says so when none is found, because
    /// the report then has no archive or object names (FastLED/fbuild#2679).
    pub fn resolve(&self, elf_path: &Path) -> Option<NormalizedPath> {
        if self.no_map {
            return None;
        }
        let found = self
            .map
            .as_ref()
            .map(NormalizedPath::from)
            .or_else(|| default_map_path(elf_path).map(NormalizedPath::from));
        if found.is_none() {
            output::visible_warning(format!(
                "no linker map beside {}: archive and object names are unavailable; pass --map",
                elf_path.display()
            ));
        }
        found
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_map_ignores_a_map_beside_the_elf() {
        let dir = tempfile::tempdir().unwrap();
        let elf = dir.path().join("fw.elf");
        let beside = dir.path().join("firmware.map");
        std::fs::write(&beside, "").unwrap();
        let source = |map: Option<&str>, no_map| MapSource {
            map: map.map(str::to_string),
            no_map,
        };
        assert_eq!(source(None, false).resolve(&elf), Some(beside.into()));
        assert_eq!(
            source(Some("other.map"), false).resolve(&elf),
            Some("other.map".into())
        );
        assert_eq!(source(None, true).resolve(&elf), None);
    }
}
