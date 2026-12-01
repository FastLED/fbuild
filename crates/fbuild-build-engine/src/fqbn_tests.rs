//! Tests for [`crate::fqbn`] (FastLED/fbuild#1298).
//!
//! Every case builds a real package tree under a temporary Arduino data dir, so
//! the resolver is exercised through its real entry point
//! ([`crate::fqbn::resolve`]) and not through a stand-in.

use std::fs;
use std::path::Path;

use fbuild_core::Platform;
use fbuild_core::path::NormalizedPath;
use tempfile::TempDir;

use super::{ArduinoPackage, BOARDS_TXT, Fqbn, PLATFORM_TXT, parse_properties, resolve};

/// A temporary Arduino data dir with helpers that write package trees into it.
struct Fixture {
    dir: TempDir,
}

impl Fixture {
    fn new() -> Self {
        Self {
            dir: TempDir::new().expect("temp dir"),
        }
    }

    fn path(&self) -> &Path {
        self.dir.path()
    }

    fn package(
        &self,
        vendor: &str,
        architecture: &str,
        version: &str,
        boards_txt: &str,
        platform_txt: &str,
    ) -> NormalizedPath {
        let root = NormalizedPath::new(self.path())
            .join("packages")
            .join(vendor)
            .join("hardware")
            .join(architecture)
            .join(version);
        fs::create_dir_all(root.as_path()).expect("package dir");
        fs::write(root.join(BOARDS_TXT).as_path(), boards_txt).expect("boards.txt");
        fs::write(root.join(PLATFORM_TXT).as_path(), platform_txt).expect("platform.txt");
        root
    }
}

/// A vendor core in the shape the measured Seeed package has: no menus, and its
/// MCU named by ARM core rather than chip.
const MBED_STYLE_BOARDS: &str = "\
##############################################################
demo.build.core=arduino
demo.build.crossprefix=arm-none-eabi-
demo.build.compiler_path={runtime.tools.arm-none-eabi-gcc-7.path}/bin/
demo.build.variant=DEMO_BOARD
demo.build.mcu=cortex-m4
demo.build.extra_flags=
demo.build.fpu=-mfpu=fpv4-sp-d16
demo.build.board=DEMO_BOARD
demo.build.ldscript=linker_script.ld
demo.build.sd_name=s140
";

/// A board with menus, shaped like `arduino:avr`'s `boards.txt`.
const MENU_BOARDS: &str = "\
demo.name=Demo Board
demo.build.mcu=atmega328p
demo.build.f_cpu=16000000L
demo.build.board=DEMO_AVR
demo.build.core=arduino
demo.build.variant=standard
demo.menu.cpu.slow=Slow
demo.menu.cpu.slow.build.f_cpu=8000000L
demo.menu.cpu.slow.upload.maximum_size=30720
demo.menu.cpu.fast=Fast
demo.menu.cpu.fast.build.f_cpu=16000000L
demo.menu.cpu.fast.upload.maximum_size=32256
";

const DEMO_PLATFORM: &str = "\
# Demo core
name=Demo Dummy Core
version=1.2.3
compiler.path={runtime.tools.arm-none-eabi-gcc.path}/bin/
compiler.c.cmd=arm-none-eabi-gcc
recipe.c.o.pattern=\"{compiler.path}{compiler.c.cmd}\" -mcpu={build.mcu} -c \"{source_file}\" -o \"{object_file}\"
";

/// A board whose `build.mcu` names a chip (`esp32s3`), the shape every
/// chip-named Arduino core has.
const ESP32_BOARDS: &str = "\
demo.name=Demo ESP32 Board
demo.build.mcu=esp32s3
demo.build.f_cpu=240000000L
demo.build.board=DEMO_ESP32
demo.build.core=esp32
demo.build.variant=demo
";

#[test]
fn parses_a_full_fqbn_and_round_trips_its_canonical_form() {
    let fqbn = Fqbn::parse("Seeeduino:mbed:xiaonRF52840Plus").expect("parse");
    assert_eq!(fqbn.vendor, "Seeeduino");
    assert_eq!(fqbn.architecture, "mbed");
    assert_eq!(fqbn.board, "xiaonRF52840Plus");
    assert!(fqbn.options.is_empty());
    assert_eq!(fqbn.to_string(), "Seeeduino:mbed:xiaonRF52840Plus");

    let with_options =
        Fqbn::parse(" arduino:avr:uno:cpu=atmega328p,usb=on ").expect("parse with options");
    assert_eq!(with_options.options.len(), 2);
    assert_eq!(with_options.selected("cpu"), Some("atmega328p"));
    assert_eq!(with_options.selected("usb"), Some("on"));
    assert_eq!(with_options.selected("clock"), None);
    assert_eq!(
        with_options.to_string(),
        "arduino:avr:uno:cpu=atmega328p,usb=on"
    );
    assert_eq!(
        with_options.option_map().get("cpu").map(String::as_str),
        Some("atmega328p")
    );
    assert_eq!(with_options.canonical(), with_options.to_string());
}

