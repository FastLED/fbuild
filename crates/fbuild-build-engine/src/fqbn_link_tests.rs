//! Tests for [`crate::fqbn_link`] (FastLED/fbuild#1298 follow-up 4c).
//!
//! The `boards.txt` / `platform.txt` excerpts are the real Arduino AVR core
//! 1.8.6 lines for `recipe.ar.pattern` and `recipe.c.combine.pattern`. Nothing
//! here runs `ar` or a linker: the plans are data, and the two spawn tests only
//! prove the failure path through the subprocess funnel — including that the
//! stale archive is removed before the first invocation.

use std::collections::HashMap;
use std::fs;
use std::path::Path;

use fbuild_core::path::NormalizedPath;
use tempfile::TempDir;

use super::{ArchiveRequest, LinkPlan, LinkRequest, archive, link, plan_archive, plan_link};
use crate::fqbn::{Fqbn, ResolvedFqbn, resolve};

/// A temporary Arduino data dir holding the AVR core and its toolchain.
struct Fixture {
    dir: TempDir,
}

impl Fixture {
    fn new() -> Self {
        let dir = TempDir::new().expect("temp dir");
        let fixture = Self { dir };
        fixture.package("avr", "1.8.6", AVR_BOARDS, AVR_PLATFORM);
        fixture.tool("avr-gcc", "7.3.0-atmel3.6.1-arduino7", "avr-gcc");
        fixture.tool("avr-gcc", "7.3.0-atmel3.6.1-arduino7", "avr-ar");
        fixture.core_file("wiring.c", "int fbuild_fixture_wiring;\n");
        fixture.core_file("main.cpp", "int main() { return 0; }\n");
        fixture.variant_file("standard/pins_arduino.h", "#pragma once\n");
        fixture.variant_file("standard/linker_script.ld", LINKER_SCRIPT);
        fixture
    }

    fn path(&self) -> &Path {
        self.dir.path()
    }

    fn package(&self, architecture: &str, version: &str, boards_txt: &str, platform_txt: &str) {
        let root = self.package_root(architecture, version);
        fs::create_dir_all(root.as_path()).expect("package dir");
        fs::write(root.join("boards.txt").as_path(), boards_txt).expect("boards.txt");
        fs::write(root.join("platform.txt").as_path(), platform_txt).expect("platform.txt");
    }

    fn package_root(&self, architecture: &str, version: &str) -> NormalizedPath {
        NormalizedPath::new(self.path())
            .join("packages")
            .join("arduino")
            .join("hardware")
            .join(architecture)
            .join(version)
    }

    /// Replace the package's `platform.txt` (used to model a package that
    /// composes `archive_file_path` itself).
    fn rewrite_platform(&self, platform_txt: &str) {
        let path = self.package_root("avr", "1.8.6").join("platform.txt");
        fs::write(path.as_path(), platform_txt).expect("platform.txt");
    }

    fn core_file(&self, relative: &str, contents: &str) {
        let path = self
            .package_root("avr", "1.8.6")
            .join("cores")
            .join("arduino")
            .join(relative);
        if let Some(parent) = path.as_path().parent() {
            fs::create_dir_all(parent).expect("core subdir");
        }
        fs::write(path.as_path(), contents).expect("core file");
    }

    fn variant_file(&self, relative: &str, contents: &str) {
        let path = self
            .package_root("avr", "1.8.6")
            .join("variants")
            .join(relative);
        if let Some(parent) = path.as_path().parent() {
            fs::create_dir_all(parent).expect("variant dir");
        }
        fs::write(path.as_path(), contents).expect("variant file");
    }

    fn tool(&self, name: &str, version: &str, binary: &str) {
        let bin = NormalizedPath::new(self.path())
            .join("packages")
            .join("arduino")
            .join("tools")
            .join(name)
            .join(version)
            .join("bin");
        fs::create_dir_all(bin.as_path()).expect("tool bin dir");
        fs::write(bin.join(binary).as_path(), "").expect("tool binary");
    }

    /// A build directory holding two object files and a space in its path.
    fn build_dir(&self) -> NormalizedPath {
        let dir = NormalizedPath::new(self.path()).join("build dir");
        fs::create_dir_all(dir.as_path()).expect("build dir");
        fs::write(dir.join("Blink.cpp.o").as_path(), "OBJECT\n").expect("object");
        fs::write(dir.join("wiring.c.o").as_path(), "OBJECT\n").expect("object");
        dir
    }

