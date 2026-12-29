//! Scope-aware `-D`/`-U` macro filtering for framework cores, bundled
//! libraries, external/local libraries, and precompiled headers
//! (FastLED/fbuild#2734, #2738).
//!
//! Passing project-private defines from `platformio.ini` `build_flags` (or
//! `build_src_flags` for local `lib/` libraries) such as `-DPIR_PIN=7` or
//! `-DNUM_LEDS=400` verbatim into core/library compilation busts
//! `FrameworkCoreCache`, `FrameworkLibraryCache`, `lib_deps`, and `zccache`
//! keys even when zero files in those targets ever mention the macro.
//!
//! Soundness guarantee:
//! - Only plain `-D<IDENT>[=VALUE]` and `-U<IDENT>` flags are candidates for
//!   filtering; every compiler/ABI/warning/include/prefix-map flag passes
//!   through untouched.
//! - Any identifier matching an SDK/system prefix (such as `CONFIG_`, `ESP_`,
//!   `SOC_`, `ARDUINO_`, `CORE_`, `_`, `NDEBUG`, `DEBUG`, etc.) always passes
//!   through so headers outside the scanned root (e.g. ESP-IDF SDK headers)
//!   never miss a macro.
//! - Any identifier that appears anywhere as a C/C++ identifier token inside
//!   the target's source/header tree passes through untouched.
//! - If a target root cannot be read or is empty, filtering fails open and
//!   passes every flag through unchanged.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock};

use fbuild_core::path::NormalizedPath;
use sha2::{Digest, Sha256};
use walkdir::WalkDir;

use crate::flag_overlay::LanguageExtraFlags;

/// Conservative system/SDK identifier prefixes that may be checked by
/// toolchain or ESP-IDF SDK headers outside a scanned core/library directory.
const ALWAYS_KEEP_PREFIXES: &[&str] = &[
    "_",
    "ARDUINO",
    "BOARD_",
    "BLE_",
    "BT_",
    "CFG_TUSB_",
    "CHIP_",
    "CONFIG_",
    "CORE_",
    "DEBUG",
    "DISABLE_",
    "ENABLE_",
    "ESP",
    "ETH_",
    "FLASH_",
    "FREERTOS_",
    "F_CPU",
    "F_XTAL",
    "GPIO_",
    "HAVE_",
    "HTTP_",
    "I2C_",
    "I2S_",
    "IDF_",
    "LOG_",
    "LWIP_",
    "MBEDTLS_",
    "MDNS_",
    "MQTT_",
    "NDEBUG",
    "NIMBLE_",
    "NO_",
    "NVS_",
    "OTA_",
    "PORT_",
    "PSRAM_",
    "RMT_",
    "SDK_",
    "SERIAL_",
    "SOC_",
    "SPI",
    "SPIRAM_",
    "TARGET_",
    "TCPIP_",
    "TINYUSB_",
    "TLS_",
    "TUD_",
    "UART_",
    "USB_",
    "USE_",
    "WIFI_",
    "WITH_",
    "XCHAL_",
];

#[derive(Clone)]
struct CachedDirTokens {
    stat_sig: String,
    tokens: Arc<HashSet<String>>,
}

static DIR_TOKEN_CACHE: OnceLock<Mutex<HashMap<NormalizedPath, CachedDirTokens>>> = OnceLock::new();

/// Extract the macro identifier from a `-D<IDENT>[=VALUE]` or `-U<IDENT>` flag.
/// Returns `None` for any non-define/undef flag or unparseable token so callers
/// conservatively pass it through unchanged.
pub fn extract_macro_flag_ident(flag: &str) -> Option<&str> {
    let raw = flag
        .strip_prefix("-D")
        .or_else(|| flag.strip_prefix("-U"))?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let end = trimmed
        .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .unwrap_or(trimmed.len());
    if end == 0 {
        return None;
    }
    let ident = &trimmed[..end];
    let first = ident.as_bytes()[0];
    if !(first.is_ascii_alphabetic() || first == b'_') {
        return None;
    }
    // Only filter clean `-DIDENT`, `-DIDENT=...`, `-DIDENT(...)=...`, or `-UIDENT`.
    let rest = &trimmed[end..];
    if rest.is_empty() || rest.starts_with('=') || rest.starts_with('(') {
        Some(ident)
    } else {
        None
    }
}

fn is_always_kept_ident(ident: &str) -> bool {
    ALWAYS_KEEP_PREFIXES
        .iter()
        .any(|prefix| ident.starts_with(prefix))
}

