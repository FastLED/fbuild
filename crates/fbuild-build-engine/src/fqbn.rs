//! Arduino FQBN resolution against an installed Arduino data directory
//! (FastLED/fbuild#1298).
//!
//! An **FQBN** (`Fully Qualified Board Name`) is the Arduino IDE's board
//! identity: `vendor:architecture:board[:menu=value,menu=value]`, e.g.
//! `Seeeduino:mbed:xiaonRF52840Plus` or `arduino:avr:uno:cpu=atmega328p`.
//! PlatformIO board ids cannot express it: a vendor core the PlatformIO
//! registry does not carry (Seeed's `Seeeduino:mbed@2.9.3` is the motivating
//! slice) has no PlatformIO board JSON at all, so `board = <fqbn>` is rejected
//! before board resolution.
//!
//! This module is the **additive** input, never a reinterpretation of an
//! existing PlatformIO board id: nothing here runs unless a caller has an FQBN
//! in hand. It does three things, in the order the Arduino builder does them:
//!
//! 1. [`Fqbn::parse`] turns the string into a typed identity. Every rejection
//!    names the raw input and the offending field.
//! 2. [`ArduinoPackage::locate`] maps the identity onto
//!    `<data_dir>/packages/<vendor>/hardware/<architecture>/<version>` — the
//!    directory an Arduino package index installs into — and refuses an
//!    ambiguous version instead of picking one.
//! 3. [`resolve`] reads that package's `boards.txt` (applying the FQBN's menu
//!    selections through the same helper the PlatformIO path uses,
//!    [`crate::arduino_props::load_board_props_with_menu_overrides`]) and its
//!    `platform.txt`, and hands back the normalized board properties plus the
//!    raw platform properties.
//!
//! What it deliberately does **not** do, and why:
//!
//! - **No index download / install.** The first cell consumes packages that are
//!   already installed, because installing one owns a cache layout, a checksum
//!   policy and offline behaviour (see `docs/design/fqbn-resolution.md`).
//! - **No recipe evaluation.** `platform.txt` recipes are returned verbatim;
//!   `{build.*}`/`{runtime.tools.*}` expansion and the mapping of a recipe onto
//!   a native orchestrator is the follow-up cell.
//! - **No recipe evaluation or orchestrator implementation.** This crate never
//!   references a platform module (`ENGINE→PLATFORM = 0`). [`ResolvedFqbn::platform`]
//!   *claims* the one orchestrator the package's own `build.mcu` names, by
//!   asking the bundled board database's owner of that mapping
//!   ([`fbuild_config::BoardConfig::platform`]) — see "Mapping onto native
//!   orchestrators" in `docs/design/fqbn-resolution.md`. A vendor core may name
//!   its MCU by ARM core (`cortex-m4`), as Seeed's does; that claims nothing and
//!   is refused with the identity named instead of guessed.

use std::collections::HashMap;
use std::fmt;
use std::path::Path;

use fbuild_config::BoardConfig;
use fbuild_core::path::NormalizedPath;
use fbuild_core::{FbuildError, Platform, Result};

/// Directory under an Arduino data dir that holds installed packages.
const PACKAGES_DIR: &str = "packages";
/// Directory between an architecture and its installed versions.
const HARDWARE_DIR: &str = "hardware";
/// The board definitions of one installed package.
pub const BOARDS_TXT: &str = "boards.txt";
/// The build recipes of one installed package.
pub const PLATFORM_TXT: &str = "platform.txt";

fn config_error(message: impl Into<String>) -> FbuildError {
    FbuildError::ConfigError(message.into())
}

/// One `menu=value` selection of an FQBN.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FqbnOption {
    /// Arduino menu id, e.g. `cpu` or `usb`.
    pub menu: String,
    /// The selected option of that menu, e.g. `atmega328p`.
    pub value: String,
}

/// A parsed Arduino board identity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fqbn {
    /// Package vendor, e.g. `Seeeduino` (case matters to package paths).
    pub vendor: String,
    /// Package architecture, e.g. `mbed`.
    pub architecture: String,
    /// Board id as it appears in the package's `boards.txt`.
    pub board: String,
    /// Menu selections in the order they were written; empty when the FQBN
    /// named no menus.
    pub options: Vec<FqbnOption>,
}

