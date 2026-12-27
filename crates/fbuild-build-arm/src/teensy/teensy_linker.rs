//! Teensy ARM linker implementation.
//!
//! Links ARM Cortex-M7 object files into firmware.elf, converts to firmware.hex,
//! and reports size using arm-none-eabi-size.

use std::path::{Path, PathBuf};

use fbuild_core::subprocess::run_command;
use fbuild_core::{BuildProfile, Result, SizeInfo};

use super::mcu_config::TeensyMcuConfig;
use crate::linker::{LinkExtraArgs, Linker, LinkerScripts, link_cwd_for};

/// Static RAM sections of a Teensy image: PlatformIO teensy's
/// `SIZEDATAREGEXP`, by exact name (FastLED/fbuild#2027). Teensy 3 adds its
/// USB/DMA buffers; on Teensy 4 `.text.itcm` is code in RAM1 (ITCM), while
/// `DMAMEM` (`.bss.dma`, RAM2) and the flash `.text.headers` are not counted.
pub(crate) const TEENSY_RAM_SECTIONS: &[&str] = &[
    ".usbdescriptortable",
    ".dmabuffers",
    ".usbbuffers",
    ".data",
    ".bss",
    ".noinit",
    ".text.itcm",
    ".text.itcm.padding",
];

/// Teensy-specific linker using arm-none-eabi-gcc (link driver), ar, objcopy, size.
pub struct TeensyLinker {
    gcc_path: PathBuf,
    ar_path: PathBuf,
    objcopy_path: PathBuf,
    size_path: PathBuf,
    linker_scripts: LinkerScripts,
    mcu_config: TeensyMcuConfig,
    profile: BuildProfile,
    max_flash: Option<u64>,
    max_ram: Option<u64>,
    /// Bare CMSIS-DSP math library name (e.g. `arm_cortexM4lf_math`) to link
    /// via `-l<name>`. Mirrors PlatformIO+Teensyduino's per-MCU auto-link of
    /// the appropriate `libarm_cortex*_math.a` so Teensy `Audio.h` FFT classes
    /// resolve at link time. See FastLED/fbuild#300.
    cmsis_dsp_lib: Option<String>,
    verbose: bool,
}

impl TeensyLinker {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        gcc_path: PathBuf,
        ar_path: PathBuf,
        objcopy_path: PathBuf,
        size_path: PathBuf,
        linker_scripts: LinkerScripts,
        mcu_config: TeensyMcuConfig,
        profile: BuildProfile,
        max_flash: Option<u64>,
        max_ram: Option<u64>,
        cmsis_dsp_lib: Option<String>,
        verbose: bool,
    ) -> Self {
        Self {
            gcc_path,
            ar_path,
            objcopy_path,
            size_path,
            linker_scripts,
            mcu_config,
            profile,
            max_flash,
            max_ram,
            cmsis_dsp_lib,
            verbose,
        }
    }

    /// Bare CMSIS-DSP library name configured for this linker, if any.
    pub fn cmsis_dsp_lib(&self) -> Option<&str> {
        self.cmsis_dsp_lib.as_deref()
    }

    /// Build the full `arm-none-eabi-gcc` link command-line for the given
    /// inputs. Exposed for unit-testing the auto-appended CMSIS-DSP lib
    /// (FastLED/fbuild#300) without spawning the real linker.
    fn build_link_args(
        &self,
        objects: &[PathBuf],
        archives: &[PathBuf],
        elf_path: &Path,
        extra: &LinkExtraArgs,
    ) -> Vec<String> {
        let mut args: Vec<String> = vec![self.gcc_path.to_string_lossy().to_string()];

        // Linker flags from config
        args.extend(self.mcu_config.linker_flags.iter().cloned());

        // Profile-specific link flags
        if let Some(profile) = self.mcu_config.get_profile(self.profile.as_dir_name()) {
            args.extend(profile.link_flags.iter().cloned());
        }
        args.extend(extra.resolved_flags());

        args.extend(self.linker_scripts.to_args());
        args.extend(["-o".to_string(), elf_path.to_string_lossy().to_string()]);

        // Always emit a linker map next to firmware.elf for debugging (#305).
        let map_path = elf_path.with_extension("map");
        args.extend(crate::linker::map_attribution_flags(&map_path));

        // Sketch objects first
        for obj in objects {
            args.push(obj.to_string_lossy().to_string());
        }

        // Rescan ordinary archives: a local/SDK member can reference an earlier
        // lib_deps/project archive. This does not retain unreferenced members.
        args.push("-Wl,--start-group".into());
        // Core objects passed directly (not archived) for LTO compatibility
        for archive in archives {
            args.push(archive.to_string_lossy().to_string());
        }

        // Linker libraries from config
        args.extend(self.mcu_config.linker_libs.iter().cloned());
        // Per-board CMSIS-DSP math library auto-link (FastLED/fbuild#300).
        // Mirrors PlatformIO+Teensyduino's behaviour: when the board defines
        // `build.cmsis_dsp_lib`, append `-l<name>` so the linker resolves
        // CMSIS-DSP symbols (`arm_cfft_*`, etc.) referenced by `Audio.h` FFT
        // classes from `libarm_cortex*_math.a` that ships in the Teensy core
        // dir (already on the search path via `-L<core_dir>`).
        if let Some(ref lib) = self.cmsis_dsp_lib {
            args.push(format!("-l{}", lib));
        }
        args.extend(extra.libs.iter().cloned());
        args.push("-Wl,--end-group".into());

        args
    }
}

