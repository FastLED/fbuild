//! Data-driven NRF52 MCU configuration from embedded JSON.
//!
//! Nordic NRF52 boards use ARM Cortex-M4F compiler/linker flags. Board-specific
//! details (linker script, memory limits) come from `BoardConfig` at runtime.

use std::collections::HashMap;

use fbuild_core::Result;
use serde::Deserialize;

use crate::compiler::{CompilerFlags, McuConfig, ObjcopyConfig, ProfileFlags};
use crate::mcu_config::DefineEntry;

const NRF52832_JSON: &str = include_str!("configs/nrf52832.json");
const NRF52833_JSON: &str = include_str!("configs/nrf52833.json");
const NRF52840_JSON: &str = include_str!("configs/nrf52840.json");

/// Complete NRF52 MCU configuration parsed from JSON.
#[derive(Debug, Clone, Deserialize)]
pub struct Nrf52McuConfig {
    pub name: String,
    #[serde(default)]
    pub description: String,
    pub architecture: String,
    pub compiler_flags: CompilerFlags,
    pub linker_flags: Vec<String>,
    pub linker_libs: Vec<String>,
    pub objcopy: ObjcopyConfig,
    pub profiles: HashMap<String, ProfileFlags>,
    #[serde(default)]
    pub defines: Vec<DefineEntry>,
}

impl Nrf52McuConfig {
    /// Get profile flags for a given profile name.
    pub fn get_profile(&self, name: &str) -> Option<&ProfileFlags> {
        self.profiles.get(name)
    }

    /// Convert defines to a HashMap suitable for merging with board defines.
    pub fn defines_map(&self) -> HashMap<String, String> {
        let mut map = HashMap::new();
        for entry in &self.defines {
            match entry {
                DefineEntry::Simple(name) => {
                    map.insert(name.clone(), "1".to_string());
                }
                DefineEntry::KeyValue(name, value) => {
                    map.insert(name.clone(), value.clone());
                }
            }
        }
        map
    }
}

impl McuConfig for Nrf52McuConfig {
    fn compiler_flags(&self) -> &CompilerFlags {
        &self.compiler_flags
    }

    fn get_profile(&self, name: &str) -> Option<&ProfileFlags> {
        self.profiles.get(name)
    }
}