    fn resolved(&self) -> ResolvedFqbn {
        resolve(
            self.path(),
            &Fqbn::parse("arduino:avr:uno").expect("parse"),
            None,
        )
        .expect("resolve")
    }

    /// A board with no `build.core`, for the derivation refusal.
    fn resolve_board(&self, board: &str) -> ResolvedFqbn {
        resolve(
            self.path(),
            &Fqbn::parse(&format!("arduino:avr:{board}")).expect("parse"),
            None,
        )
        .expect("resolve")
    }
}

/// `arduino:avr@1.8.6` `boards.txt`: the `uno` record, plus a core-less board.
const AVR_BOARDS: &str = "\
uno.name=Arduino Uno
uno.build.mcu=atmega328p
uno.build.f_cpu=16000000L
uno.build.board=AVR_UNO
uno.build.core=arduino
uno.build.variant=standard
uno.build.ldscript=linker_script.ld
coreless.name=Board Without A Core
coreless.build.mcu=atmega328p
coreless.build.f_cpu=16000000L
coreless.build.board=AVR_CORELESS
coreless.build.variant=standard
";

/// The `arduino:avr@1.8.6` `platform.txt` lines this cell needs, verbatim.
const AVR_PLATFORM: &str = "\
name=Arduino AVR Boards
version=1.8.6
compiler.path={runtime.tools.avr-gcc.path}/bin/
compiler.ar.cmd=avr-ar
compiler.ar.flags=rcs
compiler.ar.extra_flags=
compiler.c.elf.cmd=avr-gcc
compiler.c.elf.flags=-Os -Wl,--gc-sections
compiler.c.elf.extra_flags=
compiler.c.elf.libs=-lm
compiler.ldflags=
build.extra_flags=
recipe.ar.pattern=\"{compiler.path}{compiler.ar.cmd}\" {compiler.ar.flags} {compiler.ar.extra_flags} \"{archive_file_path}\" \"{object_file}\"
recipe.c.combine.pattern=\"{compiler.path}{compiler.c.elf.cmd}\" {compiler.c.elf.flags} -mmcu={build.mcu} -DF_CPU={build.f_cpu} -DARDUINO={runtime.ide.version} -DARDUINO_{build.board} -DARDUINO_ARCH_{build.arch} {compiler.c.elf.extra_flags} {build.extra_flags} {compiler.ldflags} -o \"{build.path}/{build.project_name}.elf\" {object_files} \"{archive_file_path}\" \"-L{build.path}\" -lm {compiler.c.elf.libs}
";

/// The linker script the fixture variant ships, unprocessed, exactly as a
/// package keeps it (`mbed` links a preprocessed copy in `build.path`).
const LINKER_SCRIPT: &str =
    "#define FLASH_ORIGIN 0x00000000\nMEMORY { FLASH : ORIGIN = FLASH_ORIGIN }\n";

/// The `Seeeduino:mbed@2.9.3` shape: a `recipe.hooks.linking.prelink.1`
/// recipe composes `{build.path}/{build.ldscript}` from the variant copy, and
/// the combine recipe links that composed file.
const MBED_STYLE_PLATFORM: &str = "\
name=Arduino mbed-enabled Boards
version=2.9.3
compiler.path={runtime.tools.avr-gcc.path}/bin/
compiler.ar.cmd=avr-ar
compiler.ar.flags=rcs
compiler.ar.extra_flags=
compiler.c.elf.cmd=avr-gcc
compiler.c.elf.flags=-Wl,--gc-sections
compiler.c.elf.extra_flags=
compiler.c.elf.libs=
compiler.ldflags=
build.extra_flags=
recipe.ar.pattern=\"{compiler.path}{compiler.ar.cmd}\" {compiler.ar.flags} {compiler.ar.extra_flags} \"{archive_file_path}\" \"{object_file}\"
recipe.hooks.linking.prelink.1.pattern=\"{compiler.path}{compiler.c.elf.cmd}\" -E -P -x c \"{build.variant.path}/{build.ldscript}\" -o \"{build.path}/{build.ldscript}\"
recipe.c.combine.pattern=\"{compiler.path}{compiler.c.elf.cmd}\" {compiler.c.elf.flags} \"-T{build.path}/{build.ldscript}\" --specs=nosys.specs -o \"{build.path}/{build.project_name}.elf\" {object_files} \"{archive_file_path}\" -L{build.path} {compiler.c.elf.libs}
";

