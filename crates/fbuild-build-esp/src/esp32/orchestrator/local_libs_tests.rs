//! Wiring test for the project-as-library flag path (FastLED/fbuild#2311):
//! `ProjectLibrary::prepare` must fold `build_unflags` into the flags it hands
//! the archive compile, and pick the archiver from those SAME flags.

use fbuild_core::BuildProfile;
use fbuild_core::path::NormalizedPath;

use super::*;
use crate::esp32::mcu_config::get_mcu_config;
use crate::flag_overlay::LanguageExtraFlags;
use fbuild_packages::toolchain::Esp32Toolchain;

fn params(project_dir: &std::path::Path) -> crate::BuildParams {
    crate::BuildParams {
        prebuilt_libs: Default::default(),
        project_dir: project_dir.to_path_buf(),
        shrink: Default::default(),
        env_name: "esp32c6".into(),
        clean_all: false,
        clean_only: false,
        clean: false,
        profile: BuildProfile::Release,
        build_dir: project_dir.join("build"),
        verbose: false,
        jobs: None,
        generate_compiledb: false,
        compiledb_only: false,
        log_sender: None,
        symbol_analysis: false,
        symbol_analysis_path: None,
        no_timestamp: true,
        src_dir: None,
        pio_env: Default::default(),
        extra_build_flags: Vec::new(),
        watch_set_cache: None,
        bloat_analysis: false,
        caller_path: None,
    }
}

#[test]
fn project_as_library_applies_build_unflags() {
    let project = tempfile::TempDir::new().unwrap();
    let params = params(project.path());
    let toolchain = Esp32Toolchain::new(project.path(), true, "riscv32-esp-elf-");
    let mcu_config = get_mcu_config("esp32c6").unwrap();
    let board = fbuild_test_support::board::board_for_test("esp32-c6-devkitc-1");
    let include_dirs = vec![
        NormalizedPath::new("/framework/cores/esp32")
            .as_path()
            .to_path_buf(),
    ];

    let plain = ProjectLibrary::prepare(
        &params,
        &toolchain,
        &mcu_config,
        &board,
        &[],
        crate::eh_frame_policy::EhFramePolicy::default(),
        &include_dirs,
        &LanguageExtraFlags::default(),
        &params.build_dir,
    );
    assert!(
        plain.cpp_flags.contains(&"-flto=auto".to_string()),
        "control: without unflags the framework LTO flag reaches the archive: {:?}",
        plain.cpp_flags
    );

    let unflagged = ProjectLibrary::prepare(
        &params,
        &toolchain,
        &mcu_config,
        &board,
        &["-flto=auto".to_string()],
        crate::eh_frame_policy::EhFramePolicy::default(),
        &include_dirs,
        &LanguageExtraFlags::default(),
        &params.build_dir,
    );
    assert!(
        !unflagged.c_flags.contains(&"-flto=auto".to_string()),
        "ProjectLibrary c_flags must drop an unflagged -flto=auto: {:?}",
        unflagged.c_flags
    );
    assert!(
        !unflagged.cpp_flags.contains(&"-flto=auto".to_string()),
        "ProjectLibrary cpp_flags must drop an unflagged -flto=auto: {:?}",
        unflagged.cpp_flags
    );
    assert_eq!(
        // file_stem: the toolchain appends `.exe` on Windows.
        unflagged.ar_path.file_stem().and_then(|n| n.to_str()),
        Some("riscv32-esp-elf-ar"),
        "the archiver must be chosen from the archive's real (unflagged) flags"
    );
}
