//! Tests for [`crate::fqbn_toolchain`] (FastLED/fbuild#1298).
//!
//! Every case writes a real package tree and a real `packages/<packager>/tools/`
//! tree under a temporary Arduino data dir, then resolves the compiler through
//! [`resolve_toolchain`] — the production entry point — so the chain
//! `compiler.path` → `build.compiler_path` → `{runtime.tools.*.path}` is
//! exercised as the Arduino builder expands it, not through a stand-in.

use std::fs;
use std::path::Path;

use fbuild_core::path::NormalizedPath;
use tempfile::TempDir;

use super::{FqbnToolchain, ToolchainTool, resolve_toolchain};
use crate::fqbn::{BOARDS_TXT, Fqbn, PLATFORM_TXT, ResolvedFqbn, resolve};

/// The `boards.txt` / `platform.txt` pair of the measured Seeed core: the board
/// names the tool by its versioned `{runtime.tools.*.path}` and the platform
/// points at that board property.
const MBED_BOARDS: &str = "\
demo.name=Demo Board
demo.build.core=arduino
demo.build.crossprefix=arm-none-eabi-
demo.build.compiler_path={runtime.tools.arm-none-eabi-gcc-7-2017q4.path}/bin/
demo.build.variant=DEMO_BOARD
demo.build.mcu=cortex-m4
demo.build.board=DEMO_BOARD
";

const MBED_PLATFORM: &str = "\
name=Demo Mbed Core
version=2.9.3
compiler.path={build.compiler_path}
compiler.c.cmd={build.crossprefix}gcc
recipe.c.o.pattern=\"{compiler.path}{compiler.c.cmd}\" {compiler.c.flags} -o {object_file}
";

/// A temporary Arduino data dir plus the package it holds.
struct Fixture {
    dir: TempDir,
    data_dir: NormalizedPath,
}

impl Fixture {
    fn new(boards: &str, platform: &str) -> Self {
        let dir = TempDir::new().expect("temp dir");
        let data_dir = NormalizedPath::new(dir.path());
        let root = data_dir
            .join("packages")
            .join("Demo")
            .join("hardware")
            .join("mbed")
            .join("2.9.3");
        fs::create_dir_all(root.as_path()).expect("package dir");
        fs::write(root.join(BOARDS_TXT).as_path(), boards).expect("boards.txt");
        fs::write(root.join(PLATFORM_TXT).as_path(), platform).expect("platform.txt");
        Self { dir, data_dir }
    }

    /// Install a tool at `packages/<packager>/tools/<name>/<version>`.
    fn tool(&self, packager: &str, name: &str, version: &str) -> NormalizedPath {
        let root = self
            .data_dir
            .join("packages")
            .join(packager)
            .join("tools")
            .join(name)
            .join(version);
        fs::create_dir_all(root.as_path()).expect("tool dir");
        root
    }

    /// Install `arm-none-eabi-gcc` under `packager` and return its path.
    fn gcc(&self, packager: &str, version: &str) -> NormalizedPath {
        let bin = self
            .tool(packager, "arm-none-eabi-gcc", version)
            .join("bin");
        fs::create_dir_all(bin.as_path()).expect("bin dir");
        let cc = bin.join("arm-none-eabi-gcc");
        fs::write(cc.as_path(), "#!/bin/sh\n").expect("compiler");
        cc
    }

    /// Replace `platform.txt` after the fixture exists, so a test can name a
    /// path that only exists inside this temporary data dir.
    fn write_platform(&self, platform: &str) {
        let root = self
            .data_dir
            .join("packages")
            .join("Demo")
            .join("hardware")
            .join("mbed")
            .join("2.9.3");
        fs::write(root.join(PLATFORM_TXT).as_path(), platform).expect("platform.txt");
    }

    fn resolve(&self) -> ResolvedFqbn {
        let fqbn = Fqbn::parse("Demo:mbed:demo").expect("fqbn");
        resolve(self.dir.path(), &fqbn, None).expect("resolve")
    }
}

fn toolchain(fixture: &Fixture) -> std::result::Result<FqbnToolchain, String> {
    resolve_toolchain(fixture.dir.path(), &fixture.resolve()).map_err(|error| error.to_string())
}

#[test]
fn resolves_the_measured_mbed_chain_through_a_versioned_tool() {
    let fixture = Fixture::new(MBED_BOARDS, MBED_PLATFORM);
    let cc = fixture.gcc("Demo", "7-2017q4");
    let resolved = toolchain(&fixture).expect("resolves");
    let bin = fixture
        .data_dir
        .join("packages")
        .join("Demo")
        .join("tools")
        .join("arm-none-eabi-gcc")
        .join("7-2017q4")
        .join("bin");
    assert_eq!(resolved.compiler_path, bin);
    assert_eq!(resolved.cc, cc);
    assert_eq!(resolved.label(), "arm-none-eabi-gcc@7-2017q4");
    let provider: &ToolchainTool = resolved.provider().expect("provider");
    assert_eq!(provider.label(), "Demo:arm-none-eabi-gcc@7-2017q4");
}