/// The one property no package can define: the Arduino IDE's version.
fn caller_props() -> HashMap<String, String> {
    let mut props = HashMap::new();
    props.insert("runtime.ide.version".to_string(), "10607".to_string());
    props
}

fn objects(paths: &[NormalizedPath]) -> Vec<&Path> {
    paths.iter().map(NormalizedPath::as_path).collect()
}

#[test]
fn the_archive_is_one_invocation_per_object_in_caller_order() {
    let fixture = Fixture::new();
    let build = fixture.build_dir();
    let inputs = vec![build.join("wiring.c.o"), build.join("Blink.cpp.o")];
    let archive_path = build.join("core.a");
    let plan = plan_archive(
        fixture.path(),
        &fixture.resolved(),
        &ArchiveRequest {
            archive: archive_path.as_path(),
            objects: &objects(&inputs),
            caller_props: &caller_props(),
        },
    )
    .expect("plan");

    assert_eq!(plan.invocations.len(), 2);
    assert_eq!(plan.archive.display_slash(), archive_path.display_slash());
    for (invocation, object) in plan.invocations.iter().zip(&inputs) {
        assert_eq!(invocation.recipe.key, "recipe.ar.pattern");
        assert_eq!(invocation.object.display_slash(), object.display_slash());
        // The recipe's two file arguments are the archive and THIS object.
        let argv = &invocation.recipe.argv;
        assert_eq!(
            argv[argv.len() - 2..].to_vec(),
            vec![archive_path.display_slash(), object.display_slash()],
            "{argv:?}"
        );
        assert!(
            argv[0].ends_with("tools/avr-gcc/7.3.0-atmel3.6.1-arduino7/bin/avr-ar"),
            "{argv:?}"
        );
    }
    // The paths carry a space, and the recipe grammar keeps each one whole.
    assert!(
        !plan.invocations[0]
            .recipe
            .argv
            .iter()
            .any(|arg| arg.contains('"')),
        "{:?}",
        plan.invocations[0].recipe.argv
    );
}

/// A package that names the archive itself (`archive_file=core.a`, as several
/// vendor cores do) *and* composes its path from `{build.path}`.
const PACKAGE_COMPOSED_PLATFORM: &str = "name=Arduino AVR Boards
version=1.8.6
compiler.path={runtime.tools.avr-gcc.path}/bin/
compiler.ar.cmd=avr-ar
compiler.ar.flags=rcs
compiler.ar.extra_flags=
compiler.c.elf.cmd=avr-gcc
compiler.c.elf.flags=-Os
compiler.c.elf.extra_flags=
compiler.c.elf.libs=-lm
compiler.ldflags=
build.extra_flags=
archive_file=core.a
archive_file_path={build.path}/{archive_file}
recipe.ar.pattern=\"{compiler.path}{compiler.ar.cmd}\" {compiler.ar.flags} {compiler.ar.extra_flags} \"{archive_file_path}\" \"{object_file}\"
recipe.c.combine.pattern=\"{compiler.path}{compiler.c.elf.cmd}\" {compiler.c.elf.flags} -mmcu={build.mcu} -DARDUINO={runtime.ide.version} -o \"{build.path}/{build.project_name}.elf\" {object_files} \"{build.path}/{archive_file}\" \"-L{build.path}\" -lm
";

#[test]
fn a_package_composed_archive_path_is_honored_not_shadowed() {
    let fixture = Fixture::new();
    fixture.rewrite_platform(PACKAGE_COMPOSED_PLATFORM);
    let build = fixture.build_dir();
    let inputs = vec![build.join("wiring.c.o")];
    let archive_path = build.join("core.a");
    let plan = plan_archive(
        fixture.path(),
        &fixture.resolved(),
        &ArchiveRequest {
            archive: archive_path.as_path(),
            objects: &objects(&inputs),
            caller_props: &caller_props(),
        },
    )
    .expect("the package composes the same path the caller asked for");
    let argv = &plan.invocations[0].recipe.argv;
    assert!(
        argv.iter()
            .any(|argument| *argument == archive_path.display_slash()),
        "{argv:?}"
    );
}