fn is_c_source_or_header(path: &Path) -> bool {
    matches!(
        path.extension().and_then(|e| e.to_str()),
        Some("c" | "cc" | "cpp" | "cxx" | "s" | "S" | "h" | "hh" | "hpp" | "hxx" | "ipp" | "inl")
    )
}

fn should_skip_dir(name: &str) -> bool {
    matches!(
        name,
        ".git"
            | ".pio"
            | ".build"
            | "build"
            | "target"
            | "node_modules"
            | "examples"
            | "tests"
            | "test"
            | "docs"
            | fbuild_paths::FBUILD_DIR_NAME
    )
}

fn scan_identifiers_into(bytes: &[u8], out: &mut HashSet<String>) {
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if b.is_ascii_alphabetic() || b == b'_' {
            let start = i;
            i += 1;
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            if i - start >= 1 {
                if let Ok(token) = std::str::from_utf8(&bytes[start..i]) {
                    if !out.contains(token) {
                        out.insert(token.to_string());
                    }
                }
            }
        } else {
            i += 1;
        }
    }
}

/// Collect (and memoize) every C/C++ identifier token appearing in C/C++
/// source and header files under `root`.
pub fn dir_identifier_set(root: &Path) -> Option<Arc<HashSet<String>>> {
    if !root.is_dir() {
        return None;
    }
    let key = NormalizedPath::new(root);
    let mut files: BTreeMap<String, (NormalizedPath, u64, u128)> = BTreeMap::new();

    for entry in WalkDir::new(root)
        .follow_links(true)
        .into_iter()
        .filter_entry(|e| {
            !e.file_type().is_dir()
                || e.path() == root
                || !e.file_name().to_str().is_some_and(should_skip_dir)
        })
        .flatten()
    {
        if !entry.file_type().is_file() || !is_c_source_or_header(entry.path()) {
            continue;
        }
        let norm = NormalizedPath::new(entry.path());
        let rel = norm
            .relative_to(&key)
            .map(|r| r.display_slash())
            .unwrap_or_else(|| norm.display_slash());
        let (len, mtime) = entry
            .metadata()
            .ok()
            .map(|meta| {
                let m = meta
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map(|d| d.as_nanos())
                    .unwrap_or(0);
                (meta.len(), m)
            })
            .unwrap_or((0, 0));
        files.insert(rel, (norm, len, mtime));
    }
    if files.is_empty() {
        return None;
    }
    let mut stat_hasher = Sha256::new();
    for (rel, (_, len, mtime)) in &files {
        stat_hasher.update(rel.as_bytes());
        stat_hasher.update([0]);
        stat_hasher.update(len.to_le_bytes());
        stat_hasher.update(mtime.to_le_bytes());
    }
    let stat_sig = format!("{:x}", stat_hasher.finalize());
    let cache = DIR_TOKEN_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(guard) = cache.lock() {
        if let Some(hit) = guard.get(&key) {
            if hit.stat_sig == stat_sig {
                return Some(Arc::clone(&hit.tokens));
            }
        }
    }

    let mut tokens = HashSet::new();
    for (file, _, _) in files.values() {
        if let Ok(bytes) = std::fs::read(file.as_path()) {
            scan_identifiers_into(&bytes, &mut tokens);
        }
    }
    let tokens = Arc::new(tokens);
    if let Ok(mut guard) = cache.lock() {
        if guard.len() >= 256 {
            guard.clear();
        }
        guard.insert(
            key,
            CachedDirTokens {
                stat_sig,
                tokens: Arc::clone(&tokens),
            },
        );
    }
    Some(tokens)
}

fn extract_define_rhs(flag: &str) -> Option<&str> {
    let body = flag.strip_prefix("-D")?;
    let (_, rhs) = body.split_once('=')?;
    Some(rhs)
}