impl Fqbn {
    /// Parse `vendor:architecture:board[:menu=value,...]`.
    ///
    /// Structural characters (`:`, `,`, `=`) and whitespace are refused inside
    /// every field: they cannot be represented in the form itself, so accepting
    /// them would silently change which board is resolved.
    pub fn parse(raw: &str) -> Result<Self> {
        let text = raw.trim();
        if text.is_empty() {
            return Err(config_error(
                "empty FQBN: expected `vendor:architecture:board[:menu=value,...]`",
            ));
        }
        let fields: Vec<&str> = text.splitn(4, ':').collect();
        if fields.len() < 3 {
            return Err(config_error(format!(
                "invalid FQBN `{text}`: expected at least three colon-separated fields \
                 `vendor:architecture:board`, found {}",
                fields.len()
            )));
        }
        for (label, field) in [
            ("vendor", fields[0]),
            ("architecture", fields[1]),
            ("board", fields[2]),
        ] {
            validate_field(text, label, field)?;
        }
        let options = match fields.get(3) {
            Some(raw_options) => parse_options(text, raw_options)?,
            None => Vec::new(),
        };
        Ok(Self {
            vendor: fields[0].to_string(),
            architecture: fields[1].to_string(),
            board: fields[2].to_string(),
            options,
        })
    }

    /// The canonical form: same field order, no whitespace.
    #[must_use]
    pub fn canonical(&self) -> String {
        self.to_string()
    }

    /// The menu selections as the map
    /// [`crate::arduino_props::load_board_props_with_menu_overrides`] takes.
    #[must_use]
    pub fn option_map(&self) -> HashMap<String, String> {
        self.options
            .iter()
            .map(|option| (option.menu.clone(), option.value.clone()))
            .collect()
    }

    /// The value selected for `menu`, if the FQBN named it.
    #[must_use]
    pub fn selected(&self, menu: &str) -> Option<&str> {
        self.options
            .iter()
            .find(|option| option.menu == menu)
            .map(|option| option.value.as_str())
    }
}

impl fmt::Display for Fqbn {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "{}:{}:{}",
            self.vendor, self.architecture, self.board
        )?;
        for (index, option) in self.options.iter().enumerate() {
            formatter.write_str(if index == 0 { ":" } else { "," })?;
            write!(formatter, "{}={}", option.menu, option.value)?;
        }
        Ok(())
    }
}

fn validate_field(raw: &str, label: &str, field: &str) -> Result<()> {
    if field.is_empty() {
        return Err(config_error(format!(
            "invalid FQBN `{raw}`: the {label} field is empty"
        )));
    }
    if let Some(found) = field
        .chars()
        .find(|character| character.is_whitespace() || matches!(character, ':' | ',' | '='))
    {
        return Err(config_error(format!(
            "invalid FQBN `{raw}`: the {label} field `{field}` contains `{found}`, \
             which is structural in `vendor:architecture:board[:menu=value,...]`"
        )));
    }
    Ok(())
}

fn parse_options(raw: &str, field: &str) -> Result<Vec<FqbnOption>> {
    if field.trim().is_empty() {
        return Err(config_error(format!(
            "invalid FQBN `{raw}`: trailing `:` with no menu selection; \
             write `<menu>=<value>` after it or drop the colon"
        )));
    }
    let mut options: Vec<FqbnOption> = Vec::new();
    for entry in field.split(',') {
        let entry = entry.trim();
        let Some((menu, value)) = entry.split_once('=') else {
            return Err(config_error(format!(
                "invalid FQBN `{raw}`: menu selection `{entry}` has no `=`; \
                 expected `<menu>=<value>`"
            )));
        };
        validate_field(raw, "menu", menu)?;
        validate_field(raw, "menu value", value)?;
        if let Some(previous) = options.iter().find(|option| option.menu == menu) {
            return Err(config_error(format!(
                "invalid FQBN `{raw}`: menu `{menu}` is selected twice \
                 (`{}` then `{value}`); an FQBN names each menu at most once",
                previous.value
            )));
        }
        options.push(FqbnOption {
            menu: menu.to_string(),
            value: value.to_string(),
        });
    }
    Ok(options)
}

/// One installed package: `<data_dir>/packages/<vendor>/hardware/<arch>/<version>`.
#[derive(Debug, Clone)]
pub struct ArduinoPackage {
    vendor: String,
    architecture: String,
    version: String,
    root: NormalizedPath,
}