#[test]
fn an_archive_the_package_would_compose_elsewhere_is_refused() {
    let fixture = Fixture::new();
    fixture.rewrite_platform(PACKAGE_COMPOSED_PLATFORM);
    let build = fixture.build_dir();
    let inputs = vec![build.join("wiring.c.o")];
    let elsewhere = build.join("other.a");
    let error = plan_archive(
        fixture.path(),
        &fixture.resolved(),
        &ArchiveRequest {
            archive: elsewhere.as_path(),
            objects: &objects(&inputs),
            caller_props: &caller_props(),
        },
    )
    .expect_err("the package fixes the archive name to core.a, not the requested one")
    .to_string();
    assert!(error.contains("other.a"), "{error}");
    assert!(error.contains("does not name"), "{error}");
}

#[test]
fn the_archive_property_is_the_name_and_the_path_is_the_whole_path() {
    let fixture = Fixture::new();
    let build = fixture.build_dir();
    let object = build.join("wiring.c.o");
    let archive_path = build.join("core.a");
    let plan = plan_archive(
        fixture.path(),
        &fixture.resolved(),
        &ArchiveRequest {
            archive: archive_path.as_path(),
            objects: &objects(std::slice::from_ref(&object)),
            caller_props: &caller_props(),
        },
    )
    .expect("plan");
    let command = &plan.invocations[0].recipe.command;
    assert!(command.contains("core.a"), "{command}");
    assert!(command.contains(&archive_path.display_slash()), "{command}");
}

#[test]
fn an_archive_with_no_objects_is_refused() {
    let fixture = Fixture::new();
    let build = fixture.build_dir();
    let archive_path = build.join("core.a");
    let error = plan_archive(
        fixture.path(),
        &fixture.resolved(),
        &ArchiveRequest {
            archive: archive_path.as_path(),
            objects: &[],
            caller_props: &caller_props(),
        },
    )
    .expect_err("no objects")
    .to_string();
    assert!(error.contains("at least one object"), "{error}");
}

#[test]
fn a_missing_object_is_refused_by_name() {
    let fixture = Fixture::new();
    let build = fixture.build_dir();
    let absent = build.join("Nope.c.o");
    let archive_path = build.join("core.a");
    let error = plan_archive(
        fixture.path(),
        &fixture.resolved(),
        &ArchiveRequest {
            archive: archive_path.as_path(),
            objects: &objects(std::slice::from_ref(&absent)),
            caller_props: &caller_props(),
        },
    )
    .expect_err("missing object")
    .to_string();
    assert!(error.contains("Nope.c.o"), "{error}");
    assert!(error.contains("does not exist"), "{error}");
}

#[test]
fn the_link_derives_the_project_name_and_quotes_every_object() {
    let fixture = Fixture::new();
    let build = fixture.build_dir();
    let inputs = vec![build.join("wiring.c.o"), build.join("Blink.cpp.o")];
    let output = build.join("Blink.elf");
    let archive_path = build.join("core.a");
    fs::write(archive_path.as_path(), "ARCHIVE\n").expect("archive");
    let plan = plan_link(
        fixture.path(),
        &fixture.resolved(),
        &LinkRequest {
            output: output.as_path(),
            objects: &objects(&inputs),
            archive: Some(archive_path.as_path()),
            caller_props: &caller_props(),
        },
    )
    .expect("plan");

    assert_eq!(plan.output.display_slash(), output.display_slash());
    assert_eq!(plan.objects.len(), 2);
    let argv = &plan.recipe.argv;
    assert!(
        argv[0].ends_with("tools/avr-gcc/7.3.0-atmel3.6.1-arduino7/bin/avr-gcc"),
        "{argv:?}"
    );
    // `-o {build.path}/{build.project_name}.elf` is exactly the requested file.
    assert!(
        argv.windows(3).any(|window| window
            == [
                "-o",
                output.display_slash().as_str(),
                inputs[0].display_slash().as_str()
            ]),
        "{argv:?}"
    );
    // `{object_files}` is one QUOTED argument per object, in caller order, and
    // the objects are the only arguments that name an object file.
    let named: Vec<&String> = argv
        .iter()
        .filter(|arg| arg.ends_with(".cpp.o") || arg.ends_with(".c.o"))
        .collect();
    assert_eq!(
        named,
        vec![&inputs[0].display_slash(), &inputs[1].display_slash()],
        "{argv:?}"
    );
    assert!(!plan.objects.is_empty());
}