#[test]
fn unversioned_placeholder_uses_the_only_installed_version() {
    let boards = MBED_BOARDS.replace("arm-none-eabi-gcc-7-2017q4", "arm-none-eabi-gcc");
    let fixture = Fixture::new(&boards, MBED_PLATFORM);
    let cc = fixture.gcc("Demo", "9-2019q4");
    let resolved = toolchain(&fixture).expect("resolves");
    assert_eq!(resolved.cc, cc);
    assert_eq!(resolved.label(), "arm-none-eabi-gcc@9-2019q4");
}

#[test]
fn unversioned_placeholder_refuses_two_installed_versions() {
    let boards = MBED_BOARDS.replace("arm-none-eabi-gcc-7-2017q4", "arm-none-eabi-gcc");
    let fixture = Fixture::new(&boards, MBED_PLATFORM);
    fixture.gcc("Demo", "7-2017q4");
    fixture.gcc("Demo", "9-2019q4");
    let error = toolchain(&fixture).expect_err("refused");
    assert!(
        error.contains("2 installed tools match it"),
        "unexpected: {error}"
    );
    assert!(
        error.contains("Demo:arm-none-eabi-gcc@7-2017q4"),
        "unexpected: {error}"
    );
    assert!(
        error.contains("Demo:arm-none-eabi-gcc@9-2019q4"),
        "unexpected: {error}"
    );
}

#[test]
fn a_versioned_placeholder_ignores_other_installed_versions() {
    let fixture = Fixture::new(MBED_BOARDS, MBED_PLATFORM);
    fixture.gcc("Demo", "9-2019q4");
    let pinned = fixture.gcc("Demo", "7-2017q4");
    let resolved = toolchain(&fixture).expect("resolves");
    assert_eq!(resolved.cc, pinned);
}

#[test]
fn missing_tool_names_the_placeholder_and_where_it_looked() {
    let fixture = Fixture::new(MBED_BOARDS, MBED_PLATFORM);
    fixture.gcc("Demo", "9-2019q4");
    let error = toolchain(&fixture).expect_err("refused");
    assert!(
        error.contains("needs tool `arm-none-eabi-gcc-7-2017q4`"),
        "unexpected: {error}"
    );
    assert!(
        error.contains("packages/Demo/tools"),
        "the error must name where it looked: {error}"
    );
    assert!(
        error.contains("installed versions of arm-none-eabi-gcc: 9-2019q4"),
        "the error must list what is installed: {error}"
    );
}

#[test]
fn a_tool_under_another_packager_is_found_when_the_own_vendor_has_none() {
    let fixture = Fixture::new(MBED_BOARDS, MBED_PLATFORM);
    let cc = fixture.gcc("Arduino", "7-2017q4");
    let resolved = toolchain(&fixture).expect("resolves");
    assert_eq!(resolved.cc, cc);
    assert_eq!(
        resolved.provider().expect("provider").label(),
        "Arduino:arm-none-eabi-gcc@7-2017q4"
    );
}

#[test]
fn two_packagers_installing_the_tool_refuses_ambiguity() {
    let fixture = Fixture::new(MBED_BOARDS, MBED_PLATFORM);
    fixture.gcc("Arduino", "7-2017q4");
    fixture.gcc("Seeeduino", "7-2017q4");
    let error = toolchain(&fixture).expect_err("refused");
    assert!(
        error.contains("2 installed tools match it"),
        "unexpected: {error}"
    );
    assert!(
        error.contains("Arduino:arm-none-eabi-gcc@7-2017q4"),
        "unexpected: {error}"
    );
    assert!(
        error.contains("Seeeduino:arm-none-eabi-gcc@7-2017q4"),
        "unexpected: {error}"
    );
}

#[test]
fn the_own_vendors_install_wins_over_another_packagers_copy() {
    let fixture = Fixture::new(MBED_BOARDS, MBED_PLATFORM);
    fixture.gcc("Arduino", "7-2017q4");
    let own = fixture.gcc("Demo", "7-2017q4");
    let resolved = toolchain(&fixture).expect("resolves");
    assert_eq!(resolved.cc, own);
}

#[test]
fn missing_compiler_names_the_expanded_path_and_both_templates() {
    let fixture = Fixture::new(MBED_BOARDS, MBED_PLATFORM);
    fixture.tool("Demo", "arm-none-eabi-gcc", "7-2017q4");
    let error = toolchain(&fixture).expect_err("refused");
    assert!(
        error.contains("its compiler is missing at"),
        "unexpected: {error}"
    );
    assert!(error.contains("arm-none-eabi-gcc"), "unexpected: {error}");
    assert!(
        error.contains("compiler.path={build.compiler_path}"),
        "unexpected: {error}"
    );
    assert!(
        error.contains("compiler.c.cmd={build.crossprefix}gcc"),
        "unexpected: {error}"
    );
}

