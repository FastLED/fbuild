//! Generic ARM linker implementation.
//!
//! Links ARM Cortex-M object files into firmware.elf, converts to firmware.hex,
//! and reports size using arm-none-eabi-size. Used by STM32, RP2040, NRF52, etc.

use std::path::{Path, PathBuf};

use fbuild_core::subprocess::run_command;
use fbuild_core::{BuildProfile, Result, SizeInfo};

use super::mcu_config::ArmMcuConfig;
use crate::linker::{LinkExtraArgs, Linker, link_cwd_for};

/// Generic ARM linker using arm-none-eabi-gcc (link driver), ar, objcopy, size.
pub struct ArmLinker {
    gcc_path: PathBuf,
    ar_path: PathBuf,
    objcopy_path: PathBuf,
    size_path: PathBuf,
    linker_script_path: PathBuf,
    lib_search_dirs: Vec<PathBuf>,
    mcu_config: ArmMcuConfig,
    profile: BuildProfile,
    max_flash: Option<u64>,
    max_ram: Option<u64>,
    verbose: bool,
}

impl ArmLinker {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        gcc_path: PathBuf,
        ar_path: PathBuf,
        objcopy_path: PathBuf,
        size_path: PathBuf,
        linker_script_path: PathBuf,
        mcu_config: ArmMcuConfig,
        profile: BuildProfile,
        max_flash: Option<u64>,
        max_ram: Option<u64>,
        verbose: bool,
    ) -> Self {
        Self {
            gcc_path,
            ar_path,
            objcopy_path,
            size_path,
            linker_script_path,
            lib_search_dirs: Vec::new(),
            mcu_config,
            profile,
            max_flash,
            max_ram,
            verbose,
        }
    }

    /// Add linker search directories emitted as `-L<dir>`. Needed when the
    /// linker script uses a relative `INCLUDE` directive (ld searches `-L`
    /// paths for it), e.g. ArduinoCore-LPC8xx's `lpc845_flash.ld` which does
    /// `INCLUDE linker_scripts/gcc/lpc8xx_common.ld`.
    pub fn with_lib_search_dirs(mut self, dirs: Vec<PathBuf>) -> Self {
        self.lib_search_dirs = dirs;
        self
    }

    /// Build the full linker command line for a given link.
    ///
    /// Extracted from `link()` so unit tests can verify flag composition
    /// (e.g. `-Wl,--noinhibit-exec` for bloat-analysis mode, FastLED/fbuild#594)
    /// without invoking the actual toolchain.
    fn build_link_args(
        &self,
        objects: &[PathBuf],
        archives: &[PathBuf],
        elf_path: &Path,
        map_path: &Path,
        extra: &LinkExtraArgs,
    ) -> Vec<String> {
        let mut args: Vec<String> = vec![self.gcc_path.to_string_lossy().to_string()];

        // Linker flags from config
        args.extend(self.mcu_config.linker_flags.iter().cloned());

        // Profile-specific link flags
        if let Some(profile) = self.mcu_config.get_profile(self.profile.as_dir_name()) {
            args.extend(profile.link_flags.iter().cloned());
        }
        args.extend(extra.flags.iter().cloned());

        // Bloat-analysis mode: `-Wl,--noinhibit-exec` tells GNU ld to write
        // firmware.elf even when a memory region overflows. The link exit
        // code is still non-zero, but the ELF survives so downstream `nm` /
        // symbol analysis has something to chew on. See FastLED/fbuild#594.
        if extra.bloat_analysis {
            args.push("-Wl,--noinhibit-exec".to_string());
        }

        // Linker-script search dirs (-L). ld resolves a relative `INCLUDE`
        // in the linker script against these paths.
        for dir in &self.lib_search_dirs {
            args.push(format!("-L{}", dir.display()));
        }

        args.extend([
            format!("-T{}", self.linker_script_path.display()),
            "-o".to_string(),
            elf_path.to_string_lossy().to_string(),
        ]);

        // Always emit a linker map next to firmware.elf for debugging (#305).
        args.push(format!("-Wl,-Map={}", map_path.to_string_lossy()));

        // Sketch objects first
        for obj in objects {
            args.push(obj.to_string_lossy().to_string());
        }

        crate::linker::LinkerBase::append_archive_group(
            &mut args,
            archives,
            self.mcu_config
                .linker_libs
                .iter()
                .chain(&extra.libs)
                .cloned(),
        );

        args
    }
}

#[async_trait::async_trait]
impl Linker for ArmLinker {
    fn link_command(
        &self,
        objects: &[PathBuf],
        archives: &[PathBuf],
        output_dir: &Path,
        extra: &LinkExtraArgs,
    ) -> Vec<String> {
        let elf_path = output_dir.join("firmware.elf");
        let map_path = output_dir.join("firmware.map");
        self.build_link_args(objects, archives, &elf_path, &map_path, extra)
    }