#[test]
fn the_archive_is_linked_after_the_objects() {
    let fixture = Fixture::new();
    let build = fixture.build_dir();
    let inputs = vec![build.join("Blink.cpp.o")];
    let archive_path = build.join("core.a");
    fs::write(archive_path.as_path(), "ARCHIVE\n").expect("archive");
    let output = build.join("Blink.elf");
    let plan = plan_link(
        fixture.path(),
        &fixture.resolved(),
        &LinkRequest {
            output: output.as_path(),
            objects: &objects(&inputs),
            archive: Some(archive_path.as_path()),
            caller_props: &caller_props(),
        },
    )
    .expect("plan");
    let argv = &plan.recipe.argv;
    let object_at = argv
        .iter()
        .position(|arg| arg.ends_with("Blink.cpp.o"))
        .expect("object");
    let archive_at = argv
        .iter()
        .position(|arg| arg.ends_with("core.a"))
        .expect("archive");
    assert!(object_at < archive_at, "{argv:?}");
    // The library search path is the output's directory.
    assert!(
        argv.contains(&format!("-L{}", build.display_slash())),
        "{argv:?}"
    );
}

#[test]
fn a_combine_recipe_that_names_the_archive_without_one_is_refused() {
    let fixture = Fixture::new();
    let build = fixture.build_dir();
    let inputs = vec![build.join("Blink.cpp.o")];
    let output = build.join("Blink.elf");
    let error = plan_link(
        fixture.path(),
        &fixture.resolved(),
        &LinkRequest {
            output: output.as_path(),
            objects: &objects(&inputs),
            archive: None,
            caller_props: &caller_props(),
        },
    )
    .expect_err("the AVR recipe always names the core archive")
    .to_string();
    assert!(error.contains("archive_file_path"), "{error}");
}

#[test]
fn an_output_that_is_not_an_elf_is_refused_naming_the_recipe() {
    let fixture = Fixture::new();
    let build = fixture.build_dir();
    let inputs = vec![build.join("Blink.cpp.o")];
    let error = plan_link(
        fixture.path(),
        &fixture.resolved(),
        &LinkRequest {
            output: build.join("Blink.bin").as_path(),
            objects: &objects(&inputs),
            archive: None,
            caller_props: &caller_props(),
        },
    )
    .expect_err("not an elf")
    .to_string();
    assert!(error.contains("Blink.bin"), "{error}");
    assert!(error.contains("recipe.c.combine.pattern"), "{error}");
    assert!(error.contains("<name>.elf"), "{error}");
}

#[test]
fn a_missing_archive_is_refused_by_name() {
    let fixture = Fixture::new();
    let build = fixture.build_dir();
    let inputs = vec![build.join("Blink.cpp.o")];
    let absent = build.join("core.a");
    let plan = plan_link(
        fixture.path(),
        &fixture.resolved(),
        &LinkRequest {
            output: build.join("Blink.elf").as_path(),
            objects: &objects(&inputs),
            archive: Some(absent.as_path()),
            caller_props: &caller_props(),
        },
    )
    .expect("planning is data; the archive is checked when the link runs");
    let error = link(&plan)
        .expect_err("the link cannot start without its archive")
        .to_string();
    assert!(error.contains("core.a"), "{error}");
    assert!(error.contains("does not exist"), "{error}");
}

#[test]
fn a_caller_property_cannot_shadow_a_derived_one() {
    let fixture = Fixture::new();
    let build = fixture.build_dir();
    let inputs = vec![build.join("Blink.cpp.o")];
    let mut props = caller_props();
    props.insert("build.project_name".to_string(), "Other".to_string());
    let error = plan_link(
        fixture.path(),
        &fixture.resolved(),
        &LinkRequest {
            output: build.join("Blink.elf").as_path(),
            objects: &objects(&inputs),
            archive: None,
            caller_props: &props,
        },
    )
    .expect_err("collision")
    .to_string();
    assert!(error.contains("build.project_name"), "{error}");
    assert!(error.contains("derived"), "{error}");
}

