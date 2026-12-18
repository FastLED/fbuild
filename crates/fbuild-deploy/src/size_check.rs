//! Pre-deploy artifact size validation against board flash region.
//!
//! FastLED/fbuild#690. Run before every deploy backend is invoked so
//! a too-large firmware fails fast at fbuild time instead of mid-flash
//! when half the bytes have already been written.
//!
//! ## What this catches
//!
//! esptool does its own size check on the ESP side, so the gap was
//! invisible there. Everywhere else (LPC8xx, Teensy, STM32, RP2040)
//! the silent path is: build a too-large binary → backend tool writes
//! the bytes that fit → device boots into garbage → "looks dead." The
//! FastLED/FastLED#3300 LPC845-BRK bring-up sat next to this exact
//! failure mode but didn't trip it (firmware was 53.85 KB / 64 KB,
//! ~84% — one PR away).
//!
//! ## What this won't catch
//!
//! Per-region overflow on boards with split flash regions (LPC845
//! CRP zone, RP2040 XIP boot region) — the linker map already
//! catches those at link time. This check is the "total bytes vs
//! total flash" net; the linker map is the per-region net.

use fbuild_core::{FbuildError, Result};
use std::io::Read;
use std::path::Path;

/// Soft warning threshold — warn the user when artifact size crosses
/// this fraction of the board's flash ceiling. FastLED's LPC845-BRK
/// bring-up firmware sat at 84% per FastLED/FastLED#3339; emitting
/// the warning at 90% gives ~6% headroom before the hard ceiling
/// bites.
pub const WARN_THRESHOLD_PERCENT: f64 = 90.0;

const UF2_BLOCK_SIZE: usize = 512;
const UF2_MAX_PAYLOAD_SIZE: u32 = 476;
const UF2_MAGIC_START0: u32 = 0x0A32_4655;
const UF2_MAGIC_START1: u32 = 0x9E5D_5157;
const UF2_MAGIC_END: u32 = 0x0AB1_6F30;
const UF2_FLAG_NOT_MAIN_FLASH: u32 = 0x0000_0001;

/// Measure the flash payload size in bytes for a firmware artifact.
///
/// Raw `.bin` files (and unrecognized extensions) use their on-disk length.
/// Container/text formats measure only the actual bytes written to flash:
///
/// - `.hex` / `.ihex` (Intel HEX): sum byte counts (`LL`) of data records
///   (`record_type == 0x00`), validating record framing and checksums.
/// - `.uf2`: validate 512-byte UF2 block framing and magic numbers, then sum
///   `payloadSize` (bytes `16..20` LE) across flash-targeted blocks.
/// - `.elf`: parse via `object` and sum `p_filesz` of `PT_LOAD` program
///   headers, falling back to `SHF_ALLOC` non-`SHT_NOBITS` sections when the
///   ELF carries no program headers.
///
/// I/O errors propagate via [`FbuildError::Io`]; malformed container files
/// return [`FbuildError::DeployFailed`].
pub fn measure_flash_payload_bytes(artifact: &Path) -> Result<u64> {
    let ext = artifact
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase);
    match ext.as_deref() {
        Some("hex" | "ihex") => measure_intel_hex_bytes(artifact),
        Some("uf2") => measure_uf2_bytes(artifact),
        Some("elf") => measure_elf_bytes(artifact),
        _ => Ok(std::fs::metadata(artifact)?.len()),
    }
}

fn parse_hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn parse_hex_byte(pair: &[u8]) -> Option<u8> {
    let hi = parse_hex_nibble(*pair.first()?)?;
    let lo = parse_hex_nibble(*pair.get(1)?)?;
    Some((hi << 4) | lo)
}

fn parse_intel_hex_record(line: &str, line_no: usize, artifact: &Path) -> Result<(u8, u8)> {
    let fail = |reason: &str| {
        FbuildError::DeployFailed(format!(
            "malformed Intel HEX {} line {line_no}: {reason}",
            artifact.display()
        ))
    };

    let Some(hex) = line.strip_prefix(':') else {
        return Err(fail("record must start with ':'"));
    };
    let bytes = hex.as_bytes();
    if bytes.len() < 10 || !bytes.len().is_multiple_of(2) {
        return Err(fail("invalid record length"));
    }

    let byte_count = parse_hex_byte(&bytes[0..2]).ok_or_else(|| fail("invalid hex byte count"))?;
    let expected_len = 10 + usize::from(byte_count) * 2;
    if bytes.len() != expected_len {
        return Err(fail("record length does not match byte count"));
    }

    let mut checksum: u8 = 0;
    let mut record_type: u8 = 0;
    for (idx, pair) in bytes.as_chunks::<2>().0.iter().enumerate() {
        let value = parse_hex_byte(pair).ok_or_else(|| fail("invalid hex digit"))?;
        checksum = checksum.wrapping_add(value);
        if idx == 3 {
            record_type = value;
        }
    }

    if checksum != 0 {
        return Err(fail("checksum mismatch"));
    }
    if record_type > 0x05 {
        return Err(fail("unknown record type"));
    }
    Ok((record_type, byte_count))
}

