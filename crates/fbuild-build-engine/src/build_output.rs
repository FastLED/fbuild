//! Shared build output formatting for all platform orchestrators.
//!
//! Provides uniform build logging across AVR, ESP32, and Teensy platforms.
//! Each function writes formatted lines to a [`BuildLog`], which optionally
//! streams them in real-time through a channel sender.

use std::path::Path;
use std::time::Instant;

use fbuild_core::channel::UnboundedSender;
use fbuild_core::{BuildLog, MemoryRegion, SizeInfo, SymbolMap};

/// Create a [`BuildLog`], optionally wired to a real-time streaming sender.
pub fn create_build_log(sender: Option<UnboundedSender<String>>) -> BuildLog {
    match sender {
        Some(s) => BuildLog::with_sender(s),
        None => BuildLog::new(),
    }
}

/// Create a [`BuildLog`] with elapsed-time prefixes from the given epoch.
pub fn create_build_log_with_epoch(
    sender: Option<UnboundedSender<String>>,
    epoch: Instant,
) -> BuildLog {
    match sender {
        Some(s) => BuildLog::with_sender_and_epoch(s, epoch),
        None => BuildLog::with_epoch(epoch),
    }
}

/// Emit the `BUILDING <env_name>` banner.
///
/// ```text
/// ============================
/// =   BUILDING env_name   =
/// ============================
/// ```
pub fn log_build_banner(log: &mut BuildLog, env_name: &str) {
    let banner = format!("=   BUILDING {}   =", env_name);
    let border = "=".repeat(banner.len());
    log.push(border.clone());
    log.push(banner);
    log.push(border);
}

/// Emit board/MCU/frequency and memory limits.
///
/// `f_cpu` is the raw string from board config (e.g. `"16000000L"`).
/// Parses it, strips the trailing `L`, and converts to MHz.
pub fn log_board_info(
    log: &mut BuildLog,
    board_name: &str,
    mcu: &str,
    f_cpu: &str,
    max_flash: Option<u64>,
    max_ram: Option<u64>,
) {
    let f_cpu_mhz = f_cpu.trim_end_matches('L').parse::<u64>().unwrap_or(0) / 1_000_000;
    log.push(format!(
        "Board: {} / {} @ {}MHz",
        board_name,
        mcu.to_uppercase(),
        f_cpu_mhz
    ));
    if let (Some(flash), Some(ram)) = (max_flash, max_ram) {
        log.push(format!(
            "Memory: {} Flash, {} RAM",
            format_bytes(flash),
            format_bytes(ram)
        ));
    }
}

/// Emit toolchain version line (e.g. `Toolchain: avr-gcc 7.3.0`).
pub fn log_toolchain_version(log: &mut BuildLog, label: &str, version: &str) {
    log.push(format!("Toolchain: {} {}", label, version));
}

/// Emit the assembler a toolchain driver resolves (e.g.
/// `Assembler: esp32s3-gcc -> /cache/.../bin/as`).
///
/// The assembler that ran is otherwise only visible in its own failure
/// message, which names no path (FastLED/fbuild#2556).
pub fn log_toolchain_assembler(log: &mut BuildLog, label: &str, assembler: &Path) {
    log.push(format!("Assembler: {} -> {}", label, assembler.display()));
}

/// Log a single file being compiled (for sequential compilation).
pub fn log_compiling(log: &mut BuildLog, object_path: &Path) {
    log.push(format!("Compiling {}", object_path.display()));
}

/// Log a link/convert step (e.g. `"Linking firmware.elf"`, `"Building firmware.hex"`).
pub fn log_linking(log: &mut BuildLog, step_name: &str) {
    log.push(step_name.to_string());
}

/// Collect non-empty compiler warnings (stderr lines) into the build log.
pub fn collect_warnings(stderr: &str, log: &mut BuildLog) {
    let trimmed = stderr.trim();
    if !trimmed.is_empty() {
        for line in trimmed.lines() {
            log.push(line.to_string());
        }
    }
}

/// Emit size reporting with totals and percentages.
///
/// ```text
/// Flash: 5.14KB / 31.50KB (16.3%)
/// RAM:   597 bytes / 2.00KB (29.2%)
/// ```
pub fn log_size_report(log: &mut BuildLog, size: &SizeInfo) {
    log.push(format!(
        "Flash: {} / {} ({:.1}%)",
        format_bytes(size.total_flash),
        format_bytes(size.max_flash.unwrap_or(0)),
        size.flash_percent().unwrap_or(0.0),
    ));
    log.push(format!(
        "RAM:   {} / {} ({:.1}%)",
        format_bytes(size.total_ram),
        format_bytes(size.max_ram.unwrap_or(0)),
        size.ram_percent().unwrap_or(0.0),
    ));
    // A fatal overflow never reaches here (`enforce_size_limits` failed the
    // link), so this only fires for the RAM figure left as a warning.
    if let Some(msg) = size.ram_overflow() {
        log.push(format!("Warning! {msg}"));
    }
    if let Some(msg) = &size.ram_warning {
        log.push(format!("Warning: size report: {msg}"));
    }
}

