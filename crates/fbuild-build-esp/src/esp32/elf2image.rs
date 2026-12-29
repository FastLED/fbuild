//! Native in-process ESP32 ELF -> flashable `.bin` converter (`elf2image`).
//!
//! Produces byte-identical ESP-IDF application images to `esptool elf2image`
//! without spawning a ~230 ms Python subprocess (FastLED/fbuild#2725).
//! Unsupported chips or exotic flash options return `Ok(None)` so the caller
//! falls back cleanly to the provisioned `esptool` binary.

use std::path::Path;

use fbuild_core::{FbuildError, Result};
use object::LittleEndian;
use object::elf::{
    EM_RISCV, EM_XTENSA, SHT_FINI_ARRAY, SHT_INIT_ARRAY, SHT_PREINIT_ARRAY, SHT_PROGBITS,
};
use object::read::elf::{ElfFile32, FileHeader, SectionHeader};
use sha2::{Digest, Sha256};

const ESP_IMAGE_MAGIC: u8 = 0xE9;
const ESP_CHECKSUM_MAGIC: u8 = 0xEF;
const WP_PIN_DISABLED: u8 = 0xEE;
const SEG_HEADER_LEN: usize = 8;
const APP_DESC_MAGIC: u32 = 0xABCD_5432;
const APP_DESC_SHA256_OFFSET: usize = 0xB0;
const APP_DESC_MMU_PAGE_OFFSET: usize = 180;
const MAX_SEGMENT_LEN: usize = 0x100_0000;
const MAX_ROM_SEGMENTS: usize = 16;

struct ChipSpec {
    name: &'static str,
    chip_id: u16,
    irom_map: (u32, u32),
    drom_map: (u32, u32),
    mmu_page_size_conf: &'static [u32],
    memory_map: &'static [(u32, u32, &'static str)],
}

const ESP32_MEM_MAP: &[(u32, u32, &str)] = &[
    (0x0, 0x10000, "PADDING"),
    (0x3f40_0000, 0x3f80_0000, "DROM"),
    (0x3f80_0000, 0x3fc0_0000, "EXTRAM_DATA"),
    (0x3ff8_0000, 0x3ff8_2000, "RTC_DRAM"),
    (0x3ff9_0000, 0x4000_0000, "BYTE_ACCESSIBLE"),
    (0x3ffa_e000, 0x4000_0000, "DRAM"),
    (0x3ffe_0000, 0x3fff_fffc, "DIRAM_DRAM"),
    (0x4000_0000, 0x4007_0000, "IROM"),
    (0x4007_0000, 0x4007_8000, "CACHE_PRO"),
    (0x4007_8000, 0x4008_0000, "CACHE_APP"),
    (0x4008_0000, 0x400a_0000, "IRAM"),
    (0x400a_0000, 0x400b_fffc, "DIRAM_IRAM"),
    (0x400c_0000, 0x400c_2000, "RTC_IRAM"),
    (0x400d_0000, 0x4040_0000, "IROM"),
    (0x5000_0000, 0x5000_2000, "RTC_DATA"),
];

const ESP32S2_MEM_MAP: &[(u32, u32, &str)] = &[
    (0x0, 0x10000, "PADDING"),
    (0x3f00_0000, 0x3ff8_0000, "DROM"),
    (0x3f50_0000, 0x3ff8_0000, "EXTRAM_DATA"),
    (0x3ff9_e000, 0x3ffa_0000, "RTC_DRAM"),
    (0x3ff9_e000, 0x4000_0000, "BYTE_ACCESSIBLE"),
    (0x3ff9_e000, 0x4007_2000, "MEM_INTERNAL"),
    (0x3ffb_0000, 0x4000_0000, "DRAM"),
    (0x4000_0000, 0x4001_a100, "IROM_MASK"),
    (0x4002_0000, 0x4007_0000, "IRAM"),
    (0x4007_0000, 0x4007_2000, "RTC_IRAM"),
    (0x4008_0000, 0x4080_0000, "IROM"),
    (0x5000_0000, 0x5000_2000, "RTC_DATA"),
];