fn measure_intel_hex_bytes(artifact: &Path) -> Result<u64> {
    let raw = std::fs::read(artifact)?;
    let text = std::str::from_utf8(&raw).map_err(|e| {
        FbuildError::DeployFailed(format!(
            "malformed Intel HEX {}: invalid UTF-8 ({e})",
            artifact.display()
        ))
    })?;
    let text = text.strip_prefix('\u{FEFF}').unwrap_or(text);

    let mut total: u64 = 0;
    let mut record_count: usize = 0;
    for (idx, raw_line) in text.lines().enumerate() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        let (record_type, byte_count) = parse_intel_hex_record(line, idx + 1, artifact)?;
        record_count += 1;
        if record_type == 0x00 {
            total = total.saturating_add(u64::from(byte_count));
        }
    }

    if record_count == 0 {
        return Err(FbuildError::DeployFailed(format!(
            "malformed Intel HEX {}: file contains no records",
            artifact.display()
        )));
    }
    Ok(total)
}

fn read_u32_le(block: &[u8; UF2_BLOCK_SIZE], offset: usize) -> u32 {
    u32::from_le_bytes([
        block[offset],
        block[offset + 1],
        block[offset + 2],
        block[offset + 3],
    ])
}

fn validate_uf2_block(block: &[u8; UF2_BLOCK_SIZE], index: u64, artifact: &Path) -> Result<u32> {
    let magic0 = read_u32_le(block, 0);
    let magic1 = read_u32_le(block, 4);
    let flags = read_u32_le(block, 8);
    let payload_size = read_u32_le(block, 16);
    let magic_end = read_u32_le(block, 508);

    if magic0 != UF2_MAGIC_START0 || magic1 != UF2_MAGIC_START1 || magic_end != UF2_MAGIC_END {
        return Err(FbuildError::DeployFailed(format!(
            "malformed UF2 {}: invalid magic in block {index}",
            artifact.display()
        )));
    }
    if payload_size > UF2_MAX_PAYLOAD_SIZE {
        return Err(FbuildError::DeployFailed(format!(
            "malformed UF2 {}: block {index} payloadSize {payload_size} exceeds {UF2_MAX_PAYLOAD_SIZE}",
            artifact.display()
        )));
    }
    if flags & UF2_FLAG_NOT_MAIN_FLASH != 0 {
        return Ok(0);
    }
    Ok(payload_size)
}

fn measure_uf2_bytes(artifact: &Path) -> Result<u64> {
    let file = std::fs::File::open(artifact)?;
    let file_len = file.metadata()?.len();
    if file_len == 0 || !file_len.is_multiple_of(UF2_BLOCK_SIZE as u64) {
        return Err(FbuildError::DeployFailed(format!(
            "malformed UF2 {}: size {file_len} is not a non-zero multiple of {UF2_BLOCK_SIZE}",
            artifact.display()
        )));
    }

    let mut reader = std::io::BufReader::new(file);
    let mut block = [0u8; UF2_BLOCK_SIZE];
    let block_count = file_len / UF2_BLOCK_SIZE as u64;
    let mut total: u64 = 0;
    for index in 0..block_count {
        reader.read_exact(&mut block)?;
        let payload_size = validate_uf2_block(&block, index, artifact)?;
        total = total.saturating_add(u64::from(payload_size));
    }
    Ok(total)
}

fn sum_elf_payload<Elf: object::read::elf::FileHeader<Endian = object::Endianness>>(
    elf: &object::read::elf::ElfFile<'_, Elf>,
) -> u64 {
    use object::read::elf::{ProgramHeader, SectionHeader};

    let endian = elf.endian();
    let phdrs = elf.elf_program_headers();
    if !phdrs.is_empty() {
        return phdrs
            .iter()
            .filter(|ph| ph.p_type(endian) == object::elf::PT_LOAD)
            .fold(0u64, |acc, ph| {
                acc.saturating_add(ph.p_filesz(endian).into())
            });
    }

    elf.elf_section_table()
        .iter()
        .filter(|sh| {
            let flags: u64 = sh.sh_flags(endian).into();
            flags & u64::from(object::elf::SHF_ALLOC) != 0
                && sh.sh_type(endian) != object::elf::SHT_NOBITS
        })
        .fold(0u64, |acc, sh| {
            acc.saturating_add(sh.sh_size(endian).into())
        })
}