#[test]
fn an_undefined_reference_is_refused_not_substituted() {
    let boards = MBED_BOARDS.replace("demo.build.crossprefix=arm-none-eabi-\n", "");
    let fixture = Fixture::new(&boards, MBED_PLATFORM);
    fixture.gcc("Demo", "7-2017q4");
    let error = toolchain(&fixture).expect_err("refused");
    assert!(error.contains("{build.crossprefix}"), "unexpected: {error}");
    assert!(
        error.contains("does not substitute an empty value"),
        "unexpected: {error}"
    );
}

#[test]
fn an_unsupported_runtime_property_is_refused() {
    let platform = MBED_PLATFORM.replace(
        "compiler.c.cmd={build.crossprefix}gcc",
        "compiler.c.cmd={runtime.tools.arm-none-eabi-gcc.version}-gcc",
    );
    let fixture = Fixture::new(MBED_BOARDS, &platform);
    fixture.gcc("Demo", "7-2017q4");
    let error = toolchain(&fixture).expect_err("refused");
    assert!(
        error.contains("only `{runtime.tools.<tool>.path}` is expanded here"),
        "unexpected: {error}"
    );
}

#[test]
fn runtime_platform_path_expands_to_the_package_root() {
    let platform = MBED_PLATFORM
        .replace(
            "compiler.path={build.compiler_path}",
            "compiler.path={runtime.platform.path}/bin/",
        )
        .replace(
            "compiler.c.cmd={build.crossprefix}gcc",
            "compiler.c.cmd=gcc",
        );
    let fixture = Fixture::new(MBED_BOARDS, &platform);
    let root = fixture
        .data_dir
        .join("packages")
        .join("Demo")
        .join("hardware")
        .join("mbed")
        .join("2.9.3");
    let bin = root.join("bin");
    fs::create_dir_all(bin.as_path()).expect("bin");
    fs::write(bin.join("gcc").as_path(), "#!/bin/sh\n").expect("compiler");
    let resolved = toolchain(&fixture).expect("resolves");
    assert_eq!(resolved.cc, bin.join("gcc"));
    assert!(resolved.tools.is_empty(), "no tool was referenced");
    assert!(
        resolved.provider().is_none(),
        "the package ships its own compiler"
    );
    assert_eq!(resolved.label(), "gcc");
}

#[test]
fn an_absolute_compiler_command_is_used_verbatim() {
    let fixture = Fixture::new(MBED_BOARDS, MBED_PLATFORM);
    let cc = fixture.gcc("Demo", "7-2017q4");
    fixture.write_platform(&MBED_PLATFORM.replace(
        "compiler.c.cmd={build.crossprefix}gcc",
        &format!("compiler.c.cmd={}", cc.display_slash()),
    ));
    let resolved = toolchain(&fixture).expect("resolves");
    assert_eq!(resolved.cc, cc);
}

#[test]
fn an_expansion_cycle_is_refused() {
    let platform = MBED_PLATFORM.replace(
        "compiler.path={build.compiler_path}",
        "compiler.path={build.a}",
    );
    let boards = format!("{MBED_BOARDS}demo.build.a={{build.b}}\ndemo.build.b={{build.a}}\n");
    let fixture = Fixture::new(&boards, &platform);
    let error = toolchain(&fixture).expect_err("refused");
    assert!(
        error.contains("does not finish expanding"),
        "unexpected: {error}"
    );
}

#[test]
fn a_package_without_compiler_path_says_so() {
    let platform = MBED_PLATFORM.replace("compiler.path={build.compiler_path}\n", "");
    let fixture = Fixture::new(MBED_BOARDS, &platform);
    let error = toolchain(&fixture).expect_err("refused");
    assert!(
        error.contains("declares no `compiler.path`"),
        "unexpected: {error}"
    );
}

#[test]
fn a_package_without_compiler_command_says_so() {
    let platform = MBED_PLATFORM.replace("compiler.c.cmd={build.crossprefix}gcc\n", "");
    let fixture = Fixture::new(MBED_BOARDS, &platform);
    let error = toolchain(&fixture).expect_err("refused");
    assert!(
        error.contains("declares no `compiler.c.cmd`"),
        "unexpected: {error}"
    );
}

/// The resolver must not depend on the recipe template: it expands only the two
/// compiler keys, so an unexpanded `{object_file}` in a recipe is untouched.
#[test]
fn recipe_templates_are_not_expanded() {
    let fixture = Fixture::new(MBED_BOARDS, MBED_PLATFORM);
    fixture.gcc("Demo", "7-2017q4");
    let resolved = fixture.resolve();
    let toolchain = resolve_toolchain(fixture.dir.path(), &resolved).expect("resolves");
    assert_eq!(
        resolved
            .platform_props
            .get("recipe.c.o.pattern")
            .map(String::as_str),
        Some("\"{compiler.path}{compiler.c.cmd}\" {compiler.c.flags} -o {object_file}")
    );
    assert!(toolchain.cc.as_path().is_file());
    let _: &Path = toolchain.cc.as_path();
}