    async fn archive(&self, objects: &[PathBuf], output: &Path) -> Result<()> {
        crate::linker::LinkerBase::archive(&self.ar_path, objects, output, "arm-none-eabi-ar").await
    }

    async fn link(
        &self,
        objects: &[PathBuf],
        archives: &[PathBuf],
        output_dir: &Path,
        extra: &LinkExtraArgs,
    ) -> Result<PathBuf> {
        std::fs::create_dir_all(output_dir)?;
        let elf_path = output_dir.join("firmware.elf");
        let args = self.link_command(objects, archives, output_dir, extra);

        if self.verbose {
            tracing::debug!(target: "fbuild_build::linker::generic_arm", "link: {}", args.join(" "));
        }

        // Run the link in the firmware's own output directory rather than
        // inheriting the daemon's cwd (typically the user's project root):
        // arm-none-eabi-gcc hands off to collect2 / lto-wrapper, which write
        // scratch files relative to the process cwd. See FastLED/fbuild#1269
        // (and #1268, which fixed the same bug for teensy).
        let link_cwd = link_cwd_for(
            output_dir,
            objects
                .iter()
                .chain(archives.iter())
                .chain(self.lib_search_dirs.iter())
                .chain(std::iter::once(&self.linker_script_path)),
        );

        // GCC LTO temp dir for MSYS-safe paths â€” see FastLED/fbuild#261.
        let lto_env = fbuild_core::subprocess::link_env_for_build(output_dir)?;
        let env_slice: Vec<(&str, &str)> = lto_env
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();

        // On Windows, use a response file to avoid command-line length limits
        // (STM32 HAL/LL wrappers produce hundreds of .o files).
        //
        // FastLED/fbuild#809: bound the link step at 3 min — large
        // STM32 HAL builds are still well inside this budget.
        let link_timeout = Some(std::time::Duration::from_secs(180));
        let result = if fbuild_core::platform::host::is_windows() && args.len() > 50 {
            let temp_dir = output_dir.join("tmp");
            std::fs::create_dir_all(&temp_dir)?;
            // FastLED/fbuild#911 — path-shape slash normalization goes
            // through `NormalizedPath::display_slash()`. Non-path args
            // (flags like `-lc`) round-trip unchanged.
            let rsp_content: Vec<String> = args[1..]
                .iter()
                .map(|a| fbuild_core::path::NormalizedPath::from(a.as_str()).display_slash())
                .collect();
            let rsp_path = fbuild_core::response_file::write_response_file(
                &rsp_content,
                &temp_dir,
                "arm_link",
            )
            .await?;
            let rsp_arg = format!("@{}", rsp_path.display());
            run_command(
                &[args[0].as_str(), &rsp_arg],
                link_cwd,
                Some(&env_slice),
                link_timeout,
            )
            .await?
        } else {
            let args_ref: Vec<&str> = args.iter().map(|s| s.as_str()).collect();
            run_command(&args_ref, link_cwd, Some(&env_slice), link_timeout).await?
        };

        if !result.success() {
            // Bloat-analysis recovery: if the user asked for noinhibit-exec
            // and an ELF actually landed on disk with non-zero size, treat
            // the link as a warning instead of a hard error so the bloat
            // pipeline can still measure per-symbol cost on over-budget
            // builds. See FastLED/fbuild#594.
            if extra.bloat_analysis {
                let elf_size = elf_path.metadata().map(|m| m.len()).unwrap_or(0);
                if elf_path.exists() && elf_size > 0 {
                    tracing::warn!(
                        "bloat-analysis: link returned non-zero but firmware.elf survived \
                         ({} bytes); proceeding with bloat measurement",
                        elf_size
                    );
                    return Ok(elf_path);
                }
            }
            return Err(fbuild_core::FbuildError::BuildFailed(format!(
                "arm-none-eabi-gcc link failed:\n{}",
                result.stderr
            )));
        }

        Ok(elf_path)
    }

    async fn convert_firmware(&self, elf_path: &Path, output_dir: &Path) -> Result<PathBuf> {
        crate::linker::LinkerBase::objcopy_firmware(
            &self.objcopy_path,
            elf_path,
            output_dir,
            &self.mcu_config.objcopy,
            "arm-none-eabi-objcopy",
        )
        .await
    }

    fn size_tool_path(&self) -> &Path {
        &self.size_path
    }

    fn ar_tool_path(&self) -> Option<&Path> {
        Some(&self.ar_path)
    }

    fn objcopy_tool_path(&self) -> Option<&Path> {
        Some(&self.objcopy_path)
    }

    fn link_driver_path(&self) -> Option<&Path> {
        Some(&self.gcc_path)
    }

