//! Intel HEX parser and nRF52840 UF2 block encoder.
//!
//! Handles both record type `0x02` (Extended Segment Address, emitted by
//! `arm-none-eabi-objcopy` for `0x27000` S140 v7 images) and record type `0x04`
//! (Extended Linear Address).

use fbuild_core::{FbuildError, Result};
use std::collections::BTreeMap;

/// Nordic nRF52840 UF2 family ID (Microsoft UF2 family registry / Adafruit bootloader).
pub const NRF52840_FAMILY_ID: u32 = 0xADA5_2840;

const UF2_MAGIC_START0: u32 = 0x0A32_4655;
const UF2_MAGIC_START1: u32 = 0x9E5D_5157;
const UF2_MAGIC_END: u32 = 0x0AB1_6F30;
const UF2_FLAG_FAMILY_ID_PRESENT: u32 = 0x0000_2000;
const UF2_PAYLOAD_SIZE: usize = 256;
const UF2_BLOCK_SIZE: usize = 512;

/// Parsed Intel HEX image with its start address and contiguous payload bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedHexImage {
    pub base_address: u32,
    pub bytes: Vec<u8>,
}

fn parse_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn parse_byte(pair: &[u8]) -> Option<u8> {
    let hi = parse_nibble(*pair.first()?)?;
    let lo = parse_nibble(*pair.get(1)?)?;
    Some((hi << 4) | lo)
}

fn decode_hex_record(line: &str, line_no: usize) -> Result<(u16, u8, Vec<u8>)> {
    let Some(hex) = line.strip_prefix(':') else {
        return Err(FbuildError::DeployFailed(format!(
            "malformed Intel HEX line {line_no}: missing ':'"
        )));
    };
    let raw = hex.as_bytes();
    if raw.len() < 10 || !raw.len().is_multiple_of(2) {
        return Err(FbuildError::DeployFailed(format!(
            "malformed Intel HEX line {line_no}: invalid length"
        )));
    }
    let mut decoded = Vec::with_capacity(raw.len() / 2);
    let mut checksum: u8 = 0;
    for pair in raw.as_chunks::<2>().0 {
        let val = parse_byte(pair).ok_or_else(|| {
            FbuildError::DeployFailed(format!("malformed Intel HEX line {line_no}: non-hex digit"))
        })?;
        checksum = checksum.wrapping_add(val);
        decoded.push(val);
    }
    if checksum != 0 {
        return Err(FbuildError::DeployFailed(format!(
            "malformed Intel HEX line {line_no}: checksum mismatch"
        )));
    }
    let byte_count = usize::from(decoded[0]);
    if decoded.len() != byte_count + 5 {
        return Err(FbuildError::DeployFailed(format!(
            "malformed Intel HEX line {line_no}: byte count mismatch"
        )));
    }
    let offset = u16::from_be_bytes([decoded[1], decoded[2]]);
    let record_type = decoded[3];
    Ok((offset, record_type, decoded[4..4 + byte_count].to_vec()))
}

/// Parse an Intel HEX file into a contiguous binary image (unwritten gaps
/// filled with erased-flash `0xFF`) starting at the lowest data address.
pub fn parse_intel_hex(hex_bytes: &[u8]) -> Result<ParsedHexImage> {
    let text = std::str::from_utf8(hex_bytes)
        .map_err(|e| FbuildError::DeployFailed(format!("invalid UTF-8 in Intel HEX: {e}")))?;
    let text = text.strip_prefix('\u{FEFF}').unwrap_or(text);

    let mut base_addr: u32 = 0;
    let mut segments: Vec<(u32, Vec<u8>)> = Vec::new();
    let mut min_addr = u32::MAX;
    let mut max_end: u32 = 0;

    for (idx, raw_line) in text.lines().enumerate() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        let line_no = idx + 1;
        let (offset, record_type, payload) = decode_hex_record(line, line_no)?;

        match record_type {
            0x00 if !payload.is_empty() => {
                let addr = base_addr.checked_add(u32::from(offset)).ok_or_else(|| {
                    FbuildError::DeployFailed(format!(
                        "Intel HEX address overflow at line {line_no}"
                    ))
                })?;
                let end = addr.checked_add(payload.len() as u32).ok_or_else(|| {
                    FbuildError::DeployFailed(format!(
                        "Intel HEX end address overflow at line {line_no}"
                    ))
                })?;
                min_addr = min_addr.min(addr);
                max_end = max_end.max(end);
                segments.push((addr, payload));
            }
            0x00 | 0x03 | 0x05 => {}
            0x01 => break,
            0x02 | 0x04 => {
                if payload.len() != 2 {
                    return Err(FbuildError::DeployFailed(format!(
                        "malformed Intel HEX line {line_no}: type {record_type:02x} expects 2 bytes"
                    )));
                }
                let val = u16::from_be_bytes([payload[0], payload[1]]);
                base_addr = if record_type == 0x02 {
                    u32::from(val) << 4
                } else {
                    u32::from(val) << 16
                };
            }
            other => {
                return Err(FbuildError::DeployFailed(format!(
                    "malformed Intel HEX line {line_no}: unsupported record type 0x{other:02x}"
                )));
            }
        }
    }

    if segments.is_empty() {
        return Err(FbuildError::DeployFailed(
            "Intel HEX image contains no data records".to_string(),
        ));
    }

    let total_len = usize::try_from(max_end - min_addr)
        .map_err(|_| FbuildError::DeployFailed("Intel HEX image size exceeds usize".to_string()))?;
    let mut bytes = vec![0xFFu8; total_len];
    for (addr, data) in segments {
        let start = (addr - min_addr) as usize;
        bytes[start..start + data.len()].copy_from_slice(&data);
    }

    Ok(ParsedHexImage {
        base_address: min_addr,
        bytes,
    })
}