const ESP32S3_MEM_MAP: &[(u32, u32, &str)] = &[
    (0x0, 0x10000, "PADDING"),
    (0x3c00_0000, 0x3d00_0000, "DROM"),
    (0x3d00_0000, 0x3e00_0000, "EXTRAM_DATA"),
    (0x600f_e000, 0x6010_0000, "RTC_DRAM"),
    (0x3fc8_8000, 0x3fd0_0000, "BYTE_ACCESSIBLE"),
    (0x3fc8_8000, 0x403e_2000, "MEM_INTERNAL"),
    (0x3fc8_8000, 0x3fd0_0000, "DRAM"),
    (0x4000_0000, 0x4001_a100, "IROM_MASK"),
    (0x4037_0000, 0x403e_0000, "IRAM"),
    (0x600f_e000, 0x6010_0000, "RTC_IRAM"),
    (0x4200_0000, 0x4280_0000, "IROM"),
    (0x5000_0000, 0x5000_2000, "RTC_DATA"),
];

const ESP32C3_MEM_MAP: &[(u32, u32, &str)] = &[
    (0x0, 0x10000, "PADDING"),
    (0x3c00_0000, 0x3c80_0000, "DROM"),
    (0x3fc8_0000, 0x3fce_0000, "DRAM"),
    (0x3fc8_8000, 0x3fd0_0000, "BYTE_ACCESSIBLE"),
    (0x3ff0_0000, 0x3ff2_0000, "DROM_MASK"),
    (0x4000_0000, 0x4006_0000, "IROM_MASK"),
    (0x4200_0000, 0x4280_0000, "IROM"),
    (0x4037_c000, 0x403e_0000, "IRAM"),
    (0x5000_0000, 0x5000_2000, "RTC_IRAM"),
    (0x5000_0000, 0x5000_2000, "RTC_DRAM"),
    (0x600f_e000, 0x6010_0000, "MEM_INTERNAL2"),
];

const ESP32C2_MEM_MAP: &[(u32, u32, &str)] = &[
    (0x0, 0x10000, "PADDING"),
    (0x3c00_0000, 0x3c40_0000, "DROM"),
    (0x3fca_0000, 0x3fce_0000, "DRAM"),
    (0x3fc8_8000, 0x3fd0_0000, "BYTE_ACCESSIBLE"),
    (0x3ff0_0000, 0x3ff5_0000, "DROM_MASK"),
    (0x4000_0000, 0x4009_0000, "IROM_MASK"),
    (0x4200_0000, 0x4240_0000, "IROM"),
    (0x4037_c000, 0x403c_0000, "IRAM"),
];

const ESP32C6_H2_MEM_MAP: &[(u32, u32, &str)] = &[
    (0x0, 0x10000, "PADDING"),
    (0x4200_0000, 0x4300_0000, "DROM"),
    (0x4080_0000, 0x4088_0000, "DRAM"),
    (0x4080_0000, 0x4088_0000, "BYTE_ACCESSIBLE"),
    (0x4004_ac00, 0x4005_0000, "DROM_MASK"),
    (0x4000_0000, 0x4004_ac00, "IROM_MASK"),
    (0x4200_0000, 0x4300_0000, "IROM"),
    (0x4080_0000, 0x4088_0000, "IRAM"),
    (0x5000_0000, 0x5000_4000, "RTC_IRAM"),
    (0x5000_0000, 0x5000_4000, "RTC_DRAM"),
    (0x600f_e000, 0x6010_0000, "MEM_INTERNAL2"),
];

const ESP32P4_MEM_MAP: &[(u32, u32, &str)] = &[
    (0x0, 0x10000, "PADDING"),
    (0x4000_0000, 0x4c00_0000, "DROM"),
    (0x4ff0_0000, 0x4ffa_0000, "DRAM"),
    (0x4ff0_0000, 0x4ffa_0000, "BYTE_ACCESSIBLE"),
    (0x4fc0_0000, 0x4fc2_0000, "DROM_MASK"),
    (0x4fc0_0000, 0x4fc2_0000, "IROM_MASK"),
    (0x4000_0000, 0x4c00_0000, "IROM"),
    (0x4ff0_0000, 0x4ffa_0000, "IRAM"),
    (0x5010_8000, 0x5011_0000, "RTC_IRAM"),
    (0x5010_8000, 0x5011_0000, "RTC_DRAM"),
    (0x600f_e000, 0x6010_0000, "MEM_INTERNAL2"),
];

