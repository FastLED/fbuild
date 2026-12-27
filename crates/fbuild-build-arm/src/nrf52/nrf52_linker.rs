//! NRF52 ARM linker implementation.
//!
//! Links ARM Cortex-M4F object files into firmware.elf, converts to firmware.hex,
//! and reports size using arm-none-eabi-size.

use std::path::{Path, PathBuf};

use fbuild_core::subprocess::run_command;
use fbuild_core::{BuildProfile, Result, SizeInfo};

use super::mcu_config::Nrf52McuConfig;
use crate::linker::{LinkExtraArgs, Linker, link_cwd_for};

/// NRF52-specific linker using arm-none-eabi-gcc (link driver), ar, objcopy, size.
pub struct Nrf52Linker {
    gcc_path: PathBuf,
    ar_path: PathBuf,
    objcopy_path: PathBuf,
    size_path: PathBuf,
    linker_script_path: PathBuf,
    linker_search_dirs: Vec<PathBuf>,
    mcu_config: Nrf52McuConfig,
    profile: BuildProfile,
    max_flash: Option<u64>,
    max_ram: Option<u64>,
    verbose: bool,
}

impl Nrf52Linker {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        gcc_path: PathBuf,
        ar_path: PathBuf,
        objcopy_path: PathBuf,
        size_path: PathBuf,
        linker_script_path: PathBuf,
        linker_search_dirs: Vec<PathBuf>,
        mcu_config: Nrf52McuConfig,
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
            linker_search_dirs,
            mcu_config,
            profile,
            max_flash,
            max_ram,
            verbose,
        }
    }
}

#[async_trait::async_trait]
impl Linker for Nrf52Linker {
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

        // The Adafruit nRF52 core's FreeRTOS port uses `ldr rN, =symbol` in
        // naked functions. With LTO's default partitioner the merged unit
        // places those literal pools farther than the 4 KB PC-relative reach
        // of the load, and the assembler fails with "offset out of range"
        // (FastLED/fbuild#2016). Per-symbol partitions keep each pool in
        // range, so LTO stays on and the link succeeds. Only add the flag
        // when LTO is actually requested and the caller did not choose a
        // partition strategy already.
        let lto_requested = args
            .iter()
            .any(|flag| flag == "-flto" || flag.starts_with("-flto="));
        let partition_chosen = args.iter().any(|flag| flag.starts_with("-flto-partition"));
        if lto_requested && !partition_chosen {
            args.push("-flto-partition=max".to_string());
        }

