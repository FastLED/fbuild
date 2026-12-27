//! Renesas RA ARM linker implementation.
//!
//! Links ARM Cortex-M4 object files into firmware.elf, converts to firmware.bin,
//! and reports size using arm-none-eabi-size.

use std::path::{Path, PathBuf};

use fbuild_core::subprocess::run_command;
use fbuild_core::{BuildProfile, ElfSectionSize, Result, SizeInfo};

use super::mcu_config::RenesasMcuConfig;
use crate::linker::{LinkExtraArgs, Linker, link_cwd_for};

/// Renesas-specific linker using arm-none-eabi-gcc (link driver), ar, objcopy, size.
pub struct RenesasLinker {
    gcc_path: PathBuf,
    ar_path: PathBuf,
    objcopy_path: PathBuf,
    size_path: PathBuf,
    linker_script_path: PathBuf,
    mcu_config: RenesasMcuConfig,
    profile: BuildProfile,
    max_flash: Option<u64>,
    max_ram: Option<u64>,
    verbose: bool,
}

impl RenesasLinker {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        gcc_path: PathBuf,
        ar_path: PathBuf,
        objcopy_path: PathBuf,
        size_path: PathBuf,
        linker_script_path: PathBuf,
        mcu_config: RenesasMcuConfig,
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
            mcu_config,
            profile,
            max_flash,
            max_ram,
            verbose,
        }
    }
}

#[async_trait::async_trait]
impl Linker for RenesasLinker {
    fn link_command(
        &self,
        objects: &[PathBuf],
        archives: &[PathBuf],
        output_dir: &Path,
        extra: &LinkExtraArgs,
    ) -> Vec<String> {
        let elf_path = output_dir.join("firmware.elf");
        let mut args: Vec<String> = vec![self.gcc_path.to_string_lossy().to_string()];

        // Linker flags from config
        args.extend(self.mcu_config.linker_flags.iter().cloned());

        // Profile-specific link flags
        if let Some(profile) = self.mcu_config.get_profile(self.profile.as_dir_name()) {
            args.extend(profile.link_flags.iter().cloned());
        }
        args.extend(extra.resolved_flags());

        // Add variant directory to linker search path so INCLUDE directives
        // in fsp.ld can find memory_regions.ld
        if let Some(variant_dir) = self.linker_script_path.parent() {
            args.push(format!("-L{}", variant_dir.display()));
            // Link with libfsp.a if present in the variant's libs/ directory
            let libfsp = variant_dir.join("libs").join("libfsp.a");
            if libfsp.exists() {
                args.push("-Wl,--whole-archive".to_string());
                args.push(libfsp.to_string_lossy().to_string());
                args.push("-Wl,--no-whole-archive".to_string());
            }
        }

        args.extend([
            format!("-T{}", self.linker_script_path.display()),
            "-o".to_string(),
            elf_path.to_string_lossy().to_string(),
        ]);

        // Always emit a linker map next to firmware.elf for debugging (#305).
        let map_path = output_dir.join("firmware.map");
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
            tracing::debug!(target: "fbuild_build::linker::renesas", "link: {}", args.join(" "));
        }

        // GCC LTO temp dir for MSYS-safe paths â€” see FastLED/fbuild#261.
        let lto_env = fbuild_core::subprocess::link_env_for_build(output_dir)?;
        let env_slice: Vec<(&str, &str)> = lto_env
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();

        // Run the link in the firmware's own output directory rather than
        // inheriting the daemon's cwd (typically the user's project root):
        // arm-none-eabi-gcc hands off to collect2 / lto-wrapper, which write
        // scratch files relative to the process cwd. See FastLED/fbuild#1269
        // (and #1268, which fixed the same bug for teensy). The `-L` variant
        // dir and the `libfsp.a` path are both derived from
        // `linker_script_path`, so checking it covers them too.
        let link_cwd = link_cwd_for(
            output_dir,
            objects
                .iter()
                .chain(archives.iter())
                .chain(std::iter::once(&self.linker_script_path)),
        );

        let args_ref: Vec<&str> = args.iter().map(|s| s.as_str()).collect();
        // FastLED/fbuild#809: bound the link step at 3 min.
        let result = run_command(
            &args_ref,
            link_cwd,
            Some(&env_slice),
            Some(std::time::Duration::from_secs(180)),
        )
        .await?;