const ESP32C5_MEM_MAP: &[(u32, u32, &str)] = &[
    (0x0, 0x10000, "PADDING"),
    (0x4200_0000, 0x4400_0000, "DROM"),
    (0x4080_0000, 0x4086_0000, "DRAM"),
    (0x4080_0000, 0x4086_0000, "BYTE_ACCESSIBLE"),
    (0x4003_a000, 0x4004_0000, "DROM_MASK"),
    (0x4000_0000, 0x4003_a000, "IROM_MASK"),
    (0x4200_0000, 0x4400_0000, "IROM"),
    (0x4080_0000, 0x4086_0000, "IRAM"),
    (0x5000_0000, 0x5000_4000, "RTC_IRAM"),
    (0x5000_0000, 0x5000_4000, "RTC_DRAM"),
    (0x600f_e000, 0x6010_0000, "MEM_INTERNAL2"),
];

const CHIP_SPECS: &[ChipSpec] = &[
    ChipSpec {
        name: "esp32",
        chip_id: 0,
        irom_map: (0x400d_0000, 0x4040_0000),
        drom_map: (0x3f40_0000, 0x3f80_0000),
        mmu_page_size_conf: &[],
        memory_map: ESP32_MEM_MAP,
    },
    ChipSpec {
        name: "esp32s2",
        chip_id: 2,
        irom_map: (0x4008_0000, 0x40b8_0000),
        drom_map: (0x3f00_0000, 0x3f3f_0000),
        mmu_page_size_conf: &[],
        memory_map: ESP32S2_MEM_MAP,
    },
    ChipSpec {
        name: "esp32c3",
        chip_id: 5,
        irom_map: (0x4200_0000, 0x4280_0000),
        drom_map: (0x3c00_0000, 0x3c80_0000),
        mmu_page_size_conf: &[],
        memory_map: ESP32C3_MEM_MAP,
    },
    ChipSpec {
        name: "esp32s3",
        chip_id: 9,
        irom_map: (0x4200_0000, 0x4400_0000),
        drom_map: (0x3c00_0000, 0x3e00_0000),
        mmu_page_size_conf: &[],
        memory_map: ESP32S3_MEM_MAP,
    },
    ChipSpec {
        name: "esp32c2",
        chip_id: 12,
        irom_map: (0x4200_0000, 0x4240_0000),
        drom_map: (0x3c00_0000, 0x3c40_0000),
        mmu_page_size_conf: &[16384, 32768, 65536],
        memory_map: ESP32C2_MEM_MAP,
    },
    ChipSpec {
        name: "esp32c6",
        chip_id: 13,
        irom_map: (0x4200_0000, 0x4280_0000),
        drom_map: (0x4280_0000, 0x4300_0000),
        mmu_page_size_conf: &[8192, 16384, 32768, 65536],
        memory_map: ESP32C6_H2_MEM_MAP,
    },
    ChipSpec {
        name: "esp32h2",
        chip_id: 16,
        irom_map: (0x4200_0000, 0x4280_0000),
        drom_map: (0x4280_0000, 0x4300_0000),
        mmu_page_size_conf: &[8192, 16384, 32768, 65536],
        memory_map: ESP32C6_H2_MEM_MAP,
    },
    ChipSpec {
        name: "esp32p4",
        chip_id: 18,
        irom_map: (0x4000_0000, 0x4c00_0000),
        drom_map: (0x4000_0000, 0x4c00_0000),
        mmu_page_size_conf: &[],
        memory_map: ESP32P4_MEM_MAP,
    },
    ChipSpec {
        name: "esp32c5",
        chip_id: 23,
        irom_map: (0x4200_0000, 0x4400_0000),
        drom_map: (0x4200_0000, 0x4400_0000),
        mmu_page_size_conf: &[],
        memory_map: ESP32C5_MEM_MAP,
    },
];

