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
use fbuild_core::subprocess::run_command;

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

async fn probe(gcc_path: &NormalizedPath, flags: &[String], extra: &str) -> Option<String> {
    let mut owned = vec![gcc_path.to_string_lossy().to_string()];
    owned.extend(flags.iter().cloned());
    owned.push(extra.to_string());
    let refs: Vec<&str> = owned.iter().map(String::as_str).collect();
    let output = run_command(&refs, None, None, Some(Duration::from_secs(30)))
        .await
        .ok()?;
    output.success().then(|| output.stdout.clone())
}

/// Ask the toolchain which multilib the given link flags select, and correct
/// them when it is the default one. Fail-open: any probe error leaves the flags
/// untouched, so this can never break a build that worked before.
pub async fn ensure_chip_multilib(gcc_path: &NormalizedPath, flags: Vec<String>) -> Vec<String> {
    if !flags.iter().any(|flag| flag.starts_with("-march=rv32")) {
        return flags;
    }
    let Some(multi_dir) = probe(gcc_path, &flags, "-print-multi-directory").await else {
        return flags;
    };
    let multi_dir = multi_dir.trim().to_string();
    if multi_dir.contains('/') {
        return flags;
    }
    let Some(multi_lib) = probe(gcc_path, &flags, "-print-multi-lib").await else {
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

#[cfg(test)]
#[path = "riscv_multilib_tests.rs"]
mod tests;