#[test]
fn rejects_malformed_fqbns_naming_the_offending_field() {
    let cases: [(&str, &str); 8] = [
        ("", "empty FQBN"),
        ("arduino", "found 1"),
        ("arduino:avr", "found 2"),
        (":avr:uno", "vendor field is empty"),
        ("arduino:avr:", "board field is empty"),
        ("arduino:avr:uno:", "trailing `:`"),
        ("arduino:avr:uno:cpu", "has no `=`"),
        ("arduino:avr:uno:cpu=a,cpu=b", "selected twice"),
    ];
    for (raw, expected) in cases {
        let error = Fqbn::parse(raw).expect_err(raw);
        let message = error.to_string();
        assert!(
            message.contains(expected),
            "FQBN `{raw}` error `{message}` did not contain `{expected}`"
        );
    }
}

#[test]
fn rejects_structural_characters_inside_a_field() {
    for raw in [
        "arduino:avr:un o",
        "arduino:avr:uno:cpu=atmega 328p",
        "arduino:avr:uno:cpu=a=b",
    ] {
        let error = Fqbn::parse(raw).expect_err(raw);
        assert!(
            error.to_string().contains("structural"),
            "FQBN `{raw}` produced `{error}`"
        );
    }
}

#[test]
fn resolves_an_installed_package_to_normalized_properties() {
    let fixture = Fixture::new();
    let root = fixture.package("Demo", "dummy", "1.2.3", MBED_STYLE_BOARDS, DEMO_PLATFORM);
    let fqbn = Fqbn::parse("Demo:dummy:demo").expect("parse");
    let resolved = resolve(fixture.path(), &fqbn, None).expect("resolve");

    assert_eq!(resolved.package.version(), "1.2.3");
    assert_eq!(resolved.package.root(), &root);
    assert_eq!(resolved.fqbn, fqbn);
    assert_eq!(
        resolved.board_props.get("mcu").map(String::as_str),
        Some("cortex-m4")
    );
    assert_eq!(
        resolved.board_props.get("variant").map(String::as_str),
        Some("DEMO_BOARD")
    );
    assert_eq!(
        resolved.board_props.get("board").map(String::as_str),
        Some("DEMO_BOARD")
    );
    // `platform.txt` is exposed verbatim, references unexpanded.
    assert_eq!(
        resolved.platform_props.get("name").map(String::as_str),
        Some("Demo Dummy Core")
    );
    assert_eq!(
        resolved.platform_props.get("version").map(String::as_str),
        Some("1.2.3")
    );
    assert_eq!(
        resolved
            .platform_props
            .get("compiler.path")
            .map(String::as_str),
        Some("{runtime.tools.arm-none-eabi-gcc.path}/bin/")
    );

    // The same properties through the existing `boards.txt` constructor.
    let board = resolved.board_config().expect("board config");
    assert_eq!(board.mcu, "cortex-m4");
    assert_eq!(board.variant, "DEMO_BOARD");
    assert_eq!(board.board, "DEMO_BOARD");
}

#[test]
fn applies_fqbn_menu_selections_and_keeps_defaults_otherwise() {
    let fixture = Fixture::new();
    fixture.package("Demo", "dummy", "1.2.3", MENU_BOARDS, DEMO_PLATFORM);

    let fast = resolve(
        fixture.path(),
        &Fqbn::parse("Demo:dummy:demo:cpu=fast").expect("parse"),
        None,
    )
    .expect("resolve fast");
    assert_eq!(
        fast.board_props.get("f_cpu").map(String::as_str),
        Some("16000000L")
    );
    assert_eq!(
        fast.board_props.get("maximum_size").map(String::as_str),
        Some("32256")
    );

    let slow = resolve(
        fixture.path(),
        &Fqbn::parse("Demo:dummy:demo:cpu=slow").expect("parse"),
        None,
    )
    .expect("resolve slow");
    assert_eq!(
        slow.board_props.get("f_cpu").map(String::as_str),
        Some("8000000L")
    );
    assert_eq!(
        slow.board_props.get("maximum_size").map(String::as_str),
        Some("30720")
    );

    // No menu named: Arduino's rule is that a menu's FIRST declared option is
    // the default, and that option's properties win over the board's own keys.
    let default = resolve(
        fixture.path(),
        &Fqbn::parse("Demo:dummy:demo").expect("parse"),
        None,
    )
    .expect("resolve default");
    assert_eq!(
        default.board_props.get("f_cpu").map(String::as_str),
        Some("8000000L")
    );
}