impl ArduinoPackage {
    /// Locate the installed package an FQBN names.
    ///
    /// `version` is the explicit package version (Arduino's FQBN carries none,
    /// so the caller must — silently choosing "the newest" would make a build
    /// depend on what happened to be installed). When `version` is `None` the
    /// package resolves only if exactly one version is installed.
    pub fn locate(data_dir: &Path, fqbn: &Fqbn, version: Option<&str>) -> Result<Self> {
        let vendor_root = NormalizedPath::new(data_dir)
            .join(PACKAGES_DIR)
            .join(&fqbn.vendor);
        let hardware_root = vendor_root.join(HARDWARE_DIR).join(&fqbn.architecture);
        if !hardware_root.as_path().is_dir() {
            return Err(config_error(format!(
                "FQBN `{fqbn}`: architecture `{}` is not installed for vendor `{}` \
                 (expected {}){}",
                fqbn.architecture,
                fqbn.vendor,
                hardware_root.display_slash(),
                sibling_listing(&vendor_root.join(HARDWARE_DIR), "installed architectures")
            )));
        }
        let installed = installed_versions(&hardware_root)?;
        let version = select_version(fqbn, &hardware_root, &installed, version)?;
        Ok(Self {
            vendor: fqbn.vendor.clone(),
            architecture: fqbn.architecture.clone(),
            root: hardware_root.join(&version),
            version,
        })
    }

    /// `<data_dir>/packages/<vendor>/hardware/<arch>/<version>`.
    #[must_use]
    pub fn root(&self) -> &NormalizedPath {
        &self.root
    }

    /// Package version this identity resolved to.
    #[must_use]
    pub fn version(&self) -> &str {
        &self.version
    }

    /// Package vendor.
    #[must_use]
    pub fn vendor(&self) -> &str {
        &self.vendor
    }

    /// Package architecture.
    #[must_use]
    pub fn architecture(&self) -> &str {
        &self.architecture
    }
}

fn select_version(
    fqbn: &Fqbn,
    hardware_root: &NormalizedPath,
    installed: &[String],
    requested: Option<&str>,
) -> Result<String> {
    let available = format_versions(installed);
    if let Some(requested) = requested.map(str::trim) {
        if installed.iter().any(|version| version == requested) {
            return Ok(requested.to_string());
        }
        return Err(config_error(format!(
            "FQBN `{fqbn}`: version `{requested}` is not installed under {} ({available}); \
             install it or name an installed version",
            hardware_root.display_slash()
        )));
    }
    match installed {
        [only] => Ok(only.clone()),
        [] => Err(config_error(format!(
            "FQBN `{fqbn}`: no version of `{}:{}` is installed under {}",
            fqbn.vendor,
            fqbn.architecture,
            hardware_root.display_slash()
        ))),
        many => Err(config_error(format!(
            "FQBN `{fqbn}`: {} versions of `{}:{}` are installed under {} ({available}); \
             pass the version explicitly, because an FQBN does not carry one",
            many.len(),
            fqbn.vendor,
            fqbn.architecture,
            hardware_root.display_slash()
        ))),
    }
}

fn installed_versions(hardware_root: &NormalizedPath) -> Result<Vec<String>> {
    let mut versions = directory_names(hardware_root)?;
    versions.sort();
    Ok(versions)
}

fn directory_names(root: &NormalizedPath) -> Result<Vec<String>> {
    let entries = std::fs::read_dir(root.as_path()).map_err(|error| {
        config_error(format!("failed to read {}: {error}", root.display_slash()))
    })?;
    let mut names = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|error| {
            config_error(format!(
                "failed to read an entry of {}: {error}",
                root.display_slash()
            ))
        })?;
        if entry.path().is_dir() {
            names.push(entry.file_name().to_string_lossy().into_owned());
        }
    }
    Ok(names)
}

fn format_versions(installed: &[String]) -> String {
    if installed.is_empty() {
        return "none installed".to_string();
    }
    format!("installed: {}", installed.join(", "))
}

fn sibling_listing(root: &NormalizedPath, label: &str) -> String {
    match directory_names(root) {
        Ok(mut names) if !names.is_empty() => {
            names.sort();
            format!("; {label}: {}", names.join(", "))
        }
        _ => String::new(),
    }
}

/// A resolved FQBN: the identity, the installed package it landed in, and the
/// normalized properties that package declares.
#[derive(Debug)]
pub struct ResolvedFqbn {
    /// The identity that was resolved.
    pub fqbn: Fqbn,
    /// The installed package it landed in.
    pub package: ArduinoPackage,
    /// `<package>/boards.txt`.
    pub boards_txt: NormalizedPath,
    /// `<package>/platform.txt`.
    pub platform_txt: NormalizedPath,
    /// Board properties with the FQBN's menus applied — the same shape the
    /// platform orchestrators consume (`mcu`, `f_cpu`, `variant`, `board`, …).
    pub board_props: HashMap<String, String>,
    /// `platform.txt` verbatim: `name`, `version`, `compiler.*`, `recipe.*`,
    /// `tools.*` with `{…}` references unexpanded.
    pub platform_props: HashMap<String, String>,
}

