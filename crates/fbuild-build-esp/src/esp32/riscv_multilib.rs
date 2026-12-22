//! Keep an ESP32 RISC-V link on the chip's own multilib.
//!
//! GCC picks the libraries to link from the `-march`/`-mabi` pair on the link
//! line, *not* from how the objects were compiled. When that pair names no
//! multilib the toolchain ships, GCC silently falls back to the default one.
//! For ESP32-C3/C6/C5/H2/C61 that default is built with the F/D extensions
//! those chips do not have, so the first `sinf`/`cosf` call from newlib traps
//! with an illegal instruction (FastLED/fbuild#2264).
//!
//! Two real mismatches are why this exists:
//!
//! * `riscv32-esp-elf` 15.x renamed the C6 multilib to
//!   `rv32imac_zicsr_zifencei_zaamo_zalrsc` (GCC 15 wants `zaamo`/`zalrsc`
//!   spelled out). A framework whose `flags/ld_flags` still carries the 14.x
//!   spelling `rv32imac_zicsr_zifencei` now links the default F/D libraries.
//! * The `esp32c6.json` linker-flag fallback (used when a framework ships no
//!   `flags/ld_flags`) carries no `-mabi` at all.
//!
//! The correction is derived from the toolchain itself — `-print-multi-lib`
//! lists the multilibs that exist and the `-march`/`-mabi` each one needs — so
//! it stays correct when the toolchain is bumped again.

use std::time::Duration;

use fbuild_core::path::NormalizedPath;
use fbuild_core::subprocess::run_command_blocking;

/// A multilib entry from `gcc -print-multi-lib`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Multilib {
    /// `-march` the entry requires, if it declares one.
    pub march: Option<String>,
    /// `-mabi` the entry requires, if it declares one.
    pub abi: Option<String>,
    /// Whether the entry requires `-fno-rtti`.
    pub no_rtti: bool,
}

/// Parse `gcc -print-multi-lib` output (`<dir>;@flag@flag` per line).
pub fn parse_multi_lib(output: &str) -> Vec<Multilib> {
    let mut entries = Vec::new();
    for line in output.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Some((_dir, flags)) = line.split_once(';') else {
            continue;
        };
        let mut march = None;
        let mut abi = None;
        let mut no_rtti = false;
        for flag in flags.split('@') {
            if let Some(value) = flag.strip_prefix("march=") {
                march = Some(value.to_string());
            } else if let Some(value) = flag.strip_prefix("mabi=") {
                abi = Some(value.to_string());
            } else if flag == "fno-rtti" {
                no_rtti = true;
            }
        }
        entries.push(Multilib {
            march,
            abi,
            no_rtti,
        });
    }
    entries
}

/// The `-march` value on a link line (the last one wins in GCC).
pub fn link_march(flags: &[String]) -> Option<&str> {
    flags
        .iter()
        .filter_map(|flag| flag.strip_prefix("-march="))
        .next_back()
}

fn link_abi(flags: &[String]) -> Option<&str> {
    flags
        .iter()
        .filter_map(|flag| flag.strip_prefix("-mabi="))
        .next_back()
}

fn wants_no_rtti(flags: &[String]) -> bool {
    flags.iter().any(|flag| flag == "-fno-rtti")
}

/// The ISA extension set of an `-march` value.
fn extensions(march: &str) -> Vec<&str> {
    let mut parts = march.split('_');
    let mut set: Vec<&str> = Vec::new();
    if let Some(base) = parts.next() {
        // `rv32imac` / `rv32i` / `rv64gc`: the base letter plus single-letter
        // extensions packed into the first token.
        if let Some(rest) = base
            .strip_prefix("rv32")
            .or_else(|| base.strip_prefix("rv64"))
        {
            for (index, character) in rest.char_indices() {
                let end = index + character.len_utf8();
                set.push(&rest[index..end]);
            }
        } else {
            set.push(base);
        }
    }
    set.extend(parts);
    set
}

fn is_hard_float(extension: &str) -> bool {
    extension == "f" || extension == "d"
}