/// Filter a flag list against one or more identifier sets, returning the
/// filtered flags and the list of stripped macro names (for diagnostics).
///
/// Runs a fixed-point pass over kept `-D<IDENT>=<VALUE>` RHS tokens so
/// transitive macro chains like `-DBASE=2 -DFASTLED_CH=BASE` never drop `BASE`
/// when `FASTLED_CH` is referenced.
pub fn filter_flags_for_token_sets(
    flags: &[String],
    token_sets: &[Arc<HashSet<String>>],
) -> (Vec<String>, Vec<String>) {
    if token_sets.is_empty() {
        return (flags.to_vec(), Vec::new());
    }

    struct ParsedFlagEntry {
        start: usize,
        len: usize,
        ident: Option<String>,
        rhs: Option<String>,
    }

    let mut parsed: Vec<ParsedFlagEntry> = Vec::new();
    let mut i = 0usize;
    while i < flags.len() {
        let flag = &flags[i];
        if (flag == "-D" || flag == "-U") && i + 1 < flags.len() {
            let synthetic = format!("{flag}{}", flags[i + 1]);
            let ident = extract_macro_flag_ident(&synthetic).map(str::to_string);
            let rhs = ident
                .as_ref()
                .and_then(|_| extract_define_rhs(&synthetic).map(str::to_string));
            parsed.push(ParsedFlagEntry {
                start: i,
                len: 2,
                ident,
                rhs,
            });
            i += 2;
        } else {
            let ident = extract_macro_flag_ident(flag).map(str::to_string);
            let rhs = ident
                .as_ref()
                .and_then(|_| extract_define_rhs(flag).map(str::to_string));
            parsed.push(ParsedFlagEntry {
                start: i,
                len: 1,
                ident,
                rhs,
            });
            i += 1;
        }
    }

    // Fixed-point closure: if a kept `-D` flag references another `-D` macro in
    // its `=VALUE` RHS, keep that macro too.
    let mut transitive_refs: HashSet<String> = HashSet::new();
    let mut keep_entry = vec![false; parsed.len()];
    loop {
        let mut changed = false;
        for (idx, entry) in parsed.iter().enumerate() {
            if keep_entry[idx] {
                continue;
            }
            let should_keep = match &entry.ident {
                None => true,
                Some(ident) => {
                    is_always_kept_ident(ident)
                        || transitive_refs.contains(ident)
                        || token_sets.iter().any(|set| set.contains(ident))
                }
            };
            if should_keep {
                keep_entry[idx] = true;
                changed = true;
                if let Some(rhs) = &entry.rhs {
                    scan_identifiers_into(rhs.as_bytes(), &mut transitive_refs);
                }
            }
        }
        if !changed {
            break;
        }
    }

    let mut kept = Vec::with_capacity(flags.len());
    let mut stripped = Vec::new();
    for (idx, entry) in parsed.into_iter().enumerate() {
        if keep_entry[idx] {
            for offset in 0..entry.len {
                kept.push(flags[entry.start + offset].clone());
            }
        } else if let Some(ident) = entry.ident {
            stripped.push(ident);
        }
    }
    (kept, stripped)
}