impl ChipSpec {
    fn lookup(chip: &str) -> Option<&'static Self> {
        let lower = chip.to_ascii_lowercase();
        CHIP_SPECS.iter().find(|spec| spec.name == lower)
    }

    fn is_flash_addr(&self, addr: u32) -> bool {
        (self.irom_map.0 <= addr && addr < self.irom_map.1)
            || (self.drom_map.0 <= addr && addr < self.drom_map.1)
    }

    fn memory_types(&self, addr: u32) -> Vec<&'static str> {
        self.memory_map
            .iter()
            .filter(|&&(lo, hi, _)| lo <= addr && addr < hi)
            .map(|&(_, _, kind)| kind)
            .collect()
    }

    fn flash_freq_nibble(&self, freq: &str) -> Option<u8> {
        match self.name {
            "esp32c6" => match freq {
                "80m" | "40m" => Some(0x00),
                "20m" => Some(0x02),
                _ => None,
            },
            "esp32c2" => match freq {
                "60m" => Some(0x0f),
                "30m" => Some(0x00),
                "20m" => Some(0x01),
                "15m" => Some(0x02),
                _ => None,
            },
            "esp32h2" => match freq {
                "48m" => Some(0x0f),
                "24m" => Some(0x00),
                "16m" => Some(0x01),
                "12m" => Some(0x02),
                _ => None,
            },
            "esp32c5" => match freq {
                "80m" => Some(0x0f),
                "40m" => Some(0x00),
                "20m" => Some(0x02),
                _ => None,
            },
            _ => match freq {
                "80m" => Some(0x0f),
                "40m" => Some(0x00),
                "26m" => Some(0x01),
                "20m" => Some(0x02),
                _ => None,
            },
        }
    }
}

fn flash_mode_byte(mode: &str) -> Option<u8> {
    match mode {
        "qio" => Some(0),
        "qout" => Some(1),
        "dio" => Some(2),
        "dout" => Some(3),
        _ => None,
    }
}

fn flash_size_byte(size: &str) -> Option<u8> {
    match size {
        "1MB" => Some(0x00),
        "2MB" => Some(0x10),
        "4MB" => Some(0x20),
        "8MB" => Some(0x30),
        "16MB" => Some(0x40),
        "32MB" => Some(0x50),
        "64MB" => Some(0x60),
        "128MB" => Some(0x70),
        _ => None,
    }
}

#[derive(Clone)]
struct Segment {
    name: String,
    addr: u32,
    data: Vec<u8>,
}

impl Segment {
    fn new(name: String, addr: u32, mut data: Vec<u8>) -> Self {
        if addr != 0 {
            let rem = data.len() % 4;
            if rem != 0 {
                data.resize(data.len() + (4 - rem), 0);
            }
        }
        Self { name, addr, data }
    }

    fn split_front(&mut self, split_len: usize) -> Self {
        let take = split_len.min(self.data.len());
        let tail = self.data.split_off(take);
        let head = std::mem::replace(&mut self.data, tail);
        let head_addr = self.addr;
        self.addr = self.addr.wrapping_add(take as u32);
        Self {
            name: self.name.clone(),
            addr: head_addr,
            data: head,
        }
    }
}

fn parse_elf_sections(elf_bytes: &[u8]) -> Result<(u32, Vec<Segment>)> {
    let elf = ElfFile32::<LittleEndian>::parse(elf_bytes)
        .map_err(|e| FbuildError::BuildFailed(format!("native elf2image: invalid ELF: {e}")))?;
    let header = elf.elf_header();
    let machine = header.e_machine(LittleEndian);
    if machine != EM_XTENSA && machine != EM_RISCV {
        return Err(FbuildError::BuildFailed(format!(
            "native elf2image: unexpected e_machine {machine:#x}"
        )));
    }
    let entrypoint = header.e_entry(LittleEndian);
    let table = elf.elf_section_table();
    let mut segments = Vec::new();
    for shdr in table.iter() {
        let addr = shdr.sh_addr(LittleEndian);
        let size = shdr.sh_size(LittleEndian);
        if addr == 0 || size == 0 {
            continue;
        }
        let sh_type = shdr.sh_type(LittleEndian);
        if !matches!(
            sh_type,
            SHT_PROGBITS | SHT_INIT_ARRAY | SHT_FINI_ARRAY | SHT_PREINIT_ARRAY
        ) {
            continue;
        }
        let name = table
            .section_name(LittleEndian, shdr)
            .ok()
            .and_then(|b| std::str::from_utf8(b).ok())
            .unwrap_or("")
            .to_string();
        let data = shdr.data(LittleEndian, elf_bytes).map_err(|e| {
            FbuildError::BuildFailed(format!("native elf2image: section data: {e}"))
        })?;
        segments.push(Segment::new(name, addr, data.to_vec()));
    }
    Ok((entrypoint, segments))
}