/// Pick the multilib matching `requested` without an FPU extension the chip
/// does not have. Among supersets the fewest extra extensions wins, so
/// `rv32imac_zicsr_zifencei_zaamo_zalrsc` beats the `_zcb_zcmp_zcmt` variant.
pub fn soft_float_multilib<'a>(
    requested: &str,
    no_rtti: bool,
    entries: &'a [Multilib],
) -> Option<&'a Multilib> {
    let wanted = extensions(requested);
    let mut best: Option<(&Multilib, usize)> = None;
    for entry in entries {
        let Some(march) = entry.march.as_deref() else {
            continue;
        };
        if entry.no_rtti != no_rtti {
            continue;
        }
        let candidate = extensions(march);
        if !wanted.iter().all(|extension| candidate.contains(extension)) {
            continue;
        }
        if candidate
            .iter()
            .any(|extension| is_hard_float(extension) && !wanted.contains(extension))
        {
            continue;
        }
        let extra = candidate
            .iter()
            .filter(|extension| !wanted.contains(extension))
            .count();
        if best.is_none_or(|(_, fewest)| extra < fewest) {
            best = Some((entry, extra));
        }
    }
    best.map(|(entry, _)| entry)
}

/// Rewrite a link flag list so GCC selects a real soft-float multilib.
///
/// `multi_dir` is what `gcc -print-multi-directory` printed for the flags as
/// given. A value with no `/` (`.`, `no-rtti`, ...) is the default multilib —
/// on this toolchain the F/D build — so the pair is replaced with one that
/// names an actual multilib. Anything already selecting a subdirectory, and any
/// link line without a RISC-V `-march`, is returned unchanged.
pub fn corrected_link_flags(flags: &[String], multi_dir: &str, multi_lib: &str) -> Vec<String> {
    if multi_dir.contains('/') {
        return flags.to_vec();
    }
    let Some(requested) = link_march(flags).map(str::to_string) else {
        return flags.to_vec();
    };
    let entries = parse_multi_lib(multi_lib);
    let Some(target) = soft_float_multilib(&requested, wants_no_rtti(flags), &entries) else {
        return flags.to_vec();
    };
    let Some(target_march) = target.march.clone() else {
        return flags.to_vec();
    };
    if target_march == requested && link_abi(flags) == target.abi.as_deref() {
        return flags.to_vec();
    }
    let mut corrected = Vec::with_capacity(flags.len() + 1);
    for flag in flags {
        if flag.starts_with("-march=") {
            corrected.push(format!("-march={target_march}"));
        } else if flag.starts_with("-mabi=") {
            continue;
        } else {
            corrected.push(flag.clone());
        }
    }
    if let Some(abi) = &target.abi {
        corrected.push(format!("-mabi={abi}"));
    }
    corrected
}

fn probe(gcc_path: &NormalizedPath, flags: &[String], extra: &str) -> Option<String> {
    let mut owned = vec![gcc_path.to_string_lossy().to_string()];
    owned.extend(flags.iter().cloned());
    owned.push(extra.to_string());
    let refs: Vec<&str> = owned.iter().map(String::as_str).collect();
    let output = run_command_blocking(&refs, None, None, Some(Duration::from_secs(30))).ok()?;
    output.success().then(|| output.stdout.clone())
}

/// Ask the toolchain which multilib the given link flags select, and correct
/// them when it is the default one. Fail-open: any probe error leaves the flags
/// untouched, so this can never break a build that worked before.
pub fn ensure_chip_multilib(gcc_path: &NormalizedPath, flags: Vec<String>) -> Vec<String> {
    if !flags.iter().any(|flag| flag.starts_with("-march=rv32")) {
        return flags;
    }
    let Some(multi_dir) = probe(gcc_path, &flags, "-print-multi-directory") else {
        return flags;
    };
    let multi_dir = multi_dir.trim().to_string();
    if multi_dir.contains('/') {
        return flags;
    }
    let Some(multi_lib) = probe(gcc_path, &flags, "-print-multi-lib") else {
        return flags;
    };
    let corrected = corrected_link_flags(&flags, &multi_dir, &multi_lib);
    if corrected != flags {
        tracing::info!(
            "link multilib: {:?} selects the default multilib; using the chip's own instead",
            link_march(&flags).unwrap_or("<none>")
        );
    }
    corrected
}