impl ResolvedFqbn {
    /// The board properties as a [`BoardConfig`], through the existing
    /// `boards.txt` constructor.
    ///
    /// A vendor core whose `boards.txt` does not carry the fields fbuild needs
    /// fails here, with the identity in the message, rather than being silently
    /// half-mapped.
    pub fn board_config(&self) -> Result<BoardConfig> {
        BoardConfig::from_boards_txt(
            self.boards_txt.as_path(),
            &self.fqbn.board,
            &self.board_props,
        )
        .map_err(|error| {
            config_error(format!(
                "FQBN `{}` resolved to {} but its board properties are not buildable: {error}",
                self.fqbn,
                self.package.root().display_slash()
            ))
        })
    }

    /// The one native orchestrator this package claims.
    ///
    /// The rule is the bundled board database's own, not a second table: an
    /// orchestrator claims an FQBN only when the package's `build.mcu` names a
    /// **chip** that exactly one orchestrator supports.
    /// [`BoardConfig::platform`] is the owner of that mapping (`atmega328p` →
    /// `atmelavr`, `esp32*` → `espressif32`, …), so an FQBN and a PlatformIO
    /// board id naming the same chip can never disagree.
    ///
    /// A vendor core may name its MCU by ARM **core** instead of a chip:
    /// Seeed's `Seeeduino:mbed@2.9.3` declares `build.mcu=cortex-m4`, which both
    /// the nRF52 and the SAMD orchestrators could target. That is refused —
    /// naming the identity, the architecture and the core — rather than
    /// guessed; deciding otherwise needs the ruling recorded in
    /// `docs/design/fqbn-resolution.md` ("Mapping onto native orchestrators").
    pub fn platform(&self) -> Result<Platform> {
        let board = self.board_config()?;
        if let Some(platform) = board.platform() {
            return Ok(platform);
        }
        let mcu = board.mcu.as_str();
        let core_hint = if names_a_cpu_core(mcu) {
            format!(
                "; `{mcu}` is a CPU core, and more than one orchestrator can target the same \
                 core, so a package naming a core must also name the chip"
            )
        } else {
            String::new()
        };
        Err(config_error(format!(
            "FQBN `{}` resolved to architecture `{}` but claims no native orchestrator: its \
             board declares `build.mcu={mcu}`, which no orchestrator's chip rule matches{core_hint}",
            self.fqbn,
            self.package.architecture()
        )))
    }
}

/// Whether an MCU string names a CPU core/family rather than a chip.
///
/// Arduino cores for ARM parts declare `build.mcu=cortex-m0plus`, `cortex-m4`,
/// …; a RISC-V core may declare `riscv` or `rv32imac`. None of these can select
/// an orchestrator on its own — the same core name is used by several silicon
/// families with different linkers, start files and flash tooling.
fn names_a_cpu_core(mcu: &str) -> bool {
    let mcu = mcu.trim().to_ascii_lowercase();
    mcu.starts_with("cortex-")
        || mcu.starts_with("arm")
        || mcu == "riscv"
        || mcu.starts_with("rv32")
        || mcu.starts_with("rv64")
}

/// Resolve an FQBN to an installed package and its normalized properties.
///
/// Every failure names the identity and the directory or field that rejected
/// it, so an unresolvable board is actionable without opening the package.
pub fn resolve(data_dir: &Path, fqbn: &Fqbn, version: Option<&str>) -> Result<ResolvedFqbn> {
    let package = ArduinoPackage::locate(data_dir, fqbn, version)?;
    let boards_txt = package.root().join(BOARDS_TXT);
    let platform_txt = package.root().join(PLATFORM_TXT);
    let boards_content = read_required(&boards_txt, fqbn, "board definitions")?;
    let platform_content = read_required(&platform_txt, fqbn, "build recipes")?;

    let board_ids = board_ids(&boards_content);
    if !board_ids.iter().any(|known| known == &fqbn.board) {
        return Err(config_error(format!(
            "FQBN `{fqbn}`: board `{}` is not defined in {} ({} defined: {})",
            fqbn.board,
            boards_txt.display_slash(),
            board_ids.len(),
            preview(&board_ids)
        )));
    }
    validate_menu_options(&boards_content, fqbn)?;

    let board_props = crate::arduino_props::load_board_props_with_menu_overrides(
        boards_txt.as_path(),
        &fqbn.board,
        &fqbn.option_map(),
    )
    .ok_or_else(|| {
        config_error(format!(
            "FQBN `{fqbn}`: board `{}` has no properties in {}",
            fqbn.board,
            boards_txt.display_slash()
        ))
    })?;

    Ok(ResolvedFqbn {
        fqbn: fqbn.clone(),
        package,
        boards_txt,
        platform_txt,
        board_props,
        platform_props: parse_properties(&platform_content),
    })
}