#[test]
fn an_unset_reference_is_still_refused_rather_than_substituted_empty() {
    let fixture = Fixture::new();
    let build = fixture.build_dir();
    let inputs = vec![build.join("Blink.cpp.o")];
    let archive_path = build.join("core.a");
    fs::write(archive_path.as_path(), "ARCHIVE\n").expect("archive");
    // `runtime.ide.version` is the caller's; without it the combine recipe must
    // fail naming the reference rather than substituting an empty `-DARDUINO=`.
    let error = plan_link(
        fixture.path(),
        &fixture.resolved(),
        &LinkRequest {
            output: build.join("Blink.elf").as_path(),
            objects: &objects(&inputs),
            archive: Some(archive_path.as_path()),
            caller_props: &HashMap::new(),
        },
    )
    .expect_err("unset reference")
    .to_string();
    assert!(error.contains("runtime.ide.version"), "{error}");
}

#[test]
fn a_board_without_a_core_is_refused_in_both_halves() {
    let fixture = Fixture::new();
    let build = fixture.build_dir();
    let inputs = vec![build.join("wiring.c.o")];
    let archive_error = plan_archive(
        fixture.path(),
        &fixture.resolve_board("coreless"),
        &ArchiveRequest {
            archive: build.join("core.a").as_path(),
            objects: &objects(&inputs),
            caller_props: &caller_props(),
        },
    )
    .expect_err("no build.core")
    .to_string();
    assert!(archive_error.contains("build.core"), "{archive_error}");
    let link_error = plan_link(
        fixture.path(),
        &fixture.resolve_board("coreless"),
        &LinkRequest {
            output: build.join("Blink.elf").as_path(),
            objects: &objects(&inputs),
            archive: None,
            caller_props: &caller_props(),
        },
    )
    .expect_err("no build.core")
    .to_string();
    assert!(link_error.contains("build.core"), "{link_error}");
}

#[test]
fn a_stale_archive_is_removed_before_the_first_invocation() {
    let fixture = Fixture::new();
    let build = fixture.build_dir();
    let inputs = vec![build.join("wiring.c.o")];
    let archive_path = build.join("core.a");
    fs::write(archive_path.as_path(), "STALE MEMBER\n").expect("stale archive");
    let plan = plan_archive(
        fixture.path(),
        &fixture.resolved(),
        &ArchiveRequest {
            archive: archive_path.as_path(),
            objects: &objects(&inputs),
            caller_props: &caller_props(),
        },
    )
    .expect("plan");
    // The fixture's `avr-ar` is a zero-byte file, so the spawn fails on every
    // platform — that failure is the point: the stale archive is already gone,
    // so no member from an earlier build can survive into a link.
    assert!(archive(&plan).is_err(), "a zero-byte ar must not run");
    assert!(
        !archive_path.as_path().exists(),
        "the stale archive must be removed before the first invocation"
    );
}

#[test]
fn a_stale_image_is_removed_before_the_linker_runs() {
    let fixture = Fixture::new();
    let build = fixture.build_dir();
    let inputs = vec![build.join("Blink.cpp.o")];
    let archive_path = build.join("core.a");
    fs::write(archive_path.as_path(), "ARCHIVE\n").expect("archive");
    let output = build.join("Blink.elf");
    fs::write(output.as_path(), "STALE IMAGE\n").expect("stale image");
    let plan = plan_link(
        fixture.path(),
        &fixture.resolved(),
        &LinkRequest {
            output: output.as_path(),
            objects: &objects(&inputs),
            archive: Some(archive_path.as_path()),
            caller_props: &caller_props(),
        },
    )
    .expect("plan");
    // The fixture's linker is a zero-byte file, so the spawn fails everywhere;
    // the stale image is already gone, so it cannot be measured as this
    // link's output.
    assert!(link(&plan).is_err(), "a zero-byte linker must not run");
    assert!(
        !output.as_path().exists(),
        "the stale image must be removed before the linker runs"
    );
}

#[test]
fn linking_an_unspawnable_command_reports_the_program() {
    let fixture = Fixture::new();
    let build = fixture.build_dir();
    let inputs = vec![build.join("Blink.cpp.o")];
    let archive_path = build.join("core.a");
    fs::write(archive_path.as_path(), "ARCHIVE\n").expect("archive");
    let plan = plan_link(
        fixture.path(),
        &fixture.resolved(),
        &LinkRequest {
            output: build.join("Blink.elf").as_path(),
            objects: &objects(&inputs),
            archive: Some(archive_path.as_path()),
            caller_props: &caller_props(),
        },
    )
    .expect("plan");
    assert!(link(&plan).is_err(), "a zero-byte linker must not run");
}