#[async_trait::async_trait]
impl Linker for TeensyLinker {
    fn link_command(
        &self,
        objects: &[PathBuf],
        archives: &[PathBuf],
        output_dir: &Path,
        extra: &LinkExtraArgs,
    ) -> Vec<String> {
        self.build_link_args(objects, archives, &output_dir.join("firmware.elf"), extra)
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
            tracing::debug!(target: "fbuild_build::linker::teensy", "link: {}", args.join(" "));
        }

        // Run the link in the firmware's own output directory instead of
        // inheriting the daemon's cwd (typically the user's project root).
        // `arm-none-eabi-gcc` hands off to collect2 / lto-wrapper, which write
        // scratch files relative to the process cwd; with no cwd set those
        // landed in the user's checkout. The observed symptom was a stray
        // 0-byte file named `-r` appearing in the repo root on every clean
        // build — the same class of junk `sweep_stray_dash_files` cleans up on
        // the teensy *deploy* path, which fixed it the same way (run the tool
        // in the build dir). This completes FastLED/fbuild#261, which
        // redirected only the env-based LTO temp dir and left cwd inherited.
        //
        // Safe only when every cwd-sensitive link argument is absolute: `-o`
        // is `output_dir.join(...)`, and `-T<script>` is a bare *name*
        // resolved through the `-L` search paths, so the guard checks the
        // objects, the archives and those search dirs. `link_cwd_for` keeps
        // the old behaviour if any of them is relative, where moving cwd
        // would relocate `-o` or re-resolve an input.
        let link_cwd = link_cwd_for(
            output_dir,
            objects
                .iter()
                .chain(archives.iter())
                .chain(self.linker_scripts.search_dirs.iter()),
        );

        // Redirect GCC LTO temp files into a forward-slashed, fbuild-owned
        // dir under the build dir so MSYS `mv` doesn't collapse backslashes
        // in the recipe lines emitted by lto-wrapper. See FastLED/fbuild#261.
        let lto_env = fbuild_core::subprocess::link_env_for_build(output_dir)?;
        let env_slice: Vec<(&str, &str)> = lto_env
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();

        // On Windows, use a response file to avoid command-line length limits
        // (teensy41 produces ~500 .o files; see issue #234).
        //
        // FastLED/fbuild#809: bound the link step at 3 min — teensy41
        // links comfortably under this budget.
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
                "teensy_link",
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
        let ram = TEENSY_RAM_SECTIONS;
        crate::elf_size::report_size_with_ram(elf_path, ram, self.max_flash, self.max_ram)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::teensy::mcu_config::get_teensy_config;