        if !result.success() {
            // Bloat-analysis recovery: `resolved_flags` asked GNU ld for
            // `--noinhibit-exec`, which writes firmware.elf even when a region
            // overflows, and only the exit status reports the overflow. Keep
            // the ELF so the bloat pipeline can measure it
            // (FastLED/fbuild#594, FastLED/fbuild#2656).
            if let Some(elf) = crate::linker::LinkerBase::over_budget_elf(extra, &elf_path) {
                tracing::warn!(
                    "bloat-analysis: arm-none-eabi-gcc returned non-zero but firmware.elf survived; \
                     proceeding with bloat measurement"
                );
                return Ok(elf);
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
        let sections = crate::elf_size::read_elf_section_sizes(elf_path)?;
        crate::elf_size::warn_if_ram_sections_missing(
            elf_path,
            &sections,
            fbuild_core::PLATFORMIO_RAM_SECTIONS,
        );
        Ok(renesas_size_info(&sections, self.max_flash, self.max_ram))
    }
}

/// Allocated Renesas RA sections with contents that are not code flash:
/// `fsp.ld` places `.id_code` in the `ID_CODE` region (0x01010018 on the
/// RA4M1), which `max_flash` does not measure and firmware.bin
/// (`-j .text -j .data`, FastLED/fbuild#2037) does not carry.
const NON_CODE_FLASH_SECTIONS: &[&str] = &[".id_code"];

/// Renesas size report: the generic section classification without
/// [`NON_CODE_FLASH_SECTIONS`], so flash matches PlatformIO renesas-ra's
/// `SIZEPROGREGEXP` (`.text|.data|.rodata|.text.align|.ARM.exidx`) on
/// ArduinoCore-renesas ELFs (FastLED/fbuild#2042). RAM is PlatformIO's
/// default `.data|.bss|.noinit` set.
fn renesas_size_info(
    sections: &[ElfSectionSize],
    max_flash: Option<u64>,
    max_ram: Option<u64>,
) -> SizeInfo {
    let code_flash: Vec<ElfSectionSize> = sections
        .iter()
        .filter(|s| !NON_CODE_FLASH_SECTIONS.contains(&s.name.as_str()))
        .cloned()
        .collect();
    SizeInfo::from_elf_sections(&code_flash, max_flash, max_ram)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::renesas::mcu_config::get_renesas_config_for_mcu;

    #[test]
    fn archives_and_libraries_share_one_group() {
        let linker = RenesasLinker::new(
            PathBuf::from("/bin/arm-none-eabi-gcc"),
            PathBuf::from("/bin/arm-none-eabi-ar"),
            PathBuf::from("/bin/arm-none-eabi-objcopy"),
            PathBuf::from("/bin/arm-none-eabi-size"),
            PathBuf::from("/renesas/ra4m1.ld"),
            get_renesas_config_for_mcu("ra4m1").unwrap(),
            BuildProfile::Release,
            Some(262144),
            Some(32768),
            false,
        );
        crate::assert_archive_group(&linker);
    }

    #[test]
    fn test_renesas_linker_creation() {
        let linker = RenesasLinker::new(
            PathBuf::from("/bin/arm-none-eabi-gcc"),
            PathBuf::from("/bin/arm-none-eabi-ar"),
            PathBuf::from("/bin/arm-none-eabi-objcopy"),
            PathBuf::from("/bin/arm-none-eabi-size"),
            PathBuf::from("/renesas/ra4m1.ld"),
            get_renesas_config_for_mcu("ra4m1").unwrap(),
            BuildProfile::Release,
            Some(262144),
            Some(32768),
            false,
        );
        assert_eq!(linker.max_flash, Some(262144));
        assert_eq!(linker.max_ram, Some(32768));
    }

    #[test]
    fn test_renesas_linker_has_linker_script() {
        let linker = RenesasLinker::new(
            PathBuf::from("/bin/arm-none-eabi-gcc"),
            PathBuf::from("/bin/arm-none-eabi-ar"),
            PathBuf::from("/bin/arm-none-eabi-objcopy"),
            PathBuf::from("/bin/arm-none-eabi-size"),
            PathBuf::from("/renesas/ra4m1.ld"),
            get_renesas_config_for_mcu("ra4m1").unwrap(),
            BuildProfile::Release,
            Some(262144),
            Some(32768),
            false,
        );
        assert!(
            linker
                .linker_script_path
                .to_string_lossy()
                .contains("ra4m1")
        );
    }

    /// FastLED/fbuild#2037: `.id_code` sits at 0x01010018, so a plain
    /// `-O binary` pads firmware.bin to ~16 MB. ArduinoCore-renesas
    /// `platform.txt` (`compiler.elf2hex.bin.flags`) copies only
    /// `.text` and `.data`; fbuild must do the same.
    #[test]
    fn test_renesas_bin_copies_only_text_and_data() {
        let config = get_renesas_config_for_mcu("ra4m1").unwrap();
        let out = crate::linker::LinkerBase::objcopy_output_path(
            Path::new("out"),
            &config.objcopy.output_format,
        );
        let args = crate::linker::LinkerBase::objcopy_args(
            Path::new("arm-none-eabi-objcopy"),
            Path::new("firmware.elf"),
            &out,
            &config.objcopy,
        );
        assert_eq!(
            &args[1..7],
            ["-O", "binary", "-j", ".text", "-j", ".data"],
            "argv: {args:?}"
        );
        assert!(out.ends_with("firmware.bin"));
    }

    /// FastLED/fbuild#2042: `readelf -S` of a real `uno_r4_minima` blink
    /// (the same ELF as `fbuild_core`'s Renesas RAM test). `.id_code` lives
    /// in the RA4M1 ID-code region at 0x01010018, outside the 256 KiB code
    /// flash `max_flash` measures and outside firmware.bin (`-j .text -j
    /// .data`). PlatformIO renesas-ra's `SIZEPROGREGEXP`
    /// (`.text|.data|.rodata|.text.align|.ARM.exidx`) gives 28_032.
    #[test]
    fn test_renesas_flash_excludes_id_code_like_platformio() {
        fn row(name: &str, size: u64, alloc: bool, contents: bool, w: bool) -> ElfSectionSize {
            ElfSectionSize {
                name: name.to_string(),
                size,
                alloc,
                has_contents: contents,
                writable: w,
                executable: name == ".text",
            }
        }
        let sections = [
            row(".text", 27_884, true, true, false),
            row(".ARM.exidx", 8, true, true, false),
            row(".fsp_dtc_vector_table", 0, false, true, true),
            row(".data", 140, true, true, true),
            row(".noinit", 28, true, false, true),
            row(".bss", 3_972, true, false, true),
            row(".heap", 8_192, true, false, true),
            row(".stack_dummy", 1_024, true, false, true),
            row(".vector_table", 256, true, false, true),
            row(".data_flash", 0, false, true, true),
            row(".id_code", 28, true, true, false),
            row(".option_setting", 0, false, true, true),
            row(".ARM.attributes", 48, false, true, false),
            row(".comment", 142, false, true, false),
        ];
        let info = renesas_size_info(&sections, Some(262_144), Some(32_768));
        assert_eq!(info.total_flash, 28_032);
        assert_eq!(info.total_ram, 4_140);
        assert_eq!(
            (info.max_flash, info.max_ram),
            (Some(262_144), Some(32_768))
        );
    }
    /// FastLED/fbuild#2656: `--bloat-analysis` keeps an over-budget ELF, which
    /// needs `-Wl,--noinhibit-exec` on this platform's argv too — it used to be
    /// pushed by the generic ARM linker alone.
    #[test]
    fn bloat_analysis_appends_noinhibit_exec_flag() {
        let linker = RenesasLinker::new(
            PathBuf::from("/bin/arm-none-eabi-gcc"),
            PathBuf::from("/bin/arm-none-eabi-ar"),
            PathBuf::from("/bin/arm-none-eabi-objcopy"),
            PathBuf::from("/bin/arm-none-eabi-size"),
            PathBuf::from("/renesas/ra4m1.ld"),
            get_renesas_config_for_mcu("ra4m1").unwrap(),
            BuildProfile::Release,
            Some(262144),
            Some(32768),
            false,
        );
        let args = linker.link_command(
            &[],
            &[],
            Path::new("out"),
            &LinkExtraArgs {
                bloat_analysis: true,
                ..Default::default()
            },
        );
        assert!(
            args.iter().any(|arg| arg == crate::linker::NOINHIBIT_EXEC),
            "{args:?}"
        );
        let args = linker.link_command(&[], &[], Path::new("out"), &LinkExtraArgs::default());
        assert!(
            !args.iter().any(|arg| arg == crate::linker::NOINHIBIT_EXEC),
            "{args:?}"
        );
    }
}