/// The control case: an Arduino AVR board resolved by FQBN must work with no
/// vendor-specific assumption (acceptance criterion 5).
#[test]
fn resolves_an_arduino_uno_control_fqbn() {
    let fixture = Fixture::new();
    fixture.package(
        "arduino",
        "avr",
        "1.8.6",
        MENU_BOARDS,
        "name=Arduino AVR Boards\nversion=1.8.6\nrecipe.c.o.pattern=\"{compiler.path}gcc\" -c \"{source_file}\"\n",
    );
    let resolved = resolve(
        fixture.path(),
        &Fqbn::parse("arduino:avr:demo:cpu=fast").expect("parse"),
        None,
    )
    .expect("resolve");
    assert_eq!(resolved.package.vendor(), "arduino");
    assert_eq!(resolved.package.architecture(), "avr");
    assert_eq!(
        resolved.platform_props.get("name").map(String::as_str),
        Some("Arduino AVR Boards")
    );
    assert_eq!(resolved.board_config().expect("config").mcu, "atmega328p");
}

#[test]
fn demands_an_explicit_version_when_several_are_installed() {
    let fixture = Fixture::new();
    fixture.package("Demo", "dummy", "1.2.3", MBED_STYLE_BOARDS, DEMO_PLATFORM);
    fixture.package("Demo", "dummy", "1.3.0", MBED_STYLE_BOARDS, DEMO_PLATFORM);
    let fqbn = Fqbn::parse("Demo:dummy:demo").expect("parse");

    let error = resolve(fixture.path(), &fqbn, None).expect_err("ambiguous");
    let message = error.to_string();
    assert!(message.contains("2 versions"), "message: {message}");
    assert!(message.contains("1.2.3, 1.3.0"), "message: {message}");
    assert!(
        message.contains("pass the version explicitly"),
        "message: {message}"
    );

    let picked = resolve(fixture.path(), &fqbn, Some("1.3.0")).expect("explicit");
    assert_eq!(picked.package.version(), "1.3.0");

    let missing = resolve(fixture.path(), &fqbn, Some("9.9.9")).expect_err("missing");
    assert!(
        missing
            .to_string()
            .contains("version `9.9.9` is not installed"),
        "message: {missing}"
    );
}

#[test]
fn names_the_architecture_and_the_installed_ones_when_the_package_is_absent() {
    let fixture = Fixture::new();
    fixture.package("Demo", "dummy", "1.2.3", MBED_STYLE_BOARDS, DEMO_PLATFORM);
    let error = ArduinoPackage::locate(
        fixture.path(),
        &Fqbn::parse("Demo:mbed:demo").expect("parse"),
        None,
    )
    .expect_err("absent architecture");
    let message = error.to_string();
    assert!(
        message.contains("architecture `mbed` is not installed"),
        "{message}"
    );
    assert!(
        message.contains("installed architectures: dummy"),
        "{message}"
    );
    assert!(message.contains("Demo:mbed:demo"), "{message}");
}

#[test]
fn names_the_unknown_board_and_lists_the_defined_ones() {
    let fixture = Fixture::new();
    fixture.package("Demo", "dummy", "1.2.3", MBED_STYLE_BOARDS, DEMO_PLATFORM);
    let error = resolve(
        fixture.path(),
        &Fqbn::parse("Demo:dummy:nosuchboard").expect("parse"),
        None,
    )
    .expect_err("unknown board");
    let message = error.to_string();
    assert!(
        message.contains("board `nosuchboard` is not defined"),
        "{message}"
    );
    assert!(message.contains("1 defined: demo"), "{message}");
}