/// The cached `riscv32-esp-elf-gcc` this host has installed, if any.
///
/// Looks in the same cache root the builder uses (honours `FBUILD_CACHE_DIR`),
/// so a test exercises whatever toolchain the build itself would pick.
#[cfg(test)]
pub fn cached_riscv_gcc() -> Option<NormalizedPath> {
    cached_riscv_gccs().into_iter().next()
}

/// Every cached `riscv32-esp-elf-gcc` on this host, in directory order.
///
/// A cache can hold more than one release, and `read_dir` order is not a
/// version order, so a guard about one release's layout must pick its candidate
/// by PROPERTY (does the plain march need correcting?) rather than take the
/// first directory. `cached_riscv_gcc` keeps the single-toolchain shape for the
/// guards that only need "some toolchain".
#[cfg(test)]
pub fn cached_riscv_gccs() -> Vec<NormalizedPath> {
    let root = fbuild_paths::get_cache_root().join("toolchains/toolchain-riscv32-esp");
    let mut found = Vec::new();
    let Ok(entries) = std::fs::read_dir(root) else {
        return found;
    };
    for entry in entries.flatten() {
        let Ok(versions) = std::fs::read_dir(entry.path()) else {
            continue;
        };
        for version in versions.flatten() {
            let gcc = version
                .path()
                .join("riscv32-esp-elf/bin/riscv32-esp-elf-gcc");
            if gcc.is_file() {
                found.push(NormalizedPath::new(gcc));
            }
        }
    }
    found
}

/// `Tag_RISCV_arch` from an ELF's `.riscv.attributes` section.
///
/// `readelf -A` prints this as `Tag_RISCV_arch: "rv32i2p1_..."`, and the F/D
/// extensions a soft-float chip cannot execute show up in that same string as
/// `f2p2` / `d2p2`. The linked image's own attributes are therefore the
/// end-to-end witness that the multilib selected above really was the chip's
/// own, not the default one (FastLED/fbuild#2264).
#[cfg(test)]
pub fn elf_riscv_arch(elf: &NormalizedPath) -> Option<String> {
    let bytes = std::fs::read(elf.as_path()).ok()?;
    riscv_arch_attribute(elf_section(&bytes, ".riscv.attributes")?)
}

#[cfg(test)]
fn u16_at(bytes: &[u8], offset: usize) -> Option<u16> {
    Some(u16::from_le_bytes(
        bytes.get(offset..offset.checked_add(2)?)?.try_into().ok()?,
    ))
}

#[cfg(test)]
fn u32_at(bytes: &[u8], offset: usize) -> Option<u32> {
    Some(u32::from_le_bytes(
        bytes.get(offset..offset.checked_add(4)?)?.try_into().ok()?,
    ))
}

/// Locate a section by name in a little-endian ELF32 image. The ESP32 RISC-V
/// chips are the only callers, so the 64-bit/SVR4 variants are not handled.
#[cfg(test)]
fn elf_section<'a>(bytes: &'a [u8], wanted: &str) -> Option<&'a [u8]> {
    if bytes.get(0..4)? != b"\x7fELF" || *bytes.get(4)? != 1 || *bytes.get(5)? != 1 {
        return None;
    }
    let table = u32_at(bytes, 0x20)? as usize; // e_shoff
    let entry_size = u16_at(bytes, 0x2e)? as usize; // e_shentsize
    let count = u16_at(bytes, 0x30)? as usize; // e_shnum
    let names_section = u16_at(bytes, 0x32)? as usize; // e_shstrndx
    let names_start = u32_at(bytes, table + names_section * entry_size + 16)? as usize;
    for index in 0..count {
        let header = table + index * entry_size;
        let name_start = names_start + u32_at(bytes, header)? as usize;
        let name_len = bytes
            .get(name_start..)?
            .iter()
            .position(|byte| *byte == 0)?;
        if &bytes[name_start..name_start + name_len] != wanted.as_bytes() {
            continue;
        }
        let offset = u32_at(bytes, header + 16)? as usize;
        let size = u32_at(bytes, header + 20)? as usize;
        return bytes.get(offset..offset.checked_add(size)?);
    }
    None
}

