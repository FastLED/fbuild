//! Reads the linker map for `analyze_elf` and refuses one that does not
//! describe the ELF (FastLED/fbuild#2679).

use std::collections::BTreeSet;
use std::path::Path;

use fbuild_core::symbol_analysis::{SectionExtent, find_map_mismatch, parse_output_sections};
use fbuild_core::{FbuildError, Result};

/// The text of a map that matches the ELF.
pub(super) struct CheckedMap {
    pub text: String,
    /// Names of the ELF's allocated sections.
    pub allocated: BTreeSet<String>,
}

fn allocated_sections(elf_path: &Path) -> Result<Vec<SectionExtent>> {
    use object::{Object, ObjectSection, SectionFlags};

    let fail = |e: String| {
        FbuildError::BuildFailed(format!(
            "could not read the sections of {}: {e}",
            elf_path.display()
        ))
    };
    let bytes = std::fs::read(elf_path).map_err(|e| fail(e.to_string()))?;
    let file = object::File::parse(&bytes[..]).map_err(|e| fail(e.to_string()))?;
    Ok(file
        .sections()
        .filter(|section| {
            matches!(section.flags(), SectionFlags::Elf { sh_flags }
                if sh_flags & u64::from(object::elf::SHF_ALLOC) != 0)
        })
        .map(|section| SectionExtent {
            name: String::from_utf8_lossy(section.name_bytes().unwrap_or_default()).into_owned(),
            addr: section.address(),
            size: section.size(),
        })
        .collect())
}

/// Read `map_path` and check that it was written by the link that produced
/// `elf_path`. Every allocated, non-empty ELF section must be in the map with
/// the same address and size.
pub(super) fn read_checked_map(map_path: &Path, elf_path: &Path) -> Result<CheckedMap> {
    let hint = "pass --map with the right file, or --no-map to go without archive and object names";
    let fail = |what: String| FbuildError::BuildFailed(format!("{what}; {hint}"));
    let map = map_path.display();
    let bytes = std::fs::read(map_path)
        .map_err(|e| fail(format!("could not read linker map {map}: {e}")))?;
    // Paths in a map need not be UTF-8.
    let text = String::from_utf8_lossy(&bytes).into_owned();
    let in_map = parse_output_sections(&text)
        .map_err(|e| fail(format!("cannot use linker map {map}: {e}")))?;
    let in_elf = allocated_sections(elf_path)?;
    if let Some(mismatch) = find_map_mismatch(&in_map, &in_elf) {
        return Err(fail(format!(
            "linker map {map} does not describe {}: {mismatch}",
            elf_path.display()
        )));
    }
    Ok(CheckedMap {
        text,
        allocated: in_elf.into_iter().map(|section| section.name).collect(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn elf_with_text(path: &Path, size: usize) {
        use object::write::Object;
        use object::{Architecture, BinaryFormat, Endianness, SectionKind};
        let mut obj = Object::new(BinaryFormat::Elf, Architecture::Arm, Endianness::Little);
        let text = obj.add_section(Vec::new(), b".text".to_vec(), SectionKind::Text);
        obj.append_section_data(text, &vec![0u8; size], 4);
        let debug = obj.add_section(Vec::new(), b".debug_info".to_vec(), SectionKind::Debug);
        obj.append_section_data(debug, &[0u8; 8], 1);
        std::fs::write(path, obj.write().unwrap()).unwrap();
    }

    const MAP: &[u8] =
        b"Linker script and memory map\n\n.text  0x0  0x40\n .text 0x0 0x40 \xff.o\n";

    #[test]
    fn a_matching_map_is_accepted_and_non_utf8_paths_do_not_matter() {
        let dir = tempfile::tempdir().unwrap();
        let (elf, map) = (dir.path().join("fw.elf"), dir.path().join("fw.map"));
        elf_with_text(&elf, 0x40);
        std::fs::write(&map, MAP).unwrap();
        let checked = read_checked_map(&map, &elf).unwrap();
        assert!(checked.text.contains(".text"));
        // Debug sections are not in the target's memory and are not compared.
        assert_eq!(checked.allocated, [".text".to_string()].into());
    }

    #[test]
    fn a_foreign_empty_or_missing_map_is_an_error_that_names_the_way_out() {
        let dir = tempfile::tempdir().unwrap();
        let (elf, map) = (dir.path().join("fw.elf"), dir.path().join("fw.map"));
        elf_with_text(&elf, 0x44);
        for (content, expected) in [
            (Some(MAP), "does not describe"),
            (Some(&b""[..]), "the file is empty"),
            (None, "could not read linker map"),
        ] {
            let _ = std::fs::remove_file(&map);
            if let Some(content) = content {
                std::fs::write(&map, content).unwrap();
            }
            let error = read_checked_map(&map, &elf).err().unwrap().to_string();
            assert!(error.contains(expected), "{error}");
            assert!(error.contains("--no-map"), "{error}");
        }
    }
}