/// Emit an artifact listing line with its on-disk size.
///
/// Output: `Artifact: /path/to/firmware.elf (15.20KB)`
pub fn log_artifact(log: &mut BuildLog, path: &Path) {
    let size = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    log.push(format!(
        "Artifact: {} ({})",
        path.display(),
        format_bytes(size)
    ));
}

/// Format a per-symbol memory breakdown as a multi-line string.
///
/// Used both for streaming to the build log and writing to a text file.
pub fn format_symbol_report(symbols: &SymbolMap) -> String {
    let flash_symbols: Vec<_> = symbols
        .symbols
        .iter()
        .filter(|s| s.region == MemoryRegion::Flash)
        .collect();
    let ram_symbols: Vec<_> = symbols
        .symbols
        .iter()
        .filter(|s| s.region == MemoryRegion::Ram)
        .collect();

    let mut lines = Vec::new();
    lines.push("--- Symbol Analysis ---".to_string());
    lines.push(format!(
        "Flash: {} across {} symbols",
        format_bytes(symbols.total_flash),
        flash_symbols.len()
    ));
    lines.push(format!(
        "RAM:   {} across {} symbols",
        format_bytes(symbols.total_ram),
        ram_symbols.len()
    ));
    lines.push(String::new());

    if !flash_symbols.is_empty() {
        lines.push("Top Flash consumers:".to_string());
        for sym in flash_symbols.iter().take(20) {
            lines.push(format!("  {:>8}  {}", format_bytes(sym.size), sym.name));
        }
        lines.push(String::new());
    }

    if !ram_symbols.is_empty() {
        lines.push("Top RAM consumers:".to_string());
        for sym in ram_symbols.iter().take(20) {
            lines.push(format!("  {:>8}  {}", format_bytes(sym.size), sym.name));
        }
    }

    lines.join("\n")
}

/// Emit a per-symbol memory breakdown to the build log.
pub fn log_symbol_report(log: &mut BuildLog, symbols: &SymbolMap) {
    for line in format_symbol_report(symbols).lines() {
        log.push(line.to_string());
    }
}