        // Linker search dirs (for INCLUDE directives in linker scripts)
        for dir in &self.linker_search_dirs {
            args.push(format!("-L{}", dir.display()));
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
            tracing::debug!(target: "fbuild_build::linker::nrf52", "link: {}", args.join(" "));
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
        // (and #1268, which fixed the same bug for teensy).
        let link_cwd = link_cwd_for(
            output_dir,
            objects
                .iter()
                .chain(archives.iter())
                .chain(self.linker_search_dirs.iter())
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
        crate::linker::LinkerBase::report_size(elf_path, self.max_flash, self.max_ram)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::nrf52::mcu_config::get_nrf52_config_for_mcu;

    #[test]
    fn archives_and_libraries_share_one_group() {
        let linker = test_linker();
        crate::assert_archive_group(&linker);
    }

    #[test]
    fn test_nrf52_linker_creation() {
        let linker = Nrf52Linker::new(
            PathBuf::from("/bin/arm-none-eabi-gcc"),
            PathBuf::from("/bin/arm-none-eabi-ar"),
            PathBuf::from("/bin/arm-none-eabi-objcopy"),
            PathBuf::from("/bin/arm-none-eabi-size"),
            PathBuf::from("/nrf52/nrf52840.ld"),
            vec![],
            get_nrf52_config_for_mcu("nrf52840").unwrap(),
            BuildProfile::Release,
            Some(1048576),
            Some(262144),
            false,
        );
        assert_eq!(linker.max_flash, Some(1048576));
        assert_eq!(linker.max_ram, Some(262144));
    }

    #[test]
    fn test_nrf52_linker_has_linker_script() {
        let linker = Nrf52Linker::new(
            PathBuf::from("/bin/arm-none-eabi-gcc"),
            PathBuf::from("/bin/arm-none-eabi-ar"),
            PathBuf::from("/bin/arm-none-eabi-objcopy"),
            PathBuf::from("/bin/arm-none-eabi-size"),
            PathBuf::from("/nrf52/nrf52840.ld"),
            vec![],
            get_nrf52_config_for_mcu("nrf52840").unwrap(),
            BuildProfile::Release,
            Some(1048576),
            Some(262144),
            false,
        );
        assert!(
            linker
                .linker_script_path
                .to_string_lossy()
                .contains("nrf52840")
        );
    }

    fn test_linker() -> Nrf52Linker {
        Nrf52Linker::new(
            PathBuf::from("/bin/arm-none-eabi-gcc"),
            PathBuf::from("/bin/arm-none-eabi-ar"),
            PathBuf::from("/bin/arm-none-eabi-objcopy"),
            PathBuf::from("/bin/arm-none-eabi-size"),
            PathBuf::from("/nrf52/nrf52840.ld"),
            vec![],
            get_nrf52_config_for_mcu("nrf52840").unwrap(),
            BuildProfile::Release,
            Some(1048576),
            Some(262144),
            false,
        )
    }

    fn command_with_extra(extra_flags: &[&str]) -> Vec<String> {
        let extra = LinkExtraArgs {
            flags: extra_flags.iter().map(|f| f.to_string()).collect(),
            libs: vec![],
            bloat_analysis: false,
            ..Default::default()
        };
        test_linker().link_command(&[], &[], Path::new("/tmp/out"), &extra)
    }

    /// LTO's default partitioner puts the naked FreeRTOS `ldr =symbol`
    /// literal pools out of range; the per-symbol partitioner keeps them in
    /// reach. See the comment in `link_command`.
    #[test]
    fn adds_partition_max_when_lto_is_requested() {
        let args = command_with_extra(&["-flto", "-fuse-linker-plugin"]);
        assert!(args.iter().any(|a| a == "-flto-partition=max"));
    }

    #[test]
    fn leaves_non_lto_link_alone() {
        let args = command_with_extra(&["-Os"]);
        assert!(!args.iter().any(|a| a.starts_with("-flto-partition")));
    }

    /// The wrap list reaches the real link command: a Seeed-core board must
    /// not get `--wrap=realloc`/`--wrap=calloc` (FastLED/fbuild#2425).
    #[test]
    fn seeed_core_link_drops_undefined_heap_wraps() {
        let mut config = get_nrf52_config_for_mcu("nrf52840").unwrap();
        crate::nrf52::core_select::retain_core_heap_wraps(
            &mut config.linker_flags,
            fbuild_packages::library::Nrf52Framework::Seeed,
        );
        let linker = Nrf52Linker::new(
            PathBuf::from("/bin/arm-none-eabi-gcc"),
            PathBuf::from("/bin/arm-none-eabi-ar"),
            PathBuf::from("/bin/arm-none-eabi-objcopy"),
            PathBuf::from("/bin/arm-none-eabi-size"),
            PathBuf::from("/nrf52/nrf52840.ld"),
            vec![],
            config,
            BuildProfile::Release,
            Some(1048576),
            Some(262144),
            false,
        );
        let extra = LinkExtraArgs::default();
        let args = linker.link_command(&[], &[], Path::new("/tmp/out"), &extra);
        assert!(args.iter().any(|arg| arg == "-Wl,--wrap=malloc"));
        assert!(args.iter().any(|arg| arg == "-Wl,--wrap=free"));
        assert!(
            !args.iter().any(|arg| arg == "-Wl,--wrap=realloc"),
            "realloc must not be wrapped on Seeed's core: {args:?}"
        );
        assert!(
            !args.iter().any(|arg| arg == "-Wl,--wrap=calloc"),
            "calloc must not be wrapped on Seeed's core: {args:?}"
        );
    }

    #[test]
    fn respects_an_explicit_partition_choice() {
        let args = command_with_extra(&["-flto", "-flto-partition=one"]);
        assert!(!args.iter().any(|a| a == "-flto-partition=max"));
        assert!(args.iter().any(|a| a == "-flto-partition=one"));
    }
    /// FastLED/fbuild#2656: `--bloat-analysis` keeps an over-budget ELF, which
    /// needs `-Wl,--noinhibit-exec` on this platform's argv too — it used to be
    /// pushed by the generic ARM linker alone.
    #[test]
    fn bloat_analysis_appends_noinhibit_exec_flag() {
        let linker = Nrf52Linker::new(
            PathBuf::from("/bin/arm-none-eabi-gcc"),
            PathBuf::from("/bin/arm-none-eabi-ar"),
            PathBuf::from("/bin/arm-none-eabi-objcopy"),
            PathBuf::from("/bin/arm-none-eabi-size"),
            PathBuf::from("/nrf52/nrf52840.ld"),
            vec![],
            get_nrf52_config_for_mcu("nrf52840").unwrap(),
            BuildProfile::Release,
            Some(1048576),
            Some(262144),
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