fn measure_elf_bytes(artifact: &Path) -> Result<u64> {
    use object::read::elf::{ElfFile32, ElfFile64};
    use object::{Endianness, FileKind};

    let bytes = std::fs::read(artifact)?;
    let kind = FileKind::parse(bytes.as_slice()).map_err(|e| {
        FbuildError::DeployFailed(format!(
            "malformed ELF {}: failed to identify file kind ({e})",
            artifact.display()
        ))
    })?;
    match kind {
        FileKind::Elf32 => {
            let elf = ElfFile32::<Endianness>::parse(bytes.as_slice()).map_err(|e| {
                FbuildError::DeployFailed(format!("malformed ELF32 {}: {e}", artifact.display()))
            })?;
            Ok(sum_elf_payload(&elf))
        }
        FileKind::Elf64 => {
            let elf = ElfFile64::<Endianness>::parse(bytes.as_slice()).map_err(|e| {
                FbuildError::DeployFailed(format!("malformed ELF64 {}: {e}", artifact.display()))
            })?;
            Ok(sum_elf_payload(&elf))
        }
        other => Err(FbuildError::DeployFailed(format!(
            "malformed ELF {}: expected ELF, got {other:?}",
            artifact.display()
        ))),
    }
}

/// Validate a firmware artifact's flash payload size against the board's
/// flash region.
///
/// - `Ok(())` — fits. Warns via `tracing::warn!` when size exceeds
///   [`WARN_THRESHOLD_PERCENT`] of `max_size`.
/// - `Err(FbuildError::FirmwareTooLarge { … })` — exceeds the
///   board's flash region. Carries `actual`, `max`, and `board`
///   so a CI / `bash autoresearch` failure can pinpoint the
///   overflow without parsing strings.
///
/// `max_size = None` (e.g. ESP32 catch-all boards without an
/// explicit `upload.maximum_size`) skips the check with a debug log
/// — esptool's own size check still runs at deploy time and is the
/// authoritative source for the ESP path.
///
/// I/O errors from the size read propagate via [`FbuildError::Io`].
pub fn check_artifact_fits_flash(
    artifact: &Path,
    max_size: Option<u64>,
    board_name: &str,
) -> Result<()> {
    let Some(max) = max_size else {
        tracing::debug!(
            board = board_name,
            artifact = %artifact.display(),
            "skip pre-deploy size check: board has no maximum_size \
             (e.g. esp32 catch-all — esptool's own check runs at deploy)"
        );
        return Ok(());
    };

    let actual = measure_flash_payload_bytes(artifact)?;

    let percent_used = if max == 0 {
        // Defensive: a board JSON with max=0 is malformed; treat any
        // artifact as overflow to surface the config bug.
        100.0
    } else {
        (actual as f64 / max as f64) * 100.0
    };

    if actual > max {
        return Err(FbuildError::FirmwareTooLarge {
            board: board_name.to_string(),
            actual,
            max,
            percent_used,
        });
    }

    if percent_used >= WARN_THRESHOLD_PERCENT {
        tracing::warn!(
            board = board_name,
            actual,
            max,
            percent_used,
            artifact = %artifact.display(),
            "firmware at {percent_used:.1}% of board flash — approaching ceiling"
        );
    } else {
        tracing::debug!(
            board = board_name,
            actual,
            max,
            percent_used,
            "artifact fits flash"
        );
    }
    Ok(())
}

/// Deploy preflight: reject an artifact whose flash payload exceeds the
/// board's flash region, before any external flasher is spawned.
///
/// Thin wrapper over [`check_artifact_fits_flash`] that takes the *loaded*
/// `BoardConfig` the deployer will flash with, so a caller cannot pass a
/// different board name / ceiling than the one the flash tool is configured
/// from (FastLED/fbuild#2389).
///
/// `skip` forwards the request's `--skip-flash-size-preflight` escape hatch
/// (the same flag the ESP32 deployer uses for its own image-header preflight)
/// and only bypasses *this* bytes-vs-flash check.
pub fn preflight_artifact_for_board(
    artifact: &Path,
    board: &fbuild_config::BoardConfig,
    skip: bool,
) -> Result<()> {
    if skip {
        tracing::debug!(
            board = board.board.as_str(),
            artifact = %artifact.display(),
            "skip pre-deploy artifact size check (--skip-flash-size-preflight)"
        );
        return Ok(());
    }
    check_artifact_fits_flash(artifact, board.max_flash, &board.board)
}

#[cfg(test)]
#[path = "size_check_tests.rs"]
mod tests;