/// Encode an Intel HEX image into 512-byte UF2 blocks targeting `family_id`.
pub fn encode_ihex_to_uf2(hex_bytes: &[u8], family_id: u32) -> Result<Vec<u8>> {
    let parsed = parse_intel_hex(hex_bytes)?;
    encode_binary_to_uf2(&parsed.bytes, parsed.base_address, family_id)
}

/// Encode a raw binary image at `base_address` into 256-byte-paged UF2 blocks.
pub fn encode_binary_to_uf2(binary: &[u8], base_address: u32, family_id: u32) -> Result<Vec<u8>> {
    if binary.is_empty() {
        return Err(FbuildError::DeployFailed(
            "cannot encode empty nRF52 firmware image to UF2".to_string(),
        ));
    }

    let mut pages: BTreeMap<u32, [u8; UF2_PAYLOAD_SIZE]> = BTreeMap::new();
    for (idx, &byte) in binary.iter().enumerate() {
        let addr = base_address.checked_add(idx as u32).ok_or_else(|| {
            FbuildError::DeployFailed("nRF52 UF2 target address overflow".to_string())
        })?;
        let page_addr = addr & !(UF2_PAYLOAD_SIZE as u32 - 1);
        let page_offset = (addr - page_addr) as usize;
        let page = pages.entry(page_addr).or_insert([0xFFu8; UF2_PAYLOAD_SIZE]);
        page[page_offset] = byte;
    }

    let num_blocks = pages.len() as u32;
    let mut out = Vec::with_capacity(pages.len() * UF2_BLOCK_SIZE);
    for (block_no, (target_addr, payload)) in pages.into_iter().enumerate() {
        let mut block = [0u8; UF2_BLOCK_SIZE];
        block[0..4].copy_from_slice(&UF2_MAGIC_START0.to_le_bytes());
        block[4..8].copy_from_slice(&UF2_MAGIC_START1.to_le_bytes());
        block[8..12].copy_from_slice(&UF2_FLAG_FAMILY_ID_PRESENT.to_le_bytes());
        block[12..16].copy_from_slice(&target_addr.to_le_bytes());
        block[16..20].copy_from_slice(&(UF2_PAYLOAD_SIZE as u32).to_le_bytes());
        block[20..24].copy_from_slice(&(block_no as u32).to_le_bytes());
        block[24..28].copy_from_slice(&num_blocks.to_le_bytes());
        block[28..32].copy_from_slice(&family_id.to_le_bytes());
        block[32..32 + UF2_PAYLOAD_SIZE].copy_from_slice(&payload);
        block[508..512].copy_from_slice(&UF2_MAGIC_END.to_le_bytes());
        out.extend_from_slice(&block);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex_record(addr: u16, rec_type: u8, data: &[u8]) -> String {
        let mut bytes = vec![
            data.len() as u8,
            (addr >> 8) as u8,
            (addr & 0xFF) as u8,
            rec_type,
        ];
        bytes.extend_from_slice(data);
        let sum: u8 = bytes.iter().fold(0u8, |acc, &b| acc.wrapping_add(b));
        let csum = sum.wrapping_neg();
        bytes.push(csum);
        let mut s = String::from(":");
        for b in bytes {
            s.push_str(&format!("{b:02X}"));
        }
        s
    }

    #[test]
    fn parses_extended_segment_address_s140_v7_base() {
        let hex = format!(
            "{}\n{}\n{}\n",
            hex_record(0, 0x02, &[0x20, 0x00]), // base = 0x20000
            hex_record(0x7000, 0x00, &[0x11, 0x22, 0x33, 0x44]), // addr = 0x27000
            hex_record(0, 0x01, &[]),
        );
        let img = parse_intel_hex(hex.as_bytes()).unwrap();
        assert_eq!(img.base_address, 0x0002_7000);
        assert_eq!(img.bytes, vec![0x11, 0x22, 0x33, 0x44]);
    }

    #[test]
    fn parses_extended_linear_address_and_encodes_uf2_blocks() {
        let hex = format!(
            "{}\n{}\n{}\n",
            hex_record(0, 0x04, &[0x00, 0x02]), // base = 0x20000
            hex_record(0x6000, 0x00, &[0xAA, 0xBB]), // addr = 0x26000 (S140 v6)
            hex_record(0, 0x01, &[]),
        );
        let uf2 = encode_ihex_to_uf2(hex.as_bytes(), NRF52840_FAMILY_ID).unwrap();
        assert_eq!(uf2.len(), UF2_BLOCK_SIZE);
        assert_eq!(
            u32::from_le_bytes(uf2[0..4].try_into().unwrap()),
            UF2_MAGIC_START0
        );
        assert_eq!(
            u32::from_le_bytes(uf2[12..16].try_into().unwrap()),
            0x0002_6000
        );
        assert_eq!(
            u32::from_le_bytes(uf2[28..32].try_into().unwrap()),
            NRF52840_FAMILY_ID
        );
        assert_eq!(uf2[32], 0xAA);
        assert_eq!(uf2[33], 0xBB);
        assert_eq!(uf2[34], 0xFF);
        assert_eq!(
            u32::from_le_bytes(uf2[508..512].try_into().unwrap()),
            UF2_MAGIC_END
        );
    }

    #[test]
    fn rejects_corrupt_checksum() {
        let err = parse_intel_hex(b":020000022000FF\n").unwrap_err();
        assert!(err.to_string().contains("checksum mismatch"));
    }
}