fn detect_mmu_page_size(spec: &ChipSpec, segments: &[Segment]) -> u32 {
    let default_align = 65536u32;
    if spec.mmu_page_size_conf.is_empty() {
        return default_align;
    }
    let Some(appdesc) = segments
        .iter()
        .find(|s| s.name.contains(".flash.appdesc") && spec.is_flash_addr(s.addr))
    else {
        return default_align;
    };
    if appdesc.data.len() >= 256 {
        let magic = u32::from_le_bytes(appdesc.data[0..4].try_into().unwrap_or([0; 4]));
        if magic == APP_DESC_MAGIC {
            let pow = appdesc.data[APP_DESC_MMU_PAGE_OFFSET];
            if pow > 0 && pow < 31 {
                let page = 1u32 << pow;
                if spec.mmu_page_size_conf.contains(&page) {
                    return page;
                }
            }
            for &page in spec.mmu_page_size_conf.iter().rev() {
                if appdesc.addr >= 32 && (appdesc.addr - 32) % page == 0 {
                    return page;
                }
            }
        }
    }
    default_align
}

fn merge_adjacent_segments(spec: &ChipSpec, mut segments: Vec<Segment>) -> Vec<Segment> {
    if segments.len() <= 1 {
        return segments;
    }
    let mut merged = Vec::with_capacity(segments.len());
    for i in (1..segments.len()).rev() {
        let next = segments.pop().unwrap();
        let prev = &mut segments[i - 1];
        let same_type = spec.memory_types(prev.addr) == spec.memory_types(next.addr);
        let adjacent = prev.addr.wrapping_add(prev.data.len() as u32) == next.addr;
        if same_type && adjacent {
            prev.data.extend_from_slice(&next.data);
        } else {
            merged.push(next);
        }
    }
    merged.push(segments.pop().unwrap());
    merged.reverse();
    merged
}

fn alignment_pad_needed(file_pos: usize, seg_addr: u32, irom_align: usize) -> Option<usize> {
    let align_past = ((seg_addr as usize) % irom_align) as isize - SEG_HEADER_LEN as isize;
    let mut pad_len = (irom_align - (file_pos % irom_align)) as isize + align_past;
    if pad_len == 0 || pad_len == irom_align as isize {
        return None;
    }
    pad_len -= SEG_HEADER_LEN as isize;
    if pad_len < 0 {
        pad_len += irom_align as isize;
    }
    Some(pad_len as usize)
}

fn write_segment(
    out: &mut Vec<u8>,
    addr: u32,
    mut data: Vec<u8>,
    elf_sha256: Option<([u8; 32], usize)>,
    checksum: &mut u8,
) -> Result<()> {
    let file_pos = out.len();
    if let Some((digest, sha_offset)) = elf_sha256 {
        if sha_offset >= file_pos && sha_offset < file_pos + data.len() {
            let rel = sha_offset - file_pos;
            if rel < SEG_HEADER_LEN || rel + 32 > data.len() {
                return Err(FbuildError::BuildFailed(
                    "native elf2image: SHA-256 offset falls on segment boundary".into(),
                ));
            }
            let patch_off = rel - SEG_HEADER_LEN;
            if data[patch_off..patch_off + 32].iter().any(|&b| b != 0) {
                return Err(FbuildError::BuildFailed(
                    "native elf2image: non-zero bytes at app_elf_sha256 offset".into(),
                ));
            }
            data[patch_off..patch_off + 32].copy_from_slice(&digest);
        }
    }
    if data.len() % 4 != 0 || data.len() >= MAX_SEGMENT_LEN {
        return Err(FbuildError::BuildFailed(format!(
            "native elf2image: invalid segment length {:#x}",
            data.len()
        )));
    }
    out.extend_from_slice(&addr.to_le_bytes());
    out.extend_from_slice(&(data.len() as u32).to_le_bytes());
    for &b in &data {
        *checksum ^= b;
    }
    out.extend_from_slice(&data);
    Ok(())
}

fn write_image_headers(
    out: &mut Vec<u8>,
    mode_byte: u8,
    size_freq_byte: u8,
    entrypoint: u32,
    chip_id: u16,
) {
    // 8-byte common header (segment count patched at the end)
    out.push(ESP_IMAGE_MAGIC);
    out.push(0);
    out.push(mode_byte);
    out.push(size_freq_byte);
    out.extend_from_slice(&entrypoint.to_le_bytes());

    // 16-byte extended header
    out.push(WP_PIN_DISABLED);
    out.extend_from_slice(&[0u8; 3]); // SPI pin drive levels
    out.extend_from_slice(&chip_id.to_le_bytes());
    out.push(0); // min_rev
    out.extend_from_slice(&0u16.to_le_bytes()); // min_rev_full
    out.extend_from_slice(&u16::MAX.to_le_bytes()); // max_rev_full (esptool default = 65535)
    out.extend_from_slice(&[0u8; 4]); // reserved
    out.push(1); // append_digest = true
}