    fn row(name: &str, size: u64, contents: bool, w: bool, x: bool) -> fbuild_core::ElfSectionSize {
        fbuild_core::ElfSectionSize {
            name: name.to_string(),
            size,
            alloc: true,
            has_contents: contents,
            writable: w,
            executable: x,
        }
    }

    /// FastLED/fbuild#2027: a real Teensy 4.1 (`imxrt1062_t41.ld`) section
    /// table. RAM is RAM1 as PlatformIO teensy counts it: ITCM code, `.data`
    /// and `.bss`. The flag rule gave 27_104: it counted the writable flash
    /// `.text.headers` and `DMAMEM` `.bss.dma`, and missed `.text.itcm`.
    #[test]
    fn teensy41_ram_is_platformio_ram1() {
        let sections = [
            row(".text.headers", 5_120, true, true, false),
            row(".text.code", 2_608, true, false, true),
            row(".text.progmem", 256, true, false, false),
            row(".text.itcm", 28_800, true, false, true),
            row(".fini", 4, true, false, true),
            row(".ARM.exidx", 8, true, false, false),
            row(".data", 6_848, true, true, false),
            row(".bss", 2_688, false, true, false),
            row(".bss.dma", 12_448, false, true, false),
            row(".bss.extram", 0, false, true, false),
            row(".text.csf", 3_460, true, false, false),
        ];
        let info = SizeInfo::from_elf_sections_with_ram(&sections, TEENSY_RAM_SECTIONS, None, None);
        assert_eq!(info.total_ram, 28_800 + 6_848 + 2_688);
        assert_eq!(
            info.total_flash,
            5_120 + 2_608 + 256 + 28_800 + 4 + 8 + 6_848 + 3_460
        );
    }

    /// FastLED/fbuild#2042: the allocated sections of a real Teensy 3.1
    /// (`mk20dx256.ld`) blink, from `readelf -S` of a dev-mode `--clean`
    /// build. Teensy 3 keeps its USB/DMA buffers in RAM. PlatformIO teensy's
    /// `SIZEDATAREGEXP` over `size -A` reports 160 + 444 + 864 + 272 + 1_120
    /// = 2_860 bytes of RAM for this ELF.
    #[test]
    fn teensy31_real_blink_ram_matches_platformio() {
        let sections = [
            row(".text", 6_772, true, false, true), // 0x00000000
            row(".fini", 4, true, false, true),
            row(".usbdescriptortable", 160, false, true, false), // 0x1fff8000
            row(".dmabuffers", 444, false, true, false),
            row(".usbbuffers", 864, false, true, false),
            row(".data", 272, true, true, false),
            row(".bss", 1_120, false, true, false),
        ];
        let info = SizeInfo::from_elf_sections_with_ram(&sections, TEENSY_RAM_SECTIONS, None, None);
        assert_eq!(info.total_ram, 2_860);
        assert_eq!((info.data, info.bss), (272, 160 + 444 + 864 + 1_120));
        // firmware.hex: .text + .fini + .data.
        assert_eq!(info.total_flash, 7_048);
    }

    async fn run_native(args: &[String]) {
        let borrowed: Vec<_> = args.iter().map(String::as_str).collect();
        let result = run_command(
            &borrowed,
            None,
            None,
            Some(std::time::Duration::from_secs(30)),
        )
        .await
        .unwrap();
        assert!(result.success(), "{args:?}: {}", result.stderr);
    }