/// A link planned against the mbed-shaped package, with the core archive
/// present so `{archive_file_path}` also expands.
fn mbed_link_plan(fixture: &Fixture) -> (NormalizedPath, LinkPlan) {
    fixture.rewrite_platform(MBED_STYLE_PLATFORM);
    let build = fixture.build_dir();
    let inputs = vec![build.join("Blink.cpp.o")];
    let archive_path = build.join("core.a");
    fs::write(archive_path.as_path(), "ARCHIVE\n").expect("archive");
    let output = build.join("Blink.elf");
    let plan = plan_link(
        fixture.path(),
        &fixture.resolved(),
        &LinkRequest {
            output: output.as_path(),
            objects: &objects(&inputs),
            archive: Some(archive_path.as_path()),
            caller_props: &caller_props(),
        },
    )
    .expect("plan");
    (build, plan)
}

#[test]
fn prelink_hooks_are_planned_in_numeric_order_and_name_the_composed_script() {
    let fixture = Fixture::new();
    // A lexical sort would run `prelink.10` before `prelink.2`; Arduino runs
    // them numerically, so the plan must too.
    fixture.rewrite_platform(&format!(
        "{MBED_STYLE_PLATFORM}recipe.hooks.linking.prelink.2.pattern=\"{{compiler.path}}{{compiler.c.elf.cmd}}\" -E -P hook-two\n\
         recipe.hooks.linking.prelink.10.pattern=\"{{compiler.path}}{{compiler.c.elf.cmd}}\" -E -P hook-ten\n"
    ));
    let build = fixture.build_dir();
    let inputs = vec![build.join("Blink.cpp.o")];
    let archive_path = build.join("core.a");
    fs::write(archive_path.as_path(), "ARCHIVE\n").expect("archive");
    let plan = plan_link(
        fixture.path(),
        &fixture.resolved(),
        &LinkRequest {
            output: build.join("Blink.elf").as_path(),
            objects: &objects(&inputs),
            archive: Some(archive_path.as_path()),
            caller_props: &caller_props(),
        },
    )
    .expect("plan");
    let keys: Vec<&str> = plan.hooks.iter().map(|hook| hook.key.as_str()).collect();
    assert_eq!(
        keys,
        vec![
            "recipe.hooks.linking.prelink.1.pattern",
            "recipe.hooks.linking.prelink.2.pattern",
            "recipe.hooks.linking.prelink.10.pattern",
        ],
        "{keys:?}"
    );
    // The first hook composes the file the combine recipe then links.
    let hook = &plan.hooks[0];
    assert!(
        hook.argv
            .contains(&build.join("linker_script.ld").display_slash()),
        "{:?}",
        hook.argv
    );
    assert!(
        plan.recipe.argv.contains(&format!(
            "-T{}",
            build.join("linker_script.ld").display_slash()
        )),
        "{:?}",
        plan.recipe.argv
    );
}

#[test]
fn a_package_without_prelink_hooks_plans_none() {
    let fixture = Fixture::new();
    let build = fixture.build_dir();
    let inputs = vec![build.join("Blink.cpp.o")];
    let archive_path = build.join("core.a");
    fs::write(archive_path.as_path(), "ARCHIVE\n").expect("archive");
    let plan = plan_link(
        fixture.path(),
        &fixture.resolved(),
        &LinkRequest {
            output: build.join("Blink.elf").as_path(),
            objects: &objects(&inputs),
            archive: Some(archive_path.as_path()),
            caller_props: &caller_props(),
        },
    )
    .expect("plan");
    assert!(plan.hooks.is_empty(), "{:?}", plan.hooks);
}

#[test]
fn a_prelink_hook_runs_before_the_linker_and_blocks_it_when_it_cannot_run() {
    let fixture = Fixture::new();
    let (_build, plan) = mbed_link_plan(&fixture);
    assert_eq!(plan.hooks.len(), 1, "{:?}", plan.hooks);
    // Both the hook and the linker are zero-byte tools here. The failure must
    // name the HOOK, which proves the hook is attempted first — and that the
    // linker never becomes the failing step.
    let error = link(&plan)
        .expect_err("a zero-byte pre-link tool must not run")
        .to_string();
    assert!(
        error.contains("pre-link hook `recipe.hooks.linking.prelink.1.pattern`"),
        "{error}"
    );
}
