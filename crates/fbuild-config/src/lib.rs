//! PlatformIO INI parser, board configuration, and MCU specs.
//!
//! Handles:
//! - platformio.ini parsing with environment inheritance (`extends = env:parent`)
//! - Variable substitution (`${env:parent.key}`)
//! - Board configuration from JSON
//! - MCU memory specs (flash/RAM limits)

pub mod board;
pub mod github_url;
pub mod ini_parser;
pub mod lib_source;
pub mod mcu;
pub mod pio_env;
pub mod platform_packages;
pub mod sdkconfig;
pub mod source_filter;

pub use board::{
    BoardConfig, BoardSummary, DebugToolMeta, Esp32QemuPsramConfig, ensure_board_buildable,
    search_boards,
};
pub use ini_parser::PlatformIOConfig;
pub use ini_parser::sysenv_refs;
pub use lib_source::{ClassifiedDep, LockStatus, SourceType, classify as classify_lib_dep};
pub use mcu::McuSpec;
pub use pio_env::{
    PioEnvOverrides, SUPPORTED_PIO_ENV_VARS, WARN_ONLY_PIO_ENV_VARS, scan_unsupported,
    scan_warn_only,
};
pub use platform_packages::{
    PackageOverride, ignored_version_pins, ignored_version_pins_with_resolved_packages,
    ignored_version_pins_with_resolved_platform, parse_platform_archive_url,
    parse_platform_packages_entry, parse_platform_packages_spec, parse_platform_packages_value,
};