    async fn report_size(&self, elf_path: &Path) -> Result<SizeInfo> {
        crate::linker::LinkerBase::report_size(elf_path, self.max_flash, self.max_ram)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_config() -> ArmMcuConfig {
        serde_json::from_str(
            r#"{
                "name": "TestARM",
                "architecture": "arm-cortex-m3",
                "compiler_flags": {
                    "common": ["-mcpu=cortex-m3", "-mthumb"],
                    "c": ["-std=gnu11"],
                    "cxx": ["-std=gnu++17"]
                },
                "linker_flags": ["-mcpu=cortex-m3", "-mthumb", "-Wl,--gc-sections"],
                "linker_libs": ["-lgcc", "-lstdc++", "-lm", "-lc"],
                "objcopy": {"output_format": "ihex", "remove_sections": [".eeprom"]},
                "profiles": {
                    "release": {"compile_flags": ["-Os"], "link_flags": ["-flto"]},
                    "quick": {"compile_flags": ["-Os"], "link_flags": []}
                },
                "defines": []
            }"#,
        )
        .unwrap()
    }

    #[test]
    fn archives_and_libraries_share_one_group() {
        let mut config = test_config();
        config.linker_libs.insert(0, "-Wl,--start-group".to_owned());
        config.linker_libs.push("-Wl,--end-group".to_owned());
        let linker = ArmLinker::new(
            PathBuf::from("/bin/arm-none-eabi-gcc"),
            PathBuf::from("/bin/arm-none-eabi-ar"),
            PathBuf::from("/bin/arm-none-eabi-objcopy"),
            PathBuf::from("/bin/arm-none-eabi-size"),
            PathBuf::from("/cores/variant/linker.ld"),
            config,
            BuildProfile::Release,
            Some(65536),
            Some(20480),
            false,
        );
        crate::assert_archive_group(&linker);
    }

    #[test]
    fn test_arm_linker_creation() {
        let linker = ArmLinker::new(
            PathBuf::from("/bin/arm-none-eabi-gcc"),
            PathBuf::from("/bin/arm-none-eabi-ar"),
            PathBuf::from("/bin/arm-none-eabi-objcopy"),
            PathBuf::from("/bin/arm-none-eabi-size"),
            PathBuf::from("/cores/variant/linker.ld"),
            test_config(),
            BuildProfile::Release,
            Some(65536),
            Some(20480),
            false,
        );
        assert_eq!(linker.max_flash, Some(65536));
        assert_eq!(linker.max_ram, Some(20480));
    }

    #[test]
    fn bloat_analysis_appends_noinhibit_exec_flag() {
        // Verify that LinkExtraArgs.bloat_analysis = true causes the linker
        // command line to include `-Wl,--noinhibit-exec` so over-budget
        // builds still produce firmware.elf for bloat analysis.
        // See FastLED/fbuild#594.
        let linker = ArmLinker::new(
            PathBuf::from("/bin/arm-none-eabi-gcc"),
            PathBuf::from("/bin/arm-none-eabi-ar"),
            PathBuf::from("/bin/arm-none-eabi-objcopy"),
            PathBuf::from("/bin/arm-none-eabi-size"),
            PathBuf::from("/cores/variant/linker.ld"),
            test_config(),
            BuildProfile::Release,
            Some(65536),
            Some(20480),
            false,
        );
        let elf = PathBuf::from("/tmp/firmware.elf");
        let map = PathBuf::from("/tmp/firmware.map");

        let with_bloat = LinkExtraArgs {
            flags: Vec::new(),
            libs: Vec::new(),
            bloat_analysis: true,
            ..Default::default()
        };
        let args_on = linker.build_link_args(&[], &[], &elf, &map, &with_bloat);
        assert!(
            args_on.iter().any(|a| a == "-Wl,--noinhibit-exec"),
            "expected -Wl,--noinhibit-exec when bloat_analysis = true; got: {:?}",
            args_on
        );

        let without_bloat = LinkExtraArgs::default();
        let args_off = linker.build_link_args(&[], &[], &elf, &map, &without_bloat);
        assert!(
            !args_off.iter().any(|a| a == "-Wl,--noinhibit-exec"),
            "did not expect -Wl,--noinhibit-exec when bloat_analysis = false; got: {:?}",
            args_off
        );
    }

    #[test]
    fn test_arm_linker_has_linker_script() {
        let linker = ArmLinker::new(
            PathBuf::from("/bin/arm-none-eabi-gcc"),
            PathBuf::from("/bin/arm-none-eabi-ar"),
            PathBuf::from("/bin/arm-none-eabi-objcopy"),
            PathBuf::from("/bin/arm-none-eabi-size"),
            PathBuf::from("/cores/variant/stm32f103.ld"),
            test_config(),
            BuildProfile::Release,
            Some(65536),
            Some(20480),
            false,
        );
        assert!(
            linker
                .linker_script_path
                .to_string_lossy()
                .contains("stm32f103")
        );
    }
}