    #[tokio::test]
    #[ignore = "requires native GCC and GNU ar; explicitly run in Check Ubuntu CI"]
    async fn optional_library_rescans_earlier_dependency_archive() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let fixtures = [
            (
                "main",
                "int state; extern int optional(void); int main(void) { return state != 0 || optional() != 7; }",
            ),
            (
                "optional",
                "extern int dependency(void); int optional(void) { return dependency(); }",
            ),
            ("dependency", "int dependency(void) { return 7; }"),
            (
                "unused",
                "extern int state; __attribute__((constructor)) void unused(void) { state = 1; }",
            ),
        ];
        let mut objects = Vec::new();
        for (name, body) in fixtures {
            let source = root.join(format!("{name}.c"));
            let object = root.join(format!("{name}.o"));
            std::fs::write(&source, body).unwrap();
            run_native(&[
                "gcc".into(),
                "-ffunction-sections".into(),
                "-c".into(),
                source.display().to_string(),
                "-o".into(),
                object.display().to_string(),
            ])
            .await;
            objects.push(object);
        }
        let earlier = root.join("libDeps.a");
        let optional = root.join("libOptional.a");
        crate::linker::LinkerBase::archive(Path::new("ar"), &objects[2..], &earlier, "ar")
            .await
            .unwrap();
        crate::linker::LinkerBase::archive(Path::new("ar"), &objects[1..2], &optional, "ar")
            .await
            .unwrap();
        // Use the actual Teensy command builder with only its target-specific
        // flags removed so the host GNU linker can execute this fixture.
        let mut config = get_teensy_config().unwrap();
        config.linker_flags = vec!["-Wl,--gc-sections".into()];
        config.linker_libs.clear();
        config.profiles.clear();
        let linker = TeensyLinker::new(
            "gcc".into(),
            "ar".into(),
            PathBuf::new(),
            PathBuf::new(),
            LinkerScripts::new(),
            config,
            BuildProfile::Release,
            None,
            None,
            None,
            false,
        );
        let executable = root.join("firmware");
        run_native(&linker.build_link_args(
            &objects[..1],
            &[earlier, optional],
            &executable,
            &LinkExtraArgs::default(),
        ))
        .await;
        run_native(&[executable.display().to_string()]).await;
    }

    /// The link must not run in the daemon's inherited cwd: collect2 /
    /// lto-wrapper write scratch files relative to it, which put a stray
    /// 0-byte `-r` in the user's repo root on every clean build.
    /// FastLED/fbuild#1267, FastLED/FastLED#3867. The shared helper itself is
    /// unit-tested in `fbuild-build-engine`; this pins the teensy call shape —
    /// the `-T` script is a bare name, so it is the `-L` search dirs that must
    /// be absolute.
    #[test]
    fn link_runs_in_absolute_output_dir_not_inherited_cwd() {
        let (out, core_dir) = if fbuild_core::platform::host::is_windows() {
            (
                format!(
                    "C:\\proj\\{}\\build\\release",
                    fbuild_paths::FBUILD_DIR_NAME
                ),
                "C:\\pkgs\\teensy4".to_string(),
            )
        } else {
            (
                format!("/proj/{}/build/release", fbuild_paths::FBUILD_DIR_NAME),
                "/pkgs/teensy4".to_string(),
            )
        };
        let scripts = LinkerScripts::single(PathBuf::from(&core_dir), "imxrt1062_t41.ld");
        let objects = [PathBuf::from(&out).join("sketch.o")];
        assert_eq!(
            link_cwd_for(
                Path::new(&out),
                objects.iter().chain(scripts.search_dirs.iter())
            ),
            Some(Path::new(&out)),
            "absolute output dir must become the link cwd so linker scratch \
             files stay in the build tree"
        );
    }

    #[test]
    fn test_teensy_linker_creation() {
        let linker = TeensyLinker::new(
            PathBuf::from("/bin/arm-none-eabi-gcc"),
            PathBuf::from("/bin/arm-none-eabi-ar"),
            PathBuf::from("/bin/arm-none-eabi-objcopy"),
            PathBuf::from("/bin/arm-none-eabi-size"),
            LinkerScripts::single(PathBuf::from("/teensy4"), "imxrt1062_t41.ld"),
            get_teensy_config().unwrap(),
            BuildProfile::Release,
            Some(8126464),
            Some(1048576),
            None,
            false,
        );
        assert_eq!(linker.max_flash, Some(8126464));
        assert_eq!(linker.max_ram, Some(1048576));
        assert!(linker.cmsis_dsp_lib().is_none());
    }

    #[test]
    fn test_teensy_linker_has_linker_script() {
        let linker = TeensyLinker::new(
            PathBuf::from("/bin/arm-none-eabi-gcc"),
            PathBuf::from("/bin/arm-none-eabi-ar"),
            PathBuf::from("/bin/arm-none-eabi-objcopy"),
            PathBuf::from("/bin/arm-none-eabi-size"),
            LinkerScripts::single(PathBuf::from("/teensy4"), "imxrt1062_t41.ld"),
            get_teensy_config().unwrap(),
            BuildProfile::Release,
            Some(8126464),
            Some(1048576),
            None,
            false,
        );
        assert!(
            linker
                .linker_scripts
                .scripts
                .iter()
                .any(|s| s.contains("imxrt1062"))
        );
    }

    /// Regression test for FastLED/fbuild#300: when a CMSIS-DSP library is
    /// configured, the linker stores it so the `-l<lib>` flag is appended at
    /// link time (mirrors PlatformIO+Teensyduino's auto-link behaviour).
    #[test]
    fn test_teensy_linker_stores_cmsis_dsp_lib() {
        let linker = TeensyLinker::new(
            PathBuf::from("/bin/arm-none-eabi-gcc"),
            PathBuf::from("/bin/arm-none-eabi-ar"),
            PathBuf::from("/bin/arm-none-eabi-objcopy"),
            PathBuf::from("/bin/arm-none-eabi-size"),
            LinkerScripts::single(PathBuf::from("/teensy3"), "mk66fx1m0.ld"),
            crate::teensy::mcu_config::get_teensy_config_for_mcu("mk66fx1m0").unwrap(),
            BuildProfile::Release,
            Some(1048576),
            Some(262144),
            Some("arm_cortexM4lf_math".to_string()),
            false,
        );
        assert_eq!(linker.cmsis_dsp_lib(), Some("arm_cortexM4lf_math"));
    }

    /// Regression test for FastLED/fbuild#300: the constructed link command
    /// includes `-larm_cortexM4lf_math` for teensy36 (MK66FX1M0). Mirrors
    /// PlatformIO+Teensyduino's per-MCU auto-link so Teensy `Audio.h` FFT
    /// classes (e.g. `arm_cfft_radix4_q15`) resolve at link time.
    #[test]
    fn test_teensy36_link_command_includes_cmsis_dsp_lib() {
        let linker = TeensyLinker::new(
            PathBuf::from("/bin/arm-none-eabi-gcc"),
            PathBuf::from("/bin/arm-none-eabi-ar"),
            PathBuf::from("/bin/arm-none-eabi-objcopy"),
            PathBuf::from("/bin/arm-none-eabi-size"),
            LinkerScripts::single(PathBuf::from("/teensy3"), "mk66fx1m0.ld"),
            crate::teensy::mcu_config::get_teensy_config_for_mcu("mk66fx1m0").unwrap(),
            BuildProfile::Release,
            Some(1048576),
            Some(262144),
            Some("arm_cortexM4lf_math".to_string()),
            false,
        );
        let args = linker.build_link_args(
            &[PathBuf::from("/build/sketch.o")],
            &[PathBuf::from("/build/core.o")],
            &PathBuf::from("/build/firmware.elf"),
            &LinkExtraArgs::default(),
        );
        assert!(
            args.iter().any(|a| a == "-larm_cortexM4lf_math"),
            "teensy36 link command must include -larm_cortexM4lf_math \
             so Audio.h FFT examples link (see fbuild#300). Args: {:?}",
            args
        );
        // The `-L<core_dir>` flag from LinkerScripts is what lets the linker
        // resolve the `-l` to `libarm_cortexM4lf_math.a` inside teensy3/.
        assert!(
            args.iter().any(|a| a == "-L/teensy3"),
            "expected -L/teensy3 for library search, got {:?}",
            args
        );
    }

    /// Regression test: `build_link_args` always emits `-Wl,-Map=` next to
    /// the elf path so debug builds can inspect link decisions. Reverted
    /// previously by an out-of-scope `output_dir` reference (see #313 hotfix).
    #[test]
    fn test_teensy_link_command_emits_linker_map_next_to_elf() {
        let linker = TeensyLinker::new(
            PathBuf::from("/bin/arm-none-eabi-gcc"),
            PathBuf::from("/bin/arm-none-eabi-ar"),
            PathBuf::from("/bin/arm-none-eabi-objcopy"),
            PathBuf::from("/bin/arm-none-eabi-size"),
            LinkerScripts::single(PathBuf::from("/teensy4"), "imxrt1062_t41.ld"),
            crate::teensy::mcu_config::get_teensy_config_for_mcu("imxrt1062").unwrap(),
            BuildProfile::Release,
            Some(8126464),
            Some(524288),
            None,
            false,
        );
        let args = linker.build_link_args(
            &[],
            &[],
            &PathBuf::from("/build/firmware.elf"),
            &LinkExtraArgs::default(),
        );
        assert!(
            args.iter().any(|a| a == "-Wl,-Map=/build/firmware.map"),
            "expected -Wl,-Map=/build/firmware.map next to firmware.elf. Args: {:?}",
            args
        );
        assert!(
            args.iter().any(|a| a == crate::linker::CREF_FLAG),
            "expected {} so the map carries a Cross Reference Table (#2657). Args: {:?}",
            crate::linker::CREF_FLAG,
            args
        );
    }

    /// Boards that do not declare a CMSIS-DSP lib (e.g. user override clears
    /// it) must not have a spurious `-l` argument appended.
    #[test]
    fn test_teensy_link_command_omits_cmsis_dsp_lib_when_none() {
        let linker = TeensyLinker::new(
            PathBuf::from("/bin/arm-none-eabi-gcc"),
            PathBuf::from("/bin/arm-none-eabi-ar"),
            PathBuf::from("/bin/arm-none-eabi-objcopy"),
            PathBuf::from("/bin/arm-none-eabi-size"),
            LinkerScripts::single(PathBuf::from("/teensy4"), "imxrt1062_t41.ld"),
            crate::teensy::mcu_config::get_teensy_config_for_mcu("imxrt1062").unwrap(),
            BuildProfile::Release,
            Some(8126464),
            Some(524288),
            None,
            false,
        );
        let args = linker.build_link_args(
            &[],
            &[],
            &PathBuf::from("/build/firmware.elf"),
            &LinkExtraArgs::default(),
        );
        assert!(
            !args.iter().any(|a| a.starts_with("-larm_cortex")),
            "no CMSIS-DSP -l flag should be appended when cmsis_dsp_lib is None. \
             Args: {:?}",
            args
        );
    }
    /// FastLED/fbuild#2656: `--bloat-analysis` keeps an over-budget ELF, which
    /// needs `-Wl,--noinhibit-exec` on this platform's argv too — it used to be
    /// pushed by the generic ARM linker alone.
    #[test]
    fn bloat_analysis_appends_noinhibit_exec_flag() {
        let linker = TeensyLinker::new(
            PathBuf::from("/bin/arm-none-eabi-gcc"),
            PathBuf::from("/bin/arm-none-eabi-ar"),
            PathBuf::from("/bin/arm-none-eabi-objcopy"),
            PathBuf::from("/bin/arm-none-eabi-size"),
            LinkerScripts::single(PathBuf::from("/teensy4"), "imxrt1062_t41.ld"),
            get_teensy_config().unwrap(),
            BuildProfile::Release,
            Some(8126464),
            Some(1048576),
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
}