#[test]
fn names_the_available_menus_and_options_on_a_bad_selection() {
    let fixture = Fixture::new();
    fixture.package("Demo", "dummy", "1.2.3", MENU_BOARDS, DEMO_PLATFORM);

    let bad_menu = resolve(
        fixture.path(),
        &Fqbn::parse("Demo:dummy:demo:clock=fast").expect("parse"),
        None,
    )
    .expect_err("unknown menu");
    assert!(
        bad_menu
            .to_string()
            .contains("has no menu `clock` (available menus: cpu)"),
        "{bad_menu}"
    );

    let bad_option = resolve(
        fixture.path(),
        &Fqbn::parse("Demo:dummy:demo:cpu=turbo").expect("parse"),
        None,
    )
    .expect_err("unknown option");
    assert!(
        bad_option
            .to_string()
            .contains("menu `cpu` has no option `turbo` (available options: slow, fast)"),
        "{bad_option}"
    );

    // A board with no menus at all says so instead of listing nothing.
    fixture.package("Demo", "plain", "1.0.0", MBED_STYLE_BOARDS, DEMO_PLATFORM);
    let no_menu = resolve(
        fixture.path(),
        &Fqbn::parse("Demo:plain:demo:cpu=fast").expect("parse"),
        None,
    )
    .expect_err("no menus");
    assert!(
        no_menu.to_string().contains("the board declares no menus"),
        "{no_menu}"
    );
}

#[test]
fn names_the_missing_package_file() {
    let fixture = Fixture::new();
    let root = fixture.package("Demo", "dummy", "1.2.3", MBED_STYLE_BOARDS, DEMO_PLATFORM);
    fs::remove_file(root.join(PLATFORM_TXT).as_path()).expect("remove platform.txt");
    let error = resolve(
        fixture.path(),
        &Fqbn::parse("Demo:dummy:demo").expect("parse"),
        None,
    )
    .expect_err("missing platform.txt");
    let message = error.to_string();
    assert!(message.contains("build recipes"), "{message}");
    assert!(message.contains(PLATFORM_TXT), "{message}");
}

#[test]
fn parses_platform_properties_and_skips_comments() {
    let props = parse_properties("\n# comment\nname=Core\nversion=1.0.0\nempty=\nno_equals\n");
    assert_eq!(props.get("name").map(String::as_str), Some("Core"));
    assert_eq!(props.get("version").map(String::as_str), Some("1.0.0"));
    assert_eq!(props.get("empty").map(String::as_str), Some(""));
    assert!(!props.contains_key("no_equals"));
    assert!(!props.contains_key("# comment"));
}

/// Follow-up 2's rule, positive case: the package's own `build.mcu` names a
/// chip, so it claims exactly the orchestrator the bundled board database maps
/// that chip to — no FQBN-specific table.
#[test]
fn a_chip_named_fqbn_claims_the_avr_orchestrator() {
    let fixture = Fixture::new();
    fixture.package("arduino", "avr", "1.8.6", MENU_BOARDS, DEMO_PLATFORM);
    let resolved = resolve(
        fixture.path(),
        &Fqbn::parse("arduino:avr:demo:cpu=fast").expect("parse"),
        None,
    )
    .expect("resolve");
    assert_eq!(resolved.platform().expect("platform"), Platform::AtmelAvr);
}

#[test]
fn a_chip_named_esp32_fqbn_claims_the_espressif_orchestrator() {
    let fixture = Fixture::new();
    fixture.package("espressif", "esp32", "3.3.12", ESP32_BOARDS, DEMO_PLATFORM);
    let resolved = resolve(
        fixture.path(),
        &Fqbn::parse("espressif:esp32:demo").expect("parse"),
        None,
    )
    .expect("resolve");
    assert_eq!(
        resolved.platform().expect("platform"),
        Platform::Espressif32
    );
}

/// The measured Seeed shape: `build.mcu=cortex-m4` names a CPU **core**, which
/// more than one orchestrator could target, so the package claims nothing and
/// the refusal names the identity, the architecture and the core.
#[test]
fn an_arm_core_mcu_claims_no_orchestrator_and_names_the_core() {
    let fixture = Fixture::new();
    fixture.package(
        "Seeeduino",
        "mbed",
        "2.9.3",
        MBED_STYLE_BOARDS,
        DEMO_PLATFORM,
    );
    let resolved = resolve(
        fixture.path(),
        &Fqbn::parse("Seeeduino:mbed:demo").expect("parse"),
        None,
    )
    .expect("resolve");

    let error = resolved
        .platform()
        .expect_err("cortex-m4 must not select an orchestrator");
    let message = error.to_string();
    assert!(
        message.contains("Seeeduino:mbed:demo"),
        "message must name the identity: {message}"
    );
    assert!(
        message.contains("architecture `mbed`"),
        "message must name the architecture: {message}"
    );
    assert!(
        message.contains("build.mcu=cortex-m4"),
        "message must name the declared mcu: {message}"
    );
    assert!(
        message.contains("is a CPU core"),
        "message must explain why a core cannot pick an orchestrator: {message}"
    );
    assert!(
        message.contains("must also name the chip"),
        "message must say what the package has to add: {message}"
    );
}
