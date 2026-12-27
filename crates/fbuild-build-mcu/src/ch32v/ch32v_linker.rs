//! CH32V RISC-V linker implementation.
//!
//! Links RISC-V object files into firmware.elf, converts to firmware.bin,
//! and reports size using riscv-none-elf-size.

use std::path::{Path, PathBuf};

use fbuild_core::subprocess::run_command;
use fbuild_core::{BuildProfile, Result, SizeInfo};

use super::mcu_config::Ch32vMcuConfig;
use crate::linker::{LinkExtraArgs, Linker};

/// Static RAM sections of a CH32V image: PlatformIO ch32v's
/// `SIZEDATAREGEXP`, by exact name (FastLED/fbuild#2027). Unlike the default
/// set it counts the OpenWCH `Link.ld` `.stack` section (a fixed
/// `__stack_size` block) and RAM code (`.highcode` / `.loadcode`).
pub(crate) const CH32V_RAM_SECTIONS: &[&str] = &[
    ".data",
    ".bss",
    ".noinit",
    ".loadcode",
    ".highcode",
    ".stack",
];

/// CH32V-specific linker using riscv-none-elf-gcc (link driver), ar, objcopy, size.
pub struct Ch32vLinker {
    gcc_path: PathBuf,
    ar_path: PathBuf,
    objcopy_path: PathBuf,
    size_path: PathBuf,
    linker_script_path: PathBuf,
    mcu_config: Ch32vMcuConfig,
    profile: BuildProfile,
    max_flash: Option<u64>,
    max_ram: Option<u64>,
    memory_defsyms: Vec<String>,
    verbose: bool,
    /// The CLI caller's PATH, so a bare-name objcopy spawn resolves against
    /// the caller's environment instead of the daemon's spawn-time PATH
    /// (FastLED/fbuild#1219). `None` = daemon env.
    caller_path: Option<String>,
}