/// Walk a `.riscv.attributes` section down to `Tag_RISCV_arch`.
///
/// Layout (what GCC actually emits, verified against `readelf -A`): a version
/// byte, then subsections of `u32 length` (counting the field itself) followed
/// by a NUL-terminated vendor name; the `riscv` subsection then holds a
/// `Tag_File` entry whose length counts its own tag byte, and inside it the
/// attributes are a compact `tag / self-delimiting value` list with no length
/// fields.
#[cfg(test)]
const TAG_RISCV_ARCH: u64 = 5;
#[cfg(test)]
const TAG_STACK_ALIGN: u64 = 4;
#[cfg(test)]
const TAG_UNALIGNED_ACCESS: u64 = 6;
#[cfg(test)]
const TAG_PRIV_SPEC: u64 = 7;
#[cfg(test)]
const TAG_PRIV_SPEC_MINOR: u64 = 8;
#[cfg(test)]
const TAG_PRIV_SPEC_REVISION: u64 = 9;
#[cfg(test)]
const TAG_ATOMIC_ABI: u64 = 10;
#[cfg(test)]
const FILE_ATTRIBUTES: u8 = 1;

#[cfg(test)]
fn riscv_arch_attribute(section: &[u8]) -> Option<String> {
    if *section.first()? != b'A' {
        return None;
    }
    let mut cursor = 1;
    while cursor < section.len() {
        let length = u32_at(section, cursor)? as usize;
        let end = cursor.checked_add(length)?;
        if length < 5 || end > section.len() {
            return None;
        }
        let body = section.get(cursor + 4..end)?;
        let vendor_len = body.iter().position(|byte| *byte == 0)?;
        if &body[..vendor_len] == b"riscv" {
            if let Some(arch) = arch_from_attributes(body.get(vendor_len + 1..)?) {
                return Some(arch);
            }
        }
        cursor = end;
    }
    None
}

#[cfg(test)]
fn arch_from_attributes(body: &[u8]) -> Option<String> {
    let mut cursor = 0;
    while cursor < body.len() {
        let tag_start = cursor;
        let (tag, used) = uleb128(body.get(cursor..)?)?;
        cursor += used;
        let length = u32_at(body, cursor)? as usize;
        cursor += 4;
        let end = tag_start.checked_add(length)?;
        let value = body.get(cursor..end)?;
        cursor = end;
        if tag == u64::from(FILE_ATTRIBUTES) {
            return arch_from_attribute_list(value);
        }
    }
    None
}

#[cfg(test)]
fn arch_from_attribute_list(body: &[u8]) -> Option<String> {
    let mut cursor = 0;
    while cursor < body.len() {
        let (tag, used) = uleb128(body.get(cursor..)?)?;
        cursor += used;
        if tag == TAG_RISCV_ARCH {
            let value = body.get(cursor..)?;
            let text_len = value.iter().position(|byte| *byte == 0)?;
            return String::from_utf8(value[..text_len].to_vec()).ok();
        }
        // Scalar attributes whose values are self-delimiting ulebs; an unknown
        // tag has no known width, so stop rather than guess past it.
        if matches!(
            tag,
            TAG_STACK_ALIGN
                | TAG_UNALIGNED_ACCESS
                | TAG_PRIV_SPEC
                | TAG_PRIV_SPEC_MINOR
                | TAG_PRIV_SPEC_REVISION
                | TAG_ATOMIC_ABI
        ) {
            let (_, skip) = uleb128(body.get(cursor..)?)?;
            cursor += skip;
        } else {
            return None;
        }
    }
    None
}

#[cfg(test)]
fn uleb128(bytes: &[u8]) -> Option<(u64, usize)> {
    let mut value = 0u64;
    let mut shift = 0u32;
    for (index, byte) in bytes.iter().enumerate() {
        value |= u64::from(byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
            return Some((value, index + 1));
        }
        shift += 7;
        if shift >= 64 {
            return None;
        }
    }
    None
}

#[cfg(test)]
#[path = "riscv_multilib_tests.rs"]
mod tests;