/// Format a byte count as a human-readable string.
///
/// Examples: `"31.50KB"`, `"2.00MB"`, `"512 bytes"`
pub fn format_bytes(bytes: u64) -> String {
    if bytes >= 1024 * 1024 * 1024 {
        format!("{:.2}GB", bytes as f64 / (1024.0 * 1024.0 * 1024.0))
    } else if bytes >= 1024 * 1024 {
        format!("{:.2}MB", bytes as f64 / (1024.0 * 1024.0))
    } else if bytes >= 1024 {
        format!("{:.2}KB", bytes as f64 / 1024.0)
    } else {
        format!("{} bytes", bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_format_bytes_bytes() {
        assert_eq!(format_bytes(0), "0 bytes");
        assert_eq!(format_bytes(512), "512 bytes");
        assert_eq!(format_bytes(1023), "1023 bytes");
    }

    #[test]
    fn test_format_bytes_kb() {
        assert_eq!(format_bytes(1024), "1.00KB");
        assert_eq!(format_bytes(32256), "31.50KB");
    }

    #[test]
    fn test_format_bytes_gb() {
        // Disk pre-flight reports free space in GB (#1750).
        assert_eq!(format_bytes(1024 * 1024 * 1024), "1.00GB");
        assert_eq!(format_bytes(40 * 1024 * 1024 * 1024), "40.00GB");
    }

    #[test]
    fn test_format_bytes_mb() {
        assert_eq!(format_bytes(1024 * 1024), "1.00MB");
        assert_eq!(format_bytes(2 * 1024 * 1024 + 512 * 1024), "2.50MB");
    }

    #[test]
    fn test_log_build_banner() {
        let mut log = BuildLog::new();
        log_build_banner(&mut log, "uno");
        let lines = log.into_lines();
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[0], lines[2]); // borders match
        assert!(lines[1].contains("BUILDING uno"));
    }

    #[test]
    fn test_log_board_info() {
        let mut log = BuildLog::new();
        log_board_info(
            &mut log,
            "Arduino Uno",
            "atmega328p",
            "16000000L",
            Some(32256),
            Some(2048),
        );
        let lines = log.into_lines();
        assert_eq!(lines.len(), 2);
        assert!(lines[0].contains("Arduino Uno / ATMEGA328P @ 16MHz"));
        assert!(lines[1].contains("31.50KB Flash"));
        assert!(lines[1].contains("2.00KB RAM"));
    }

    #[test]
    fn test_log_board_info_no_max() {
        let mut log = BuildLog::new();
        log_board_info(&mut log, "Board", "mcu", "8000000", None, None);
        let lines = log.into_lines();
        assert_eq!(lines.len(), 1); // no memory line
        assert!(lines[0].contains("@ 8MHz"));
    }

    #[test]
    fn test_log_toolchain_version() {
        let mut log = BuildLog::new();
        log_toolchain_version(&mut log, "avr-gcc", "7.3.0");
        let lines = log.into_lines();
        assert_eq!(lines, vec!["Toolchain: avr-gcc 7.3.0"]);
    }

    /// The build log must carry which assembler ran, because the assembler's
    /// own failure line names no path (FastLED/fbuild#2556).
    #[test]
    fn test_log_toolchain_assembler() {
        let mut log = BuildLog::new();
        log_toolchain_assembler(&mut log, "esp32s3-gcc", Path::new("/cache/tc/bin/as"));
        assert_eq!(
            log.into_lines(),
            vec!["Assembler: esp32s3-gcc -> /cache/tc/bin/as"]
        );
    }

    #[test]
    fn test_collect_warnings_empty() {
        let mut log = BuildLog::new();
        collect_warnings("", &mut log);
        collect_warnings("   \n  ", &mut log);
        assert!(log.is_empty());
    }

    #[test]
    fn test_collect_warnings() {
        let mut log = BuildLog::new();
        collect_warnings("warning: unused variable\nnote: see here", &mut log);
        let lines = log.into_lines();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0], "warning: unused variable");
    }

    #[test]
    fn test_log_size_report() {
        let mut log = BuildLog::new();
        let size = SizeInfo {
            text: 5000,
            data: 200,
            bss: 400,
            total_flash: 5200,
            total_ram: 600,
            max_flash: Some(32256),
            max_ram: Some(2048),
            ram_warning: None,
        };
        log_size_report(&mut log, &size);
        let lines = log.into_lines();
        assert_eq!(lines.len(), 2);
        assert!(lines[0].starts_with("Flash:"));
        assert!(lines[0].contains("5.08KB"));
        assert!(lines[0].contains("31.50KB"));
        assert!(lines[1].starts_with("RAM:"));
    }

    #[test]
    fn test_log_size_report_no_max() {
        let mut log = BuildLog::new();
        let size = SizeInfo {
            text: 1000,
            data: 100,
            bss: 200,
            total_flash: 1100,
            total_ram: 300,
            max_flash: None,
            max_ram: None,
            ram_warning: None,
        };
        log_size_report(&mut log, &size);
        let lines = log.into_lines();
        assert!(lines[0].contains("0.0%"));
    }

    /// The size warnings reach the build log the CLI shows, not only the
    /// daemon's tracing output (FastLED/fbuild#2042).
    #[test]
    fn size_report_warnings_reach_the_build_log() {
        let mut log = BuildLog::new();
        let size = SizeInfo {
            text: 1000,
            data: 2000,
            bss: 1000,
            total_flash: 3000,
            total_ram: 3000,
            max_flash: Some(32_256),
            max_ram: Some(2048),
            ram_warning: Some("no allocated RAM section (.data) in the ELF".into()),
        };
        log_size_report(&mut log, &size);
        let lines = log.into_lines();
        assert!(
            lines.iter().any(|l| l
                == "Warning! The data size (3000 bytes) is greater than maximum allowed (2048 bytes)"),
            "{lines:?}"
        );
        assert!(
            lines
                .iter()
                .any(|l| l == "Warning: size report: no allocated RAM section (.data) in the ELF"),
            "{lines:?}"
        );
    }

    #[test]
    fn test_create_build_log_no_sender() {
        let log = create_build_log(None);
        assert!(log.is_empty());
    }

    #[test]
    fn test_create_build_log_with_sender() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let mut log = create_build_log(Some(tx));
        log.push("test");
        assert_eq!(rx.try_recv().unwrap(), "test");
    }

    #[test]
    fn test_log_symbol_report() {
        use fbuild_core::{MemoryRegion, SymbolEntry, SymbolMap};

        let mut log = BuildLog::new();
        let symbols = SymbolMap {
            symbols: vec![
                SymbolEntry {
                    name: "setup".to_string(),
                    size: 5000,
                    region: MemoryRegion::Flash,
                    sym_type: 'T',
                },
                SymbolEntry {
                    name: "loop".to_string(),
                    size: 3000,
                    region: MemoryRegion::Flash,
                    sym_type: 'T',
                },
                SymbolEntry {
                    name: "leds".to_string(),
                    size: 2048,
                    region: MemoryRegion::Ram,
                    sym_type: 'B',
                },
            ],
            total_flash: 8000,
            total_ram: 2048,
        };
        log_symbol_report(&mut log, &symbols);
        let lines = log.into_lines();
        assert!(lines[0].contains("Symbol Analysis"));
        assert!(lines[1].contains("Flash:"));
        assert!(lines[1].contains("2 symbols"));
        assert!(lines[2].contains("RAM:"));
        assert!(lines[2].contains("1 symbols"));
        // Check that symbol names appear
        let all = lines.join("\n");
        assert!(all.contains("setup"));
        assert!(all.contains("loop"));
        assert!(all.contains("leds"));
    }
}