fn read_required(path: &NormalizedPath, fqbn: &Fqbn, what: &str) -> Result<String> {
    std::fs::read_to_string(path.as_path()).map_err(|error| {
        config_error(format!(
            "FQBN `{fqbn}`: cannot read the package's {what} at {}: {error}",
            path.display_slash()
        ))
    })
}

/// Board ids defined by a `boards.txt`: the leading segment of every
/// `<board>.<key>=<value>` line that is not a global `menu.` declaration.
fn board_ids(content: &str) -> Vec<String> {
    let mut ids: Vec<String> = Vec::new();
    for line in content.lines() {
        let Some((key, _)) = property_line(line) else {
            continue;
        };
        let Some((board, _)) = key.split_once('.') else {
            continue;
        };
        if board == "menu" || ids.iter().any(|known| known == board) {
            continue;
        }
        ids.push(board.to_string());
    }
    ids
}

/// Split one `key=value` line, skipping blanks and `#` comments.
fn property_line(line: &str) -> Option<(&str, &str)> {
    let trimmed = line.trim();
    if trimmed.is_empty() || trimmed.starts_with('#') {
        return None;
    }
    let (key, value) = trimmed.split_once('=')?;
    Some((key.trim(), value.trim()))
}

/// `platform.txt` is a flat properties file: no sections, no continuation.
#[must_use]
pub fn parse_properties(content: &str) -> HashMap<String, String> {
    let mut props = HashMap::new();
    for line in content.lines() {
        if let Some((key, value)) = property_line(line) {
            props.insert(key.to_string(), value.to_string());
        }
    }
    props
}

fn menu_names(content: &str, board: &str) -> Vec<String> {
    let prefix = format!("{board}.menu.");
    let mut names: Vec<String> = Vec::new();
    for line in content.lines() {
        let Some((key, _)) = property_line(line) else {
            continue;
        };
        let Some(rest) = key.strip_prefix(&prefix) else {
            continue;
        };
        let Some((menu, _)) = rest.split_once('.') else {
            continue;
        };
        if !names.iter().any(|known| known == menu) {
            names.push(menu.to_string());
        }
    }
    names
}

fn menu_options(content: &str, board: &str, menu: &str) -> Vec<String> {
    let prefix = format!("{board}.menu.{menu}.");
    let mut options: Vec<String> = Vec::new();
    for line in content.lines() {
        let Some((key, _)) = property_line(line) else {
            continue;
        };
        let Some(rest) = key.strip_prefix(&prefix) else {
            continue;
        };
        let Some((option, _)) = rest.split_once('.') else {
            continue;
        };
        if !options.iter().any(|known| known == option) {
            options.push(option.to_string());
        }
    }
    options
}

fn validate_menu_options(content: &str, fqbn: &Fqbn) -> Result<()> {
    for option in &fqbn.options {
        let menus = menu_names(content, &fqbn.board);
        if !menus.iter().any(|menu| menu == &option.menu) {
            let offered = if menus.is_empty() {
                "the board declares no menus".to_string()
            } else {
                format!("available menus: {}", menus.join(", "))
            };
            return Err(config_error(format!(
                "FQBN `{fqbn}`: board `{}` has no menu `{}` ({offered})",
                fqbn.board, option.menu
            )));
        }
        let options = menu_options(content, &fqbn.board, &option.menu);
        if !options.iter().any(|known| known == &option.value) {
            return Err(config_error(format!(
                "FQBN `{fqbn}`: menu `{}` has no option `{}` (available options: {})",
                option.menu,
                option.value,
                options.join(", ")
            )));
        }
    }
    Ok(())
}

fn preview(ids: &[String]) -> String {
    const SHOWN: usize = 8;
    if ids.len() <= SHOWN {
        return ids.join(", ");
    }
    format!("{}, …", ids[..SHOWN].join(", "))
}

#[cfg(test)]
#[path = "fqbn_tests.rs"]
mod tests;