impl Ch32vLinker {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        gcc_path: PathBuf,
        ar_path: PathBuf,
        objcopy_path: PathBuf,
        size_path: PathBuf,
        linker_script_path: PathBuf,
        mcu_config: Ch32vMcuConfig,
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
            memory_defsyms: Vec::new(),
            verbose,
            caller_path: None,
        }
    }

    pub fn with_memory_defsyms(mut self, flags: Vec<String>) -> Self {
        self.memory_defsyms = flags;
        self
    }

    /// Builder: forward the CLI caller's PATH to the objcopy spawn so a
    /// bare-name invocation resolves against the caller's environment
    /// (FastLED/fbuild#1219).
    pub fn with_caller_path(mut self, caller_path: Option<String>) -> Self {
        self.caller_path = caller_path;
        self
    }

    fn build_link_args(
        &self,
        objects: &[PathBuf],
        archives: &[PathBuf],
        elf_path: &Path,
        map_path: &Path,
        extra: &LinkExtraArgs,
    ) -> Vec<String> {
        let mut args: Vec<String> = vec![self.gcc_path.to_string_lossy().to_string()];

        args.extend(self.mcu_config.linker_flags.iter().cloned());
        args.extend(self.memory_defsyms.iter().cloned());

        if let Some(profile) = self.mcu_config.get_profile(self.profile.as_dir_name()) {
            args.extend(profile.link_flags.iter().cloned());
        }
        args.extend(extra.resolved_flags());

        args.extend([
            format!("-T{}", self.linker_script_path.display()),
            "-o".to_string(),
            elf_path.to_string_lossy().to_string(),
        ]);
        args.extend(crate::linker::map_attribution_flags(map_path));

        args.extend(
            objects
                .iter()
                .map(|path| path.to_string_lossy().to_string()),
        );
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
impl Linker for Ch32vLinker {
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
        crate::linker::LinkerBase::archive(&self.ar_path, objects, output, "riscv-none-elf-ar")
            .await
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
            tracing::debug!(target: "fbuild_build::linker::ch32v", "link: {}", args.join(" "));
        }

        let args_ref: Vec<&str> = args.iter().map(|s| s.as_str()).collect();
        // FastLED/fbuild#809: bound the link step at 3 min.
        let result = run_command(
            &args_ref,
            extra.project_cwd(),
            None,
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
                    "bloat-analysis: riscv-none-elf-gcc returned non-zero but firmware.elf survived; \
                     proceeding with bloat measurement"
                );
                return Ok(elf);
            }
            return Err(fbuild_core::FbuildError::BuildFailed(format!(
                "riscv-none-elf-gcc link failed:\n{}",
                result.stderr
            )));
        }

        Ok(elf_path)
    }

    async fn convert_firmware(&self, elf_path: &Path, output_dir: &Path) -> Result<PathBuf> {
        // FastLED/fbuild#1219: resolve/run objcopy under the caller's PATH.
        let env: Option<Vec<(&str, &str)>> = self.caller_path.as_deref().map(|p| vec![("PATH", p)]);
        crate::linker::LinkerBase::objcopy_firmware_with_env(
            &self.objcopy_path,
            elf_path,
            output_dir,
            &self.mcu_config.objcopy,
            "riscv-none-elf-objcopy",
            env.as_deref(),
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
        let ram = CH32V_RAM_SECTIONS;
        crate::elf_size::report_size_with_ram(elf_path, ram, self.max_flash, self.max_ram)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ch32v::mcu_config::get_ch32v_config_for_mcu;

    /// FastLED/fbuild#2027: a real CH32V003 blink (OpenWCH `Link.ld`) section
    /// table. PlatformIO ch32v counts the `.stack` block, which the flag rule
    /// also counted (writable NOBITS). The only change is the 4-byte
    /// `.init_array`: flagged writable but placed in flash, it no longer
    /// counts as RAM (1_180 -> 1_176).
    #[test]
    fn ch32v_ram_keeps_platformio_stack_block() {
        let row =
            |name: &str, size: u64, contents: bool, w: bool, x: bool| fbuild_core::ElfSectionSize {
                name: name.to_string(),
                size,
                alloc: true,
                has_contents: contents,
                writable: w,
                executable: x,
            };
        let sections = [
            row(".init", 160, true, false, true),
            row(".text", 8_576, true, false, true),
            row(".fini", 0, true, true, true),
            row(".init_array", 4, true, true, false),
            row(".data", 152, true, true, false),
            row(".bss", 576, false, true, false),
            row(".stack", 448, false, true, false),
        ];
        let info = SizeInfo::from_elf_sections_with_ram(&sections, CH32V_RAM_SECTIONS, None, None);
        assert_eq!(info.total_ram, 1_176);
        assert_eq!(info.total_flash, 160 + 8_576 + 4 + 152);
        assert_eq!(
            info.total_ram,
            SizeInfo::from_elf_sections(&sections, None, None).total_ram + 448
        );
    }

    #[test]
    fn archives_and_libraries_share_one_group() {
        let linker = Ch32vLinker::new(
            PathBuf::from("/bin/riscv-none-elf-gcc"),
            PathBuf::from("/bin/riscv-none-elf-ar"),
            PathBuf::from("/bin/riscv-none-elf-objcopy"),
            PathBuf::from("/bin/riscv-none-elf-size"),
            PathBuf::from("/ch32v/link.ld"),
            get_ch32v_config_for_mcu("ch32v003").unwrap(),
            BuildProfile::Release,
            Some(16384),
            Some(2048),
            false,
        );
        let args = linker.link_command(
            &[PathBuf::from("sketch.o")],
            &[PathBuf::from("lib_a.a"), PathBuf::from("lib_b.a")],
            Path::new("out"),
            &LinkExtraArgs::default(),
        );
        let start = "-Wl,--start-group";
        let end = "-Wl,--end-group";
        assert_eq!(args.iter().filter(|arg| *arg == start).count(), 1);
        assert_eq!(args.iter().filter(|arg| *arg == end).count(), 1);
        let start = args.iter().position(|arg| arg == start).unwrap();
        let end = args.iter().position(|arg| arg == end).unwrap();
        for input in ["lib_a.a", "lib_b.a", "-lm"] {
            assert!(
                args[start + 1..end].iter().any(|arg| arg == input),
                "{args:?}"
            );
        }
    }

    #[test]
    fn test_ch32v_linker_creation() {
        let linker = Ch32vLinker::new(
            PathBuf::from("/bin/riscv-none-elf-gcc"),
            PathBuf::from("/bin/riscv-none-elf-ar"),
            PathBuf::from("/bin/riscv-none-elf-objcopy"),
            PathBuf::from("/bin/riscv-none-elf-size"),
            PathBuf::from("/ch32v/link.ld"),
            get_ch32v_config_for_mcu("ch32v003").unwrap(),
            BuildProfile::Release,
            Some(16384),
            Some(2048),
            false,
        );
        assert_eq!(linker.max_flash, Some(16384));
        assert_eq!(linker.max_ram, Some(2048));
    }

    #[test]
    fn test_ch32v_linker_has_linker_script() {
        let linker = Ch32vLinker::new(
            PathBuf::from("/bin/riscv-none-elf-gcc"),
            PathBuf::from("/bin/riscv-none-elf-ar"),
            PathBuf::from("/bin/riscv-none-elf-objcopy"),
            PathBuf::from("/bin/riscv-none-elf-size"),
            PathBuf::from("/ch32v/link.ld"),
            get_ch32v_config_for_mcu("ch32v003").unwrap(),
            BuildProfile::Release,
            Some(16384),
            Some(2048),
            false,
        );
        assert!(
            linker
                .linker_script_path
                .to_string_lossy()
                .contains("link.ld")
        );
    }

    #[test]
    fn test_build_link_args_includes_memory_defsyms_before_script() {
        let linker = Ch32vLinker::new(
            PathBuf::from("gcc"),
            PathBuf::from("ar"),
            PathBuf::from("objcopy"),
            PathBuf::from("size"),
            PathBuf::from("link.ld"),
            get_ch32v_config_for_mcu("ch32v003").unwrap(),
            BuildProfile::Release,
            None,
            None,
            false,
        )
        .with_memory_defsyms(vec![
            "-Wl,--defsym=__FLASH_SIZE=32768".into(),
            "-Wl,--defsym=__RAM_SIZE=10240".into(),
        ]);
        let args = linker.build_link_args(
            &[],
            &[],
            Path::new("firmware.elf"),
            Path::new("firmware.map"),
            &LinkExtraArgs::default(),
        );
        let script_index = args.iter().position(|arg| arg.starts_with("-T")).unwrap();
        for flag in [
            "-Wl,--defsym=__FLASH_SIZE=32768",
            "-Wl,--defsym=__RAM_SIZE=10240",
        ] {
            let index = args.iter().position(|arg| arg == flag).unwrap();
            assert!(index < script_index);
        }
    }

    /// FastLED/fbuild#1219: `with_caller_path` must store the forwarded CLI
    /// PATH (consumed as the objcopy spawn's PATH override) and default to
    /// `None` (daemon env) when not set.
    #[test]
    fn test_with_caller_path_stores_value() {
        let make = || {
            Ch32vLinker::new(
                PathBuf::from("gcc"),
                PathBuf::from("ar"),
                PathBuf::from("objcopy"),
                PathBuf::from("size"),
                PathBuf::from("link.ld"),
                get_ch32v_config_for_mcu("ch32v003").unwrap(),
                BuildProfile::Release,
                None,
                None,
                false,
            )
        };
        assert!(make().caller_path.is_none());
        let linker = make().with_caller_path(Some("/opt/tools/bin".to_string()));
        assert_eq!(linker.caller_path.as_deref(), Some("/opt/tools/bin"));
    }

    #[test]
    fn test_build_link_args_without_memory_defsyms() {
        let linker = Ch32vLinker::new(
            PathBuf::from("gcc"),
            PathBuf::from("ar"),
            PathBuf::from("objcopy"),
            PathBuf::from("size"),
            PathBuf::from("link.ld"),
            get_ch32v_config_for_mcu("ch32v003").unwrap(),
            BuildProfile::Release,
            None,
            None,
            false,
        );
        let args = linker.build_link_args(
            &[],
            &[],
            Path::new("firmware.elf"),
            Path::new("firmware.map"),
            &LinkExtraArgs::default(),
        );
        assert!(!args.iter().any(|arg| arg.contains("--defsym")));
    }
    /// FastLED/fbuild#2656: `--bloat-analysis` keeps an over-budget ELF, which
    /// needs `-Wl,--noinhibit-exec` on this platform's argv too — it used to be
    /// pushed by the generic ARM linker alone.
    #[test]
    fn bloat_analysis_appends_noinhibit_exec_flag() {
        let linker = Ch32vLinker::new(
            PathBuf::from("gcc"),
            PathBuf::from("ar"),
            PathBuf::from("objcopy"),
            PathBuf::from("size"),
            PathBuf::from("link.ld"),
            get_ch32v_config_for_mcu("ch32v003").unwrap(),
            BuildProfile::Release,
            None,
            None,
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

    /// FastLED/fbuild#2657: the CH32V link line must ask for the Cross
    /// Reference Table next to the map, or `fbuild bloat` reports no
    /// `referenced_by` for every symbol.
    #[test]
    fn link_args_request_the_cross_reference_table() {
        let linker = Ch32vLinker::new(
            PathBuf::from("gcc"),
            PathBuf::from("ar"),
            PathBuf::from("objcopy"),
            PathBuf::from("size"),
            PathBuf::from("link.ld"),
            get_ch32v_config_for_mcu("ch32v003").unwrap(),
            BuildProfile::Release,
            None,
            None,
            false,
        );
        let args = linker.build_link_args(
            &[],
            &[],
            Path::new("firmware.elf"),
            Path::new("firmware.map"),
            &LinkExtraArgs::default(),
        );
        assert!(
            args.iter().any(|arg| arg == crate::linker::CREF_FLAG),
            "expected {}. Args: {args:?}",
            crate::linker::CREF_FLAG
        );
    }
}