/// Filter a [`LanguageExtraFlags`] overlay for a set of target root
/// directories (e.g. `[core_dir, variant_dir]` or `[library_dir, core_dir]`).
/// Fails open (returns an exact clone) if `roots` is empty or ANY target root
/// cannot be indexed (so an unreadable or headerless root never causes silent
/// macro stripping).
pub fn filter_overlay_for_roots(
    overlay: &LanguageExtraFlags,
    roots: &[&Path],
) -> (LanguageExtraFlags, Vec<String>) {
    if roots.is_empty() {
        return (overlay.clone(), Vec::new());
    }
    let mut token_sets = Vec::with_capacity(roots.len());
    for root in roots {
        let Some(set) = dir_identifier_set(root) else {
            return (overlay.clone(), Vec::new());
        };
        token_sets.push(set);
    }
    let (common, mut stripped) = filter_flags_for_token_sets(&overlay.common, &token_sets);
    let (c, s_c) = filter_flags_for_token_sets(&overlay.c, &token_sets);
    let (cxx, s_cxx) = filter_flags_for_token_sets(&overlay.cxx, &token_sets);
    let (asm, s_asm) = filter_flags_for_token_sets(&overlay.asm, &token_sets);
    stripped.extend(s_c);
    stripped.extend(s_cxx);
    stripped.extend(s_asm);
    stripped.sort();
    stripped.dedup();
    (
        LanguageExtraFlags {
            common,
            c,
            cxx,
            asm,
        },
        stripped,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filters_sketch_only_macros_while_keeping_referenced_and_sdk_macros() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp.path().join("Arduino.h"),
            "#ifdef CORE_DEBUG_LEVEL\n#endif\n#ifdef CUSTOM_LIB_OPT\n#endif\n",
        )
        .unwrap();

        let overlay = LanguageExtraFlags {
            common: vec![
                "-O2".to_string(),
                "-fno-exceptions".to_string(),
                "-DPIR_PIN=7".to_string(),
                "-DNUM_LEDS=400".to_string(),
                "-D".to_string(),
                "SEA_SHELL_INVITE_CODE=\"abc\"".to_string(),
                "-DCORE_DEBUG_LEVEL=5".to_string(),
                "-DARDUINO_USB_CDC_ON_BOOT=1".to_string(),
                "-DCUSTOM_LIB_OPT=1".to_string(),
            ],
            c: Vec::new(),
            cxx: vec!["-DONLY_SKETCH_CXX=1".to_string()],
            asm: Vec::new(),
        };

        let (filtered, stripped) = filter_overlay_for_roots(&overlay, &[tmp.path()]);
        assert_eq!(
            filtered.common,
            vec![
                "-O2",
                "-fno-exceptions",
                "-DCORE_DEBUG_LEVEL=5",
                "-DARDUINO_USB_CDC_ON_BOOT=1",
                "-DCUSTOM_LIB_OPT=1",
            ]
        );
        assert!(filtered.cxx.is_empty());
        assert_eq!(
            stripped,
            vec![
                "NUM_LEDS",
                "ONLY_SKETCH_CXX",
                "PIR_PIN",
                "SEA_SHELL_INVITE_CODE"
            ]
        );
    }

    #[test]
    fn changing_sketch_only_define_produces_identical_filtered_overlay() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("core.cpp"), "void init() {}\n").unwrap();

        let make = |pir: u8| LanguageExtraFlags {
            common: vec![
                "-DARDUINO_USB_MODE=1".to_string(),
                format!("-DPIR_PIN={pir}"),
                "-fno-exceptions".to_string(),
            ],
            c: Vec::new(),
            cxx: Vec::new(),
            asm: Vec::new(),
        };

        let (a, _) = filter_overlay_for_roots(&make(9), &[tmp.path()]);
        let (b, _) = filter_overlay_for_roots(&make(7), &[tmp.path()]);
        assert_eq!(a, b);
    }

    #[test]
    fn referenced_library_macro_is_kept_for_library_and_stripped_from_core() {
        let tmp = tempfile::tempdir().unwrap();
        let core = tmp.path().join("core");
        let fastled = tmp.path().join("FastLED");
        std::fs::create_dir_all(&core).unwrap();
        std::fs::create_dir_all(&fastled).unwrap();
        std::fs::write(core.join("main.cpp"), "int core_main() { return 0; }\n").unwrap();
        std::fs::write(
            fastled.join("FastLED.h"),
            "#ifndef FASTLED_RMT_MAX_CHANNELS\n#define FASTLED_RMT_MAX_CHANNELS 4\n#endif\n",
        )
        .unwrap();

        let overlay = LanguageExtraFlags {
            common: vec![
                "-DFASTLED_RMT_MAX_CHANNELS=2".to_string(),
                "-DPIR_PIN=7".to_string(),
            ],
            c: Vec::new(),
            cxx: Vec::new(),
            asm: Vec::new(),
        };

        let (core_filtered, _) = filter_overlay_for_roots(&overlay, &[core.as_path()]);
        assert!(
            core_filtered.common.is_empty(),
            "core must not see FASTLED_RMT_MAX_CHANNELS or PIR_PIN: {core_filtered:?}"
        );

        let (fastled_filtered, _) = filter_overlay_for_roots(&overlay, &[fastled.as_path()]);
        assert_eq!(
            fastled_filtered.common,
            vec!["-DFASTLED_RMT_MAX_CHANNELS=2"],
            "FastLED must keep FASTLED_RMT_MAX_CHANNELS while stripping PIR_PIN"
        );
    }

    #[test]
    fn keeps_transitive_rhs_macro_and_fails_open_when_any_root_is_unreadable() {
        let tmp = tempfile::tempdir().unwrap();
        let lib = tmp.path().join("lib");
        std::fs::create_dir_all(&lib).unwrap();
        std::fs::write(lib.join("lib.h"), "#if FASTLED_CH > 0\n#endif\n").unwrap();

        let overlay = LanguageExtraFlags {
            common: vec![
                "-DBASE=2".to_string(),
                "-DFASTLED_CH=BASE".to_string(),
                "-DPIR_PIN=7".to_string(),
            ],
            c: Vec::new(),
            cxx: Vec::new(),
            asm: Vec::new(),
        };
        let (filtered, stripped) = filter_overlay_for_roots(&overlay, &[lib.as_path()]);
        assert_eq!(filtered.common, vec!["-DBASE=2", "-DFASTLED_CH=BASE"]);
        assert_eq!(stripped, vec!["PIR_PIN"]);

        // If any root cannot be indexed, filtering must fail open completely.
        let missing = tmp.path().join("does-not-exist");
        let (fail_open, stripped_fail_open) =
            filter_overlay_for_roots(&overlay, &[lib.as_path(), missing.as_path()]);
        assert_eq!(fail_open, overlay);
        assert!(stripped_fail_open.is_empty());
    }
}