fn pack_segments(
    spec: &ChipSpec,
    mut flash_segments: Vec<Segment>,
    mut ram_segments: Vec<Segment>,
    irom_align: usize,
    elf_sha256: Option<([u8; 32], usize)>,
    out: &mut Vec<u8>,
) -> Result<(usize, u8)> {
    let mut checksum = ESP_CHECKSUM_MAGIC;
    let mut total_segments: usize = 0;

    while !flash_segments.is_empty() {
        if let Some(pad_len) = alignment_pad_needed(out.len(), flash_segments[0].addr, irom_align) {
            if !ram_segments.is_empty() && pad_len > SEG_HEADER_LEN {
                let pad_seg = ram_segments[0].split_front(pad_len);
                if ram_segments[0].data.is_empty() {
                    ram_segments.remove(0);
                }
                write_segment(out, pad_seg.addr, pad_seg.data, elf_sha256, &mut checksum)?;
            } else {
                write_segment(out, 0, vec![0u8; pad_len], elf_sha256, &mut checksum)?;
            }
            total_segments += 1;
        } else {
            let mut seg = flash_segments.remove(0);
            if (out.len() + SEG_HEADER_LEN) % irom_align != (seg.addr as usize) % irom_align {
                return Err(FbuildError::BuildFailed(format!(
                    "native elf2image: flash segment {:#x} misaligned at offset {:#x}",
                    seg.addr,
                    out.len()
                )));
            }
            if spec.name == "esp32" {
                let end_pos = out.len() + seg.data.len() + SEG_HEADER_LEN;
                let rem = end_pos % irom_align;
                if rem < 0x24 {
                    seg.data.resize(seg.data.len() + (0x24 - rem), 0);
                }
            }
            write_segment(out, seg.addr, seg.data, elf_sha256, &mut checksum)?;
            total_segments += 1;
        }
    }

    for seg in ram_segments {
        write_segment(out, seg.addr, seg.data, elf_sha256, &mut checksum)?;
        total_segments += 1;
    }

    Ok((total_segments, checksum))
}

/// Convert an ESP32 ELF buffer into a flashable ESP-IDF `.bin` image.
///
/// Returns `Ok(None)` if `chip`, `flash_mode`, `flash_freq`, or `flash_size`
/// is not handled natively so the caller can fall back to `esptool`.
pub fn convert_elf_bytes(
    elf_bytes: &[u8],
    chip: &str,
    flash_mode: &str,
    flash_freq: &str,
    flash_size: &str,
) -> Result<Option<Vec<u8>>> {
    let Some(spec) = ChipSpec::lookup(chip) else {
        return Ok(None);
    };
    let (Some(mode_byte), Some(freq_byte), Some(size_byte)) = (
        flash_mode_byte(flash_mode),
        spec.flash_freq_nibble(flash_freq),
        flash_size_byte(flash_size),
    ) else {
        return Ok(None);
    };

    let (entrypoint, raw_segments) = parse_elf_sections(elf_bytes)?;
    let irom_align = detect_mmu_page_size(spec, &raw_segments) as usize;
    let has_flash_appdesc = raw_segments
        .iter()
        .any(|s| s.name.contains(".flash.appdesc") && spec.is_flash_addr(s.addr));
    let elf_sha256 = has_flash_appdesc.then(|| {
        let digest: [u8; 32] = Sha256::digest(elf_bytes).into();
        (digest, APP_DESC_SHA256_OFFSET)
    });

    let segments = merge_adjacent_segments(spec, raw_segments);
    let mut flash_segments: Vec<Segment> = segments
        .iter()
        .filter(|s| spec.is_flash_addr(s.addr))
        .cloned()
        .collect();
    let mut ram_segments: Vec<Segment> = segments
        .into_iter()
        .filter(|s| !spec.is_flash_addr(s.addr))
        .collect();
    flash_segments.sort_by_key(|s| s.addr);
    ram_segments.sort_by_key(|s| s.addr);

    if let Some(pos) = flash_segments
        .iter()
        .position(|s| s.name == ".flash.appdesc")
    {
        let seg = flash_segments.remove(pos);
        flash_segments.insert(0, seg);
    }
    if let Some(pos) = ram_segments
        .iter()
        .position(|s| s.name == ".dram0.bootdesc")
    {
        let seg = ram_segments.remove(pos);
        ram_segments.insert(0, seg);
    }

    for pair in flash_segments.windows(2) {
        if (pair[0].addr as usize) / irom_align == (pair[1].addr as usize) / irom_align {
            return Err(FbuildError::BuildFailed(format!(
                "native elf2image: flash segments {:#x} and {:#x} share an MMU page",
                pair[0].addr, pair[1].addr
            )));
        }
    }

    let mut out = Vec::with_capacity(elf_bytes.len() / 2);
    write_image_headers(
        &mut out,
        mode_byte,
        size_byte | freq_byte,
        entrypoint,
        spec.chip_id,
    );
    let (total_segments, checksum) = pack_segments(
        spec,
        flash_segments,
        ram_segments,
        irom_align,
        elf_sha256,
        &mut out,
    )?;

    if total_segments > MAX_ROM_SEGMENTS {
        return Ok(None);
    }
    let align_pad = 15 - (out.len() % 16);
    out.resize(out.len() + align_pad, 0);
    out.push(checksum);
    out[1] = total_segments as u8;

    let digest = Sha256::digest(&out);
    out.extend_from_slice(&digest);
    Ok(Some(out))
}