/// Load the NRF52 MCU configuration for a specific MCU.
pub fn get_nrf52_config_for_mcu(mcu: &str) -> Result<Nrf52McuConfig> {
    let mcu_lower = mcu.to_ascii_lowercase();
    let json = match mcu_lower.as_str() {
        "nrf52832" => NRF52832_JSON,
        "nrf52833" => NRF52833_JSON,
        "nrf52840" => NRF52840_JSON,
        _ => {
            return Err(fbuild_core::FbuildError::ConfigError(format!(
                "unsupported NRF52 MCU: '{}' (supported: nrf52832, nrf52833, nrf52840)",
                mcu
            )));
        }
    };
    serde_json::from_str(json).map_err(|e| {
        fbuild_core::FbuildError::ConfigError(format!(
            "failed to parse NRF52 MCU config for '{}': {}",
            mcu, e
        ))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_nrf52840_config_parses() {
        let config = get_nrf52_config_for_mcu("nrf52840").unwrap();
        assert_eq!(config.name, "NRF52840");
        assert_eq!(config.architecture, "arm-cortex-m4f");
    }

    #[test]
    fn test_compiler_flags_content() {
        let config = get_nrf52_config_for_mcu("nrf52840").unwrap();
        assert!(
            config
                .compiler_flags
                .common
                .contains(&"-mcpu=cortex-m4".to_string())
        );
        assert!(
            config
                .compiler_flags
                .common
                .contains(&"-mthumb".to_string())
        );
        assert!(
            config
                .compiler_flags
                .common
                .contains(&"-mfloat-abi=hard".to_string())
        );
        assert!(
            config
                .compiler_flags
                .common
                .contains(&"-mfpu=fpv4-sp-d16".to_string())
        );
        assert!(config.compiler_flags.c.contains(&"-std=gnu11".to_string()));
        assert!(
            config
                .compiler_flags
                .cxx
                .contains(&"-std=gnu++17".to_string())
        );
    }

    #[test]
    fn test_linker_flags() {
        let config = get_nrf52_config_for_mcu("nrf52840").unwrap();
        assert!(config.linker_flags.contains(&"-mcpu=cortex-m4".to_string()));
        assert!(
            config
                .linker_flags
                .contains(&"-Wl,--gc-sections".to_string())
        );
    }

    #[test]
    fn test_linker_libs() {
        let config = get_nrf52_config_for_mcu("nrf52840").unwrap();
        assert!(config.linker_libs.contains(&"-lgcc".to_string()));
        assert!(config.linker_libs.contains(&"-lstdc++".to_string()));
        assert!(config.linker_libs.contains(&"-lm".to_string()));
        assert!(config.linker_libs.contains(&"-lc".to_string()));
    }

    #[test]
    fn test_objcopy_config() {
        let config = get_nrf52_config_for_mcu("nrf52840").unwrap();
        assert_eq!(config.objcopy.output_format, "ihex");
    }

    #[test]
    fn test_profiles() {
        let config = get_nrf52_config_for_mcu("nrf52840").unwrap();
        let release = config.get_profile("release").unwrap();
        assert!(release.compile_flags.contains(&"-Os".to_string()));

        let quick = config.get_profile("quick").unwrap();
        assert!(quick.compile_flags.contains(&"-Os".to_string()));
        assert!(quick.link_flags.is_empty());
    }

    /// FastLED/fbuild#2016: the Adafruit nRF52 core's FreeRTOS port uses
    /// `ldr rN, =symbol` in naked functions, which fails with `offset out of
    /// range` once LTO emits the program as one unit. The core's own
    /// `platform.txt` never enables LTO, so no profile may default it on.
    #[test]
    fn no_profile_enables_lto_by_default() {
        // Every MCU with an embedded config; keep in sync with
        // `get_nrf52_config_for_mcu`.
        const SUPPORTED_MCUS: &[&str] = &["nrf52832", "nrf52833", "nrf52840"];
        for mcu in SUPPORTED_MCUS {
            let config = get_nrf52_config_for_mcu(mcu).unwrap();
            for (name, profile) in &config.profiles {
                let lto: Vec<&String> = profile
                    .compile_flags
                    .iter()
                    .chain(&profile.link_flags)
                    .filter(|flag| flag.contains("lto") || *flag == "-fuse-linker-plugin")
                    .collect();
                assert!(
                    lto.is_empty(),
                    "{mcu} profile '{name}' enables LTO: {lto:?}"
                );
            }
        }
    }

    #[test]
    fn test_nrf52_config_unsupported_mcu() {
        let result = get_nrf52_config_for_mcu("unknown_mcu");
        assert!(result.is_err());
    }

    #[test]
    fn test_nrf52_defines() {
        let config = get_nrf52_config_for_mcu("nrf52840").unwrap();
        let defines = config.defines_map();
        assert_eq!(defines.get("ARDUINO"), Some(&"10808".to_string()));
        assert_eq!(defines.get("NRF52840_XXAA"), Some(&"1".to_string()));
        assert_eq!(defines.get("USE_TINYUSB"), Some(&"1".to_string()));
        assert_eq!(defines.get("USBCON"), Some(&"1".to_string()));
        assert_eq!(defines.get("DX_CC_TEE"), Some(&"1".to_string()));
    }

    #[test]
    fn test_nrf52832_board_config_resolves() {
        let board =
            fbuild_config::BoardConfig::from_board_id("adafruit_feather_nrf52832", &HashMap::new())
                .unwrap();
        let config = get_nrf52_config_for_mcu(&board.mcu).unwrap();
        assert_eq!(config.name, "NRF52832");
        assert_eq!(config.architecture, "arm-cortex-m4f");
        assert!(
            config
                .compiler_flags
                .common
                .contains(&"-mcpu=cortex-m4".to_string())
        );
        assert!(
            config
                .compiler_flags
                .common
                .contains(&"-mfpu=fpv4-sp-d16".to_string())
        );

        let defines = config.defines_map();
        assert_eq!(defines.get("ARDUINO"), Some(&"10808".to_string()));
        assert_eq!(defines.get("NRF52832_XXAA"), Some(&"1".to_string()));
        assert_eq!(defines.get("NRF52_SERIES"), Some(&"1".to_string()));
        assert_eq!(defines.get("SOFTDEVICE_PRESENT"), Some(&"1".to_string()));
        assert_eq!(
            defines.get("ARDUINO_NRF52_ADAFRUIT"),
            Some(&"1".to_string())
        );
        assert!(!defines.contains_key("USE_TINYUSB"));
        assert!(!defines.contains_key("USBCON"));
        assert!(!defines.contains_key("DX_CC_TEE"));
        assert!(!defines.contains_key("NRF52840_XXAA"));
    }

    #[test]
    fn test_nrf52833_board_config_resolves() {
        for board_id in ["nrf52833_dk", "bbcmicrobit_v2"] {
            let board =
                fbuild_config::BoardConfig::from_board_id(board_id, &HashMap::new()).unwrap();
            let config = get_nrf52_config_for_mcu(&board.mcu).unwrap();
            assert_eq!(config.name, "NRF52833", "{board_id}");
            assert_eq!(config.architecture, "arm-cortex-m4f", "{board_id}");
            assert!(
                config
                    .compiler_flags
                    .common
                    .contains(&"-mcpu=cortex-m4".to_string()),
                "{board_id}"
            );

            let defines = config.defines_map();
            assert_eq!(defines.get("ARDUINO"), Some(&"10808".to_string()));
            assert_eq!(defines.get("NRF52833_XXAA"), Some(&"1".to_string()));
            assert_eq!(defines.get("NRF52_SERIES"), Some(&"1".to_string()));
            assert_eq!(defines.get("USE_TINYUSB"), Some(&"1".to_string()));
            assert_eq!(defines.get("USBCON"), Some(&"1".to_string()));
            assert_eq!(defines.get("SOFTDEVICE_PRESENT"), Some(&"1".to_string()));
            assert_eq!(
                defines.get("ARDUINO_NRF52_ADAFRUIT"),
                Some(&"1".to_string())
            );
            // nRF52833 does not include ARM CryptoCell CC310 (only nRF52840 does).
            assert!(!defines.contains_key("DX_CC_TEE"), "{board_id}");
            assert!(!defines.contains_key("NRF52840_XXAA"), "{board_id}");
            assert!(!defines.contains_key("NRF52832_XXAA"), "{board_id}");
        }
    }

    #[test]
    fn test_nrf52_config_case_insensitive() {
        assert_eq!(
            get_nrf52_config_for_mcu("NRF52832").unwrap().name,
            "NRF52832"
        );
        assert_eq!(
            get_nrf52_config_for_mcu("NRF52833").unwrap().name,
            "NRF52833"
        );
        assert_eq!(
            get_nrf52_config_for_mcu("NRF52840").unwrap().name,
            "NRF52840"
        );
    }
}
