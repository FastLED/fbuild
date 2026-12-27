//! Silicon Labs ARM linker implementation.
//!
//! Links ARM Cortex-M33 object files into firmware.elf, converts to firmware.bin,
//! and reports size using arm-none-eabi-size.

use std::path::{Path, PathBuf};

use fbuild_core::subprocess::run_command;
use fbuild_core::{BuildProfile, Result, SizeInfo};

use super::mcu_config::SilabsMcuConfig;
use crate::linker::{LinkExtraArgs, Linker, link_cwd_for};

/// Silicon Labs-specific linker using arm-none-eabi-gcc (link driver), ar, objcopy, size.
pub struct SilabsLinker {
    gcc_path: PathBuf,
    ar_path: PathBuf,
    objcopy_path: PathBuf,
    size_path: PathBuf,
    linker_script_path: PathBuf,
    precompiled_gsdk: Option<PathBuf>,
    precompiled_libs: Vec<PathBuf>,
    mcu_config: SilabsMcuConfig,
    profile: BuildProfile,
    max_flash: Option<u64>,
    max_ram: Option<u64>,
    verbose: bool,
}

impl SilabsLinker {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        gcc_path: PathBuf,
        ar_path: PathBuf,
        objcopy_path: PathBuf,
        size_path: PathBuf,
        linker_script_path: PathBuf,
        precompiled_gsdk: Option<PathBuf>,
        precompiled_libs: Vec<PathBuf>,
        mcu_config: SilabsMcuConfig,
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
            precompiled_gsdk,
            precompiled_libs,
            mcu_config,
            profile,
            max_flash,
            max_ram,
            verbose,
        }
    }
}

#[async_trait::async_trait]
impl Linker for SilabsLinker {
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

        let mut libraries = Vec::new();
        if let Some(gsdk) = &self.precompiled_gsdk {
            libraries.push("-Wl,--whole-archive".to_owned());
            libraries.push(gsdk.to_string_lossy().into_owned());
            libraries.push("-Wl,--no-whole-archive".to_owned());
        }
        libraries.extend(
            self.mcu_config
                .linker_libs
                .iter()
                .chain(&extra.libs)
                .cloned(),
        );
        libraries.extend(
            self.precompiled_libs
                .iter()
                .map(|path| path.to_string_lossy().into_owned()),
        );
        crate::linker::LinkerBase::append_archive_group(&mut args, archives, libraries);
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
            tracing::debug!(target: "fbuild_build::linker::silabs", "link: {}", args.join(" "));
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
        let mut cwd_sensitive: Vec<&Path> = vec![&self.linker_script_path];
        cwd_sensitive.extend(objects.iter().map(|p| p.as_path()));
        cwd_sensitive.extend(archives.iter().map(|p| p.as_path()));
        cwd_sensitive.extend(self.precompiled_libs.iter().map(|p| p.as_path()));
        if let Some(gsdk) = &self.precompiled_gsdk {
            cwd_sensitive.push(gsdk);
        }
        let link_cwd = link_cwd_for(output_dir, &cwd_sensitive);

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
    use crate::silabs::mcu_config::get_silabs_config_for_mcu;

    #[test]
    fn archives_and_libraries_share_one_group() {
        let linker = SilabsLinker::new(
            PathBuf::from("/bin/arm-none-eabi-gcc"),
            PathBuf::from("/bin/arm-none-eabi-ar"),
            PathBuf::from("/bin/arm-none-eabi-objcopy"),
            PathBuf::from("/bin/arm-none-eabi-size"),
            PathBuf::from("/silabs/efr32mg24.ld"),
            Some(PathBuf::from("libgsdk.a")),
            vec![PathBuf::from("libprecompiled.a")],
            get_silabs_config_for_mcu("efr32mg24").unwrap(),
            BuildProfile::Release,
            Some(1572864),
            Some(262144),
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
        for input in ["lib_a.a", "lib_b.a", "-lm", "libprecompiled.a"] {
            assert!(
                args[start + 1..end].iter().any(|arg| arg == input),
                "{args:?}"
            );
        }
        assert!(args.windows(3).any(|window| {
            window == ["-Wl,--whole-archive", "libgsdk.a", "-Wl,--no-whole-archive"]
        }));
    }

    #[test]
    fn test_silabs_linker_creation() {
        let linker = SilabsLinker::new(
            PathBuf::from("/bin/arm-none-eabi-gcc"),
            PathBuf::from("/bin/arm-none-eabi-ar"),
            PathBuf::from("/bin/arm-none-eabi-objcopy"),
            PathBuf::from("/bin/arm-none-eabi-size"),
            PathBuf::from("/silabs/efr32mg24.ld"),
            None,
            Vec::new(),
            get_silabs_config_for_mcu("efr32mg24").unwrap(),
            BuildProfile::Release,
            Some(1572864),
            Some(262144),
            false,
        );
        assert_eq!(linker.max_flash, Some(1572864));
        assert_eq!(linker.max_ram, Some(262144));
    }

    #[test]
    fn test_silabs_linker_has_linker_script() {
        let linker = SilabsLinker::new(
            PathBuf::from("/bin/arm-none-eabi-gcc"),
            PathBuf::from("/bin/arm-none-eabi-ar"),
            PathBuf::from("/bin/arm-none-eabi-objcopy"),
            PathBuf::from("/bin/arm-none-eabi-size"),
            PathBuf::from("/silabs/efr32mg24.ld"),
            None,
            Vec::new(),
            get_silabs_config_for_mcu("efr32mg24").unwrap(),
            BuildProfile::Release,
            Some(1572864),
            Some(262144),
            false,
        );
        assert!(
            linker
                .linker_script_path
                .to_string_lossy()
                .contains("efr32mg24")
        );
    }
    /// FastLED/fbuild#2656: `--bloat-analysis` keeps an over-budget ELF, which
    /// needs `-Wl,--noinhibit-exec` on this platform's argv too — it used to be
    /// pushed by the generic ARM linker alone.
    #[test]
    fn bloat_analysis_appends_noinhibit_exec_flag() {
        let linker = SilabsLinker::new(
            PathBuf::from("/bin/arm-none-eabi-gcc"),
            PathBuf::from("/bin/arm-none-eabi-ar"),
            PathBuf::from("/bin/arm-none-eabi-objcopy"),
            PathBuf::from("/bin/arm-none-eabi-size"),
            PathBuf::from("/silabs/efr32mg24.ld"),
            None,
            Vec::new(),
            get_silabs_config_for_mcu("efr32mg24").unwrap(),
            BuildProfile::Release,
            Some(1572864),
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