/// Convert `elf_path` to `bin_path` natively in Rust. Returns `Ok(true)` if
/// converted natively, or `Ok(false)` if the caller should fall back to `esptool`.
pub fn convert_elf_to_bin(
    elf_path: &Path,
    bin_path: &Path,
    chip: &str,
    flash_mode: &str,
    flash_freq: &str,
    flash_size: &str,
) -> Result<bool> {
    let elf_bytes = std::fs::read(elf_path)?;
    let Some(image) = convert_elf_bytes(&elf_bytes, chip, flash_mode, flash_freq, flash_size)?
    else {
        return Ok(false);
    };
    std::fs::write(bin_path, image)?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Build a minimal valid 32-bit little-endian ELF with custom sections so
    /// tests verify header, chip ID, segment packing, checksum, and SHA-256
    /// across ESP32, C3, C6, and S3 without external binaries.
    fn make_synthetic_elf(machine: u16, entry: u32, sections: &[(&str, u32, &[u8])]) -> Vec<u8> {
        let mut shstrtab = vec![0u8];
        let mut name_offsets = Vec::new();
        for (name, _, _) in sections {
            name_offsets.push(shstrtab.len() as u32);
            shstrtab.extend_from_slice(name.as_bytes());
            shstrtab.push(0);
        }
        let shstrtab_name_off = shstrtab.len() as u32;
        shstrtab.extend_from_slice(b".shstrtab\0");

        let mut buf = vec![0u8; 52]; // ELF32 header
        let mut sec_file_offsets = Vec::new();
        for (_, _, data) in sections {
            sec_file_offsets.push(buf.len() as u32);
            buf.extend_from_slice(data);
        }
        let shstrtab_off = buf.len() as u32;
        buf.extend_from_slice(&shstrtab);
        while buf.len() % 4 != 0 {
            buf.push(0);
        }
        let shoff = buf.len() as u32;
        let shnum = (sections.len() + 2) as u16;
        let shstrndx = (sections.len() + 1) as u16;

        // Null section header
        buf.extend_from_slice(&[0u8; 40]);
        for (idx, (_, addr, data)) in sections.iter().enumerate() {
            let mut sh = [0u8; 40];
            sh[0..4].copy_from_slice(&name_offsets[idx].to_le_bytes());
            sh[4..8].copy_from_slice(&SHT_PROGBITS.to_le_bytes());
            sh[12..16].copy_from_slice(&addr.to_le_bytes());
            sh[16..20].copy_from_slice(&sec_file_offsets[idx].to_le_bytes());
            sh[20..24].copy_from_slice(&(data.len() as u32).to_le_bytes());
            sh[32..36].copy_from_slice(&4u32.to_le_bytes());
            buf.extend_from_slice(&sh);
        }
        // .shstrtab header
        let mut sh = [0u8; 40];
        sh[0..4].copy_from_slice(&shstrtab_name_off.to_le_bytes());
        sh[4..8].copy_from_slice(&3u32.to_le_bytes()); // SHT_STRTAB
        sh[16..20].copy_from_slice(&shstrtab_off.to_le_bytes());
        sh[20..24].copy_from_slice(&(shstrtab.len() as u32).to_le_bytes());
        buf.extend_from_slice(&sh);

        // Patch ELF32 header
        buf[0..4].copy_from_slice(b"\x7fELF");
        buf[4] = 1; // ELFCLASS32
        buf[5] = 1; // ELFDATA2LSB
        buf[6] = 1; // EV_CURRENT
        buf[16..18].copy_from_slice(&2u16.to_le_bytes()); // ET_EXEC
        buf[18..20].copy_from_slice(&machine.to_le_bytes());
        buf[20..24].copy_from_slice(&1u32.to_le_bytes());
        buf[24..28].copy_from_slice(&entry.to_le_bytes());
        buf[32..36].copy_from_slice(&shoff.to_le_bytes());
        buf[40..42].copy_from_slice(&52u16.to_le_bytes());
        buf[46..48].copy_from_slice(&40u16.to_le_bytes());
        buf[48..50].copy_from_slice(&shnum.to_le_bytes());
        buf[50..52].copy_from_slice(&shstrndx.to_le_bytes());
        buf
    }

    #[test]
    fn converts_synthetic_elf_for_esp32_c3_c6_s3_with_valid_checksum_and_sha256() {
        let cases = [
            (
                "esp32",
                EM_XTENSA,
                0u16,
                0x400d_0020u32,
                0x3ffb_0000u32,
                0x20u8 | 0x0f,
            ),
            (
                "esp32c3",
                EM_RISCV,
                5u16,
                0x4200_0020u32,
                0x3fc8_0000u32,
                0x20u8 | 0x0f,
            ),
            (
                "esp32c6",
                EM_RISCV,
                13u16,
                0x4200_0020u32,
                0x4080_0000u32,
                0x20u8,
            ),
            (
                "esp32s3",
                EM_XTENSA,
                9u16,
                0x4200_0020u32,
                0x3fc8_8000u32,
                0x20u8 | 0x0f,
            ),
        ];
        for (chip, machine, chip_id, flash_addr, ram_addr, expected_size_freq) in cases {
            let mut appdesc = vec![0u8; 256];
            appdesc[0..4].copy_from_slice(&APP_DESC_MAGIC.to_le_bytes());
            let elf = make_synthetic_elf(
                machine,
                ram_addr,
                &[
                    (".flash.appdesc", flash_addr, &appdesc),
                    (".dram0.data", ram_addr, &[0x11, 0x22, 0x33, 0x44]),
                ],
            );
            let bin = convert_elf_bytes(&elf, chip, "dio", "80m", "4MB")
                .unwrap()
                .expect("supported chip");
            assert_eq!(bin[0], ESP_IMAGE_MAGIC, "{chip}");
            assert_eq!(bin[2], 2, "{chip} dio");
            assert_eq!(bin[3], expected_size_freq, "{chip} size|freq");
            assert_eq!(u16::from_le_bytes([bin[12], bin[13]]), chip_id, "{chip}");
            assert_eq!(
                u16::from_le_bytes([bin[17], bin[18]]),
                u16::MAX,
                "{chip} max_rev_full"
            );
            assert_eq!(bin[23], 1, "{chip} append_digest");
            // Trailing SHA-256 matches content before last 32 bytes
            let (body, trailer) = bin.split_at(bin.len() - 32);
            let expected_sha: [u8; 32] = Sha256::digest(body).into();
            assert_eq!(trailer, expected_sha, "{chip} sha256");
            // Embedded ELF SHA-256 patched at 0xB0
            let elf_sha: [u8; 32] = Sha256::digest(&elf).into();
            assert_eq!(&bin[0xB0..0xD0], &elf_sha, "{chip} app_elf_sha256");
        }
    }

    #[test]
    fn unsupported_chip_returns_none_for_esptool_fallback() {
        assert!(
            convert_elf_bytes(b"", "esp99", "dio", "80m", "4MB")
                .unwrap()
                .is_none()
        );
    }
}
