//! Tests for [`super`] (`fbuild fqbn`, FastLED/fbuild#1298).
//!
//! Every resolution case builds a real package tree under a temporary Arduino
//! data dir and drives [`super::resolve_and_render`] / [`super::run`] — the
//! real entry points — so the CLI surface is proven end to end, not the
//! helpers in isolation.

use std::fs;
use std::path::Path;

use fbuild_core::path::NormalizedPath;
use tempfile::TempDir;

use super::{
    CompileQuery, FqbnQuery, conventional_data_dirs, prepare, resolve_and_render, run,
    sources_and_render,
};

pub(super) const MENU_BOARDS: &str = "\
demo.name=Demo Board
demo.build.mcu=atmega328p
demo.build.f_cpu=16000000L
demo.build.board=DEMO_AVR
demo.build.core=arduino
demo.menu.cpu.slow=Slow
demo.menu.cpu.slow.build.f_cpu=8000000L
demo.menu.cpu.fast=Fast
demo.menu.cpu.fast.build.f_cpu=20000000L
";

const DEMO_PLATFORM: &str = "\
name=Demo Dummy Core
version=1.2.3
compiler.path={runtime.tools.arm-none-eabi-gcc.path}/bin/
compiler.c.cmd=arm-none-eabi-gcc
recipe.c.o.pattern=\"{compiler.path}{compiler.c.cmd}\" -c \"{source_file}\"
";

/// The compiler chain the measured Seeed core declares: the platform points at
/// a board property, which points at a versioned installed tool.
const MBED_CHAIN_BOARDS: &str = "\
demo.name=Demo Board
demo.build.mcu=cortex-m4
demo.build.crossprefix=arm-none-eabi-
demo.build.compiler_path={runtime.tools.arm-none-eabi-gcc-7-2017q4.path}/bin/
demo.build.board=DEMO_CORE
demo.build.core=arduino
demo.build.variant=DEMO_BOARD
";

const MBED_CHAIN_PLATFORM: &str = "\
name=Demo Mbed Core
version=2.9.3
compiler.path={build.compiler_path}
compiler.c.cmd={build.crossprefix}gcc
recipe.c.o.pattern=\"{compiler.path}{compiler.c.cmd}\"
";

/// A vendor core shaped like the measured `Seeeduino:mbed@2.9.3`: its MCU is
/// named by ARM core, not by chip.
const CORE_MCU_BOARDS: &str = "\
demo.name=Demo Board
demo.build.mcu=cortex-m4
demo.build.f_cpu=64000000L
demo.build.board=DEMO_CORE
demo.build.core=arduino
demo.build.variant=DEMO_BOARD
";

/// A temporary Arduino data dir.
pub(super) struct Fixture {
    dir: TempDir,
}

impl Fixture {
    pub(super) fn new() -> Self {
        Self {
            dir: TempDir::new().expect("temp dir"),
        }
    }

    pub(super) fn root(&self) -> NormalizedPath {
        NormalizedPath::new(self.dir.path())
    }

    pub(super) fn path(&self) -> &Path {
        self.dir.path()
    }

    /// Write `packages/<vendor>/hardware/<architecture>/<version>/`.
    pub(super) fn package(&self, version: &str) {
        self.package_with(MENU_BOARDS, version);
    }

    /// The same, with a caller-supplied `boards.txt`.
    pub(super) fn package_with(&self, boards_txt: &str, version: &str) {
        self.package_full(boards_txt, DEMO_PLATFORM, version);
    }

    /// The same, with a caller-supplied `boards.txt` *and* `platform.txt`.
    pub(super) fn package_full(&self, boards_txt: &str, platform_txt: &str, version: &str) {
        let root = self
            .root()
            .join("packages")
            .join("Demo")
            .join("hardware")
            .join("dummy")
            .join(version);
        fs::create_dir_all(root.as_path()).expect("package dir");
        fs::write(root.join("boards.txt").as_path(), boards_txt).expect("boards.txt");
        fs::write(root.join("platform.txt").as_path(), platform_txt).expect("platform.txt");
    }

    /// Install `packages/Demo/tools/arm-none-eabi-gcc/<version>/bin/`, the
    /// layout an Arduino package install produces, and return the compiler.
    pub(super) fn gcc_tool(&self, version: &str) -> NormalizedPath {
        let bin = self
            .root()
            .join("packages")
            .join("Demo")
            .join("tools")
            .join("arm-none-eabi-gcc")
            .join(version)
            .join("bin");
        fs::create_dir_all(bin.as_path()).expect("tool dir");
        let cc = bin.join("arm-none-eabi-gcc");
        fs::write(cc.as_path(), "#!/bin/sh\n").expect("compiler");
        cc
    }

    pub(super) fn query(&self, raw: &str, version: Option<&str>, json: bool) -> String {
        let data_dir = self.path().to_string_lossy().to_string();
        let query = FqbnQuery {
            raw,
            version,
            data_dir: Some(data_dir.as_str()),
            json,
            recipe: None,
            props: &[],
            sketch: None,
            library_roots: &[],
        };
        resolve_and_render(&query).expect("resolution")
    }
}

#[test]
fn text_output_is_sorted_key_value_lines() {
    let fixture = Fixture::new();
    fixture.package("1.2.3");
    let text = fixture.query("Demo:dummy:demo", Some("1.2.3"), false);

    let lines: Vec<&str> = text.lines().filter(|line| !line.starts_with('#')).collect();
    assert!(lines.contains(&"fqbn=Demo:dummy:demo"), "{text}");
    assert!(lines.contains(&"vendor=Demo"), "{text}");
    assert!(lines.contains(&"architecture=dummy"), "{text}");
    assert!(lines.contains(&"board_id=demo"), "{text}");
    assert!(lines.contains(&"package_version=1.2.3"), "{text}");
    assert!(
        lines.contains(&"orchestrator=atmelavr"),
        "a chip-named board claims its orchestrator: {text}"
    );
    assert!(lines.contains(&"board.build.mcu=atmega328p"), "{text}");
    assert!(lines.contains(&"platform.name=Demo Dummy Core"), "{text}");
    assert!(
        lines.contains(&"platform.compiler.c.cmd=arm-none-eabi-gcc"),
        "{text}"
    );
    // Verbatim platform properties keep their `{…}` references unexpanded.
    assert!(text.contains("{source_file}"), "{text}");

    let property_lines: Vec<&str> = text
        .lines()
        .filter(|line| line.starts_with("board.") || line.starts_with("platform."))
        .collect();
    let mut sorted = property_lines.clone();
    sorted.sort_unstable();
    assert_eq!(property_lines, sorted, "property lines must be sorted");
}

#[test]
fn the_first_declared_menu_option_is_the_default() {
    let fixture = Fixture::new();
    fixture.package("1.2.3");
    // No menu named: the first declared option (`slow`) applies, and its
    // property overrides the board-level `build.f_cpu`.
    let text = fixture.query("Demo:dummy:demo", Some("1.2.3"), false);
    assert!(text.contains("board.build.f_cpu=8000000L"), "{text}");
}

#[test]
fn an_explicit_menu_option_is_applied() {
    let fixture = Fixture::new();
    fixture.package("1.2.3");
    let text = fixture.query("Demo:dummy:demo:cpu=fast", Some("1.2.3"), false);
    assert!(text.contains("board.build.f_cpu=20000000L"), "{text}");
}

#[test]
fn an_unknown_menu_option_names_the_available_ones() {
    let fixture = Fixture::new();
    fixture.package("1.2.3");
    let data_dir = fixture.path().to_string_lossy().to_string();
    let query = FqbnQuery {
        raw: "Demo:dummy:demo:cpu=turbo",
        version: Some("1.2.3"),
        data_dir: Some(data_dir.as_str()),
        json: false,
        recipe: None,
        props: &[],
        sketch: None,
        library_roots: &[],
    };
    let error = resolve_and_render(&query).expect_err("unknown option must fail");
    assert!(error.contains("has no option `turbo`"), "{error}");
    assert!(error.contains("slow, fast"), "{error}");
}

#[test]
fn json_output_carries_both_property_maps() {
    let fixture = Fixture::new();
    fixture.package("1.2.3");
    let text = fixture.query("Demo:dummy:demo:cpu=fast", Some("1.2.3"), true);
    let document: serde_json::Value = serde_json::from_str(&text).expect("json");
    assert_eq!(document["fqbn"], "Demo:dummy:demo:cpu=fast");
    assert_eq!(document["board_id"], "demo");
    assert_eq!(document["orchestrator"], "atmelavr");
    assert_eq!(document["orchestrator_error"], serde_json::Value::Null);
    assert_eq!(document["board_properties"]["build.f_cpu"], "20000000L");
    assert_eq!(document["platform_properties"]["version"], "1.2.3");
}

#[test]
fn several_installed_versions_are_refused_without_one_named() {
    let fixture = Fixture::new();
    fixture.package("1.2.3");
    fixture.package("1.3.0");
    let data_dir = fixture.path().to_string_lossy().to_string();
    let query = FqbnQuery {
        raw: "Demo:dummy:demo",
        version: None,
        data_dir: Some(data_dir.as_str()),
        json: false,
        recipe: None,
        props: &[],
        sketch: None,
        library_roots: &[],
    };
    let error = resolve_and_render(&query).expect_err("ambiguous version must fail");
    assert!(error.contains("pass the version explicitly"), "{error}");
    assert!(
        error.contains("1.2.3") && error.contains("1.3.0"),
        "{error}"
    );

    let pinned = FqbnQuery {
        raw: "Demo:dummy:demo",
        version: Some("1.3.0"),
        data_dir: Some(data_dir.as_str()),
        json: false,
        recipe: None,
        props: &[],
        sketch: None,
        library_roots: &[],
    };
    let text = resolve_and_render(&pinned).expect("explicit version resolves");
    assert!(text.contains("package_version=1.3.0"), "{text}");
}

#[test]
fn a_missing_board_is_named() {
    let fixture = Fixture::new();
    fixture.package("1.2.3");
    let data_dir = fixture.path().to_string_lossy().to_string();
    let query = FqbnQuery {
        raw: "Demo:dummy:nosuchboard",
        version: Some("1.2.3"),
        data_dir: Some(data_dir.as_str()),
        json: false,
        recipe: None,
        props: &[],
        sketch: None,
        library_roots: &[],
    };
    let error = resolve_and_render(&query).expect_err("unknown board must fail");
    assert!(error.contains("board `nosuchboard`"), "{error}");
    assert!(error.contains("demo"), "{error}");
}

#[test]
fn a_malformed_fqbn_names_the_input() {
    let fixture = Fixture::new();
    let data_dir = fixture.path().to_string_lossy().to_string();
    let query = FqbnQuery {
        raw: "Demo:dummy",
        version: None,
        data_dir: Some(data_dir.as_str()),
        json: false,
        recipe: None,
        props: &[],
        sketch: None,
        library_roots: &[],
    };
    let error = resolve_and_render(&query).expect_err("malformed FQBN must fail");
    assert!(error.contains("Demo:dummy"), "{error}");
}

#[test]
fn a_missing_data_dir_says_where_fbuild_looked() {
    let fixture = Fixture::new();
    let missing = fixture.root().join("no-such-dir").display_slash();
    let query = FqbnQuery {
        raw: "Demo:dummy:demo",
        version: None,
        data_dir: Some(missing.as_str()),
        json: false,
        recipe: None,
        props: &[],
        sketch: None,
        library_roots: &[],
    };
    let error = resolve_and_render(&query).expect_err("missing data dir must fail");
    assert!(error.contains(&missing), "{error}");
    assert!(error.contains("--arduino-data-dir"), "{error}");
}

#[test]
fn conventional_data_dirs_follow_the_documented_order() {
    let ordered = conventional_data_dirs(
        Some("/local".to_string()),
        Some("/home".to_string()),
        Some("/profile".to_string()),
    );
    let rendered: Vec<String> = ordered.iter().map(NormalizedPath::display_slash).collect();
    assert_eq!(
        rendered,
        vec![
            "/local/Arduino15",
            "/home/.arduino15",
            "/profile/.arduino15"
        ]
    );

    // A host without LOCALAPPDATA simply skips it.
    let posix_only = conventional_data_dirs(None, Some("/home".to_string()), None);
    assert_eq!(posix_only.len(), 1);
    assert_eq!(posix_only[0].display_slash(), "/home/.arduino15");
}

#[test]
fn an_explicit_data_dir_wins_even_when_it_does_not_exist() {
    // Regression: `~/.arduino15` exists on this host, so a "first existing
    // candidate wins" rule silently ignored `--arduino-data-dir` and resolved
    // the wrong install. The flag is authoritative, and the error names it.
    let fixture = Fixture::new();
    let missing = fixture.root().join("no-such-dir").display_slash();
    let query = FqbnQuery {
        raw: "Demo:dummy:demo",
        version: None,
        data_dir: Some(missing.as_str()),
        json: false,
        recipe: None,
        props: &[],
        sketch: None,
        library_roots: &[],
    };
    let error = resolve_and_render(&query).expect_err("missing data dir must fail");
    assert!(error.contains(&missing), "{error}");
    assert!(!error.contains(".arduino15"), "{error}");
}

#[test]
fn run_reports_success_and_failure_as_exit_codes() {
    let fixture = Fixture::new();
    fixture.package("1.2.3");
    let data_dir = fixture.path().to_string_lossy().to_string();
    let ok = FqbnQuery {
        raw: "Demo:dummy:demo",
        version: Some("1.2.3"),
        data_dir: Some(data_dir.as_str()),
        json: true,
        recipe: None,
        props: &[],
        sketch: None,
        library_roots: &[],
    };
    assert_eq!(run(&ok, None), 0, "a resolved FQBN exits 0");

    let bad = FqbnQuery {
        raw: "Demo:dummy:nosuchboard",
        version: Some("1.2.3"),
        data_dir: Some(data_dir.as_str()),
        json: false,
        recipe: None,
        props: &[],
        sketch: None,
        library_roots: &[],
    };
    assert_eq!(run(&bad, None), 1, "an unresolved FQBN exits 1");
}

/// A core-named MCU claims no orchestrator: the query still succeeds and lists
/// the properties, and the refusal is reported beside them (follow-up 2's
/// measured Seeed shape).
#[test]
fn a_core_named_mcu_reports_the_refusal_beside_the_properties() {
    let fixture = Fixture::new();
    fixture.package_with(CORE_MCU_BOARDS, "2.9.3");
    let text = fixture.query("Demo:dummy:demo", None, false);
    let lines: Vec<&str> = text.lines().collect();
    assert!(lines.contains(&"board.build.mcu=cortex-m4"), "{text}");
    assert!(
        !text.contains("orchestrator="),
        "a core must not claim an orchestrator: {text}"
    );
    let error = lines
        .iter()
        .find_map(|line| line.strip_prefix("orchestrator_error="))
        .unwrap_or_else(|| panic!("no orchestrator_error line: {text}"));
    assert!(error.contains("build.mcu=cortex-m4"), "{error}");
    assert!(error.contains("is a CPU core"), "{error}");
}

#[test]
fn a_core_named_mcu_reports_the_refusal_in_json() {
    let fixture = Fixture::new();
    fixture.package_with(CORE_MCU_BOARDS, "2.9.3");
    let text = fixture.query("Demo:dummy:demo", None, true);
    let document: serde_json::Value = serde_json::from_str(&text).expect("json");
    assert_eq!(document["orchestrator"], serde_json::Value::Null);
    let error = document["orchestrator_error"]
        .as_str()
        .expect("orchestrator_error is a string");
    assert!(error.contains("cortex-m4"), "{error}");
}

/// Follow-up 2's second half: the compiler a package's own recipes name, in
/// the shape the measured Seeed core declares it (`compiler.path` →
/// `build.compiler_path` → `{runtime.tools.*.path}`).
#[test]
fn the_toolchain_line_names_the_compiler_and_its_tool() {
    let fixture = Fixture::new();
    fixture.package_full(MBED_CHAIN_BOARDS, MBED_CHAIN_PLATFORM, "2.9.3");
    let cc = fixture.gcc_tool("7-2017q4");
    let text = fixture.query("Demo:dummy:demo", None, false);
    let lines: Vec<&str> = text.lines().collect();
    assert!(
        lines.contains(&"toolchain=arm-none-eabi-gcc@7-2017q4"),
        "{text}"
    );
    assert!(
        lines.contains(&format!("compiler={}", cc.display_slash()).as_str()),
        "{text}"
    );
    assert!(
        !text.contains("toolchain_error="),
        "a resolved compiler must not report an error: {text}"
    );
}

#[test]
fn a_missing_toolchain_is_reported_beside_the_properties() {
    let fixture = Fixture::new();
    fixture.package_full(MBED_CHAIN_BOARDS, MBED_CHAIN_PLATFORM, "2.9.3");
    let text = fixture.query("Demo:dummy:demo", None, false);
    assert!(text.contains("toolchain_error="), "{text}");
    assert!(
        text.contains("needs tool `arm-none-eabi-gcc-7-2017q4`"),
        "{text}"
    );
    // The properties remain the answer.
    assert!(text.contains("board.build.mcu=cortex-m4"), "{text}");
    assert!(!text.contains("\ntoolchain="), "{text}");
}

#[test]
fn the_toolchain_is_reported_in_json() {
    let fixture = Fixture::new();
    fixture.package_full(MBED_CHAIN_BOARDS, MBED_CHAIN_PLATFORM, "2.9.3");
    let cc = fixture.gcc_tool("7-2017q4");
    let text = fixture.query("Demo:dummy:demo", None, true);
    let document: serde_json::Value = serde_json::from_str(&text).expect("json");
    assert_eq!(document["toolchain"]["label"], "arm-none-eabi-gcc@7-2017q4");
    assert_eq!(
        document["toolchain"]["compiler"],
        cc.display_slash().as_str()
    );
    assert_eq!(document["toolchain"]["tools"][0]["packager"], "Demo");
    assert_eq!(document["toolchain"]["tools"][0]["version"], "7-2017q4");
    assert_eq!(document["toolchain_error"], serde_json::Value::Null);
}

#[test]
fn a_missing_toolchain_is_null_in_json() {
    let fixture = Fixture::new();
    fixture.package_full(MBED_CHAIN_BOARDS, MBED_CHAIN_PLATFORM, "2.9.3");
    let text = fixture.query("Demo:dummy:demo", None, true);
    let document: serde_json::Value = serde_json::from_str(&text).expect("json");
    assert_eq!(document["toolchain"], serde_json::Value::Null);
    let error = document["toolchain_error"]
        .as_str()
        .expect("toolchain_error is a string");
    assert!(error.contains("arm-none-eabi-gcc-7-2017q4"), "{error}");
}

// ---- `fqbn --install` (FastLED/fbuild#1298 cell 3) ----

/// Parse on an 8 MiB thread, the stack `main` gets: building and validating
/// clap's tree for `fqbn` overflows Windows' default test-thread stack.
fn parse_on_main_sized_stack(
    args: &'static [&'static str],
) -> Result<crate::cli::args::Cli, String> {
    use clap::Parser;
    std::thread::Builder::new()
        .stack_size(8 * 1024 * 1024)
        .spawn(move || crate::cli::args::Cli::try_parse_from(args).map_err(|e| e.to_string()))
        .expect("spawn parser thread")
        .join()
        .expect("parser thread panicked")
}

#[test]
fn the_install_flags_parse_into_the_fqbn_command() {
    use crate::cli::args::Commands;
    let cli = parse_on_main_sized_stack(&[
        "fbuild",
        "fqbn",
        "Demo:dummy:demo",
        "--install",
        "--package-index",
        "/tmp/index.json",
    ])
    .expect("the install flags must parse");
    match cli.command {
        Some(Commands::Fqbn {
            install,
            package_index,
            ..
        }) => {
            assert!(install, "--install must set the flag");
            assert_eq!(package_index.as_deref(), Some("/tmp/index.json"));
        }
        _ => panic!("expected the fqbn command variant"),
    }
}

#[test]
fn install_without_a_package_index_is_refused_by_the_parser() {
    let message = parse_on_main_sized_stack(&["fbuild", "fqbn", "Demo:dummy:demo", "--install"])
        .err()
        .expect("--install without --package-index must not parse");
    assert!(message.contains("package-index"), "got: {message}");
}

#[tokio::test]
async fn install_names_a_missing_package_index() {
    let error = super::install_and_render(&super::FqbnInstall {
        raw: "Demo:dummy:demo",
        version: None,
        data_dir: Some("/tmp/fbuild-fqbn-install-missing"),
        index: "/tmp/fbuild-no-such-index.json",
        json: false,
    })
    .await
    .expect_err("a missing index must be refused");
    // The index path is rendered with the host separator (`\tmp\...` on
    // Windows), so match the message and the file name separately.
    assert!(
        error.contains("cannot read package index ") && error.contains("fbuild-no-such-index.json"),
        "got: {error}"
    );
}

#[test]
fn install_render_reports_state_and_destination() {
    use fbuild_build::fqbn_install::{InstallReport, StepOutcome};
    use fbuild_core::path::NormalizedPath;
    let report = InstallReport {
        steps: vec![
            StepOutcome {
                target: "Demo:dummy@1.2.3".to_string(),
                destination: NormalizedPath::from("/tmp/data/packages/Demo/hardware/dummy/1.2.3"),
                reused: false,
                downloaded_bytes: 111,
            },
            StepOutcome {
                target: "Demo:demo-gcc@9.9".to_string(),
                destination: NormalizedPath::from("/tmp/data/packages/Demo/tools/demo-gcc/9.9"),
                reused: true,
                downloaded_bytes: 0,
            },
        ],
    };
    let text = report.render();
    assert!(
        text.contains("target=Demo:dummy@1.2.3 state=installed"),
        "got: {text}"
    );
    assert!(
        text.contains("target=Demo:demo-gcc@9.9 state=reused"),
        "got: {text}"
    );
    assert!(text.contains("bytes=111"), "got: {text}");
}

#[test]
fn recipe_output_prints_the_expanded_command() {
    let fixture = Fixture::new();
    fixture.package("1.2.3");
    let cc = fixture.gcc_tool("1.2.3");
    let data_dir = fixture.path().to_string_lossy().to_string();
    let props = vec!["source_file=/w/Blink.c".to_string()];
    let query = FqbnQuery {
        raw: "Demo:dummy:demo",
        version: Some("1.2.3"),
        data_dir: Some(data_dir.as_str()),
        json: false,
        recipe: Some("recipe.c.o.pattern"),
        props: &props,
        sketch: None,
        library_roots: &[],
    };
    let text = resolve_and_render(&query).expect("resolution");
    assert!(text.contains("recipe=recipe.c.o.pattern"), "{text}");
    assert!(
        text.contains(&format!(
            "command=\"{}\" -c \"/w/Blink.c\"",
            cc.display_slash()
        )),
        "{text}"
    );
    // The properties are still the answer, so they are still printed.
    assert!(text.contains("orchestrator=atmelavr"), "{text}");
}

#[test]
fn recipe_json_carries_the_argv() {
    let fixture = Fixture::new();
    fixture.package("1.2.3");
    let cc = fixture.gcc_tool("1.2.3");
    let data_dir = fixture.path().to_string_lossy().to_string();
    let query = FqbnQuery {
        raw: "Demo:dummy:demo",
        version: Some("1.2.3"),
        data_dir: Some(data_dir.as_str()),
        json: true,
        recipe: Some("recipe.c.o.pattern"),
        props: &["source_file=/w/Blink.c".to_string()],
        sketch: None,
        library_roots: &[],
    };
    let text = resolve_and_render(&query).expect("resolution");
    let document: serde_json::Value = serde_json::from_str(&text).expect("json");
    let argv = document["recipe"]["argv"]
        .as_array()
        .expect("argv must be an array");
    assert_eq!(argv[0].as_str(), Some(cc.display_slash().as_str()));
    assert_eq!(argv[1].as_str(), Some("-c"));
    assert_eq!(argv[2].as_str(), Some("/w/Blink.c"));
    assert_eq!(
        document["recipe"]["key"].as_str(),
        Some("recipe.c.o.pattern")
    );
}

#[test]
fn a_malformed_prop_is_a_caller_error() {
    let fixture = Fixture::new();
    fixture.package("1.2.3");
    fixture.gcc_tool("1.2.3");
    let data_dir = fixture.path().to_string_lossy().to_string();
    let query = FqbnQuery {
        raw: "Demo:dummy:demo",
        version: Some("1.2.3"),
        data_dir: Some(data_dir.as_str()),
        json: false,
        recipe: Some("recipe.c.o.pattern"),
        props: &["source_file".to_string()],
        sketch: None,
        library_roots: &[],
    };
    let error = resolve_and_render(&query).expect_err("malformed prop must fail");
    assert!(
        error.contains("--prop `source_file` is not `key=value`"),
        "{error}"
    );
}

#[test]
fn a_recipe_that_cannot_expand_is_reported_in_band() {
    let fixture = Fixture::new();
    fixture.package("1.2.3");
    fixture.gcc_tool("1.2.3");
    let data_dir = fixture.path().to_string_lossy().to_string();
    let query = FqbnQuery {
        raw: "Demo:dummy:demo",
        version: Some("1.2.3"),
        data_dir: Some(data_dir.as_str()),
        json: false,
        recipe: Some("recipe.c.o.pattern"),
        props: &[],
        sketch: None,
        library_roots: &[],
    };
    let text = resolve_and_render(&query).expect("the query itself still succeeds");
    assert!(text.contains("recipe_error="), "{text}");
    assert!(text.contains("source_file"), "{text}");
    assert!(text.contains("orchestrator=atmelavr"), "{text}");
}

/// A core library plus the board's variant directory, as an installed package
/// has them, and one sketch `.cpp` beside the data dir.
pub(super) fn compile_fixture(fixture: &Fixture) -> (NormalizedPath, NormalizedPath) {
    let package = fixture
        .root()
        .join("packages")
        .join("Demo")
        .join("hardware")
        .join("dummy")
        .join("1.2.3");
    let core = package.join("cores").join("arduino");
    fs::create_dir_all(core.as_path()).expect("core dir");
    fs::write(core.join("wiring.c").as_path(), "int wiring;\n").expect("core source");
    fs::write(core.join("Print.h").as_path(), "#pragma once\n").expect("core header");
    let variant = package.join("variants").join("DEMO_BOARD");
    fs::create_dir_all(variant.as_path()).expect("variant dir");
    let sketch = fixture.root().join("sketch");
    fs::create_dir_all(sketch.as_path()).expect("sketch dir");
    fs::write(sketch.join("Blink.cpp").as_path(), "int blink;\n").expect("sketch source");
    (core, sketch)
}

#[test]
fn compile_plan_is_printed_with_the_derived_properties() {
    let fixture = Fixture::new();
    fixture.package("1.2.3");
    fixture.gcc_tool("7-2017q4");
    let (core, sketch) = compile_fixture(&fixture);
    // The demo platform declares only `recipe.c.o.pattern`, so the unit is a
    // C source: the extension is what selects the recipe.
    let source = core.join("wiring.c");
    let object = sketch.join("build").join("wiring.c.o");
    let data_dir = fixture.path().to_string_lossy().to_string();
    let query = FqbnQuery {
        raw: "Demo:dummy:demo",
        version: Some("1.2.3"),
        data_dir: Some(data_dir.as_str()),
        json: false,
        recipe: None,
        props: &[],
        sketch: None,
        library_roots: &[],
    };
    let source_text = source.display_slash();
    let object_text = object.display_slash();
    let plan = CompileQuery {
        source: &source_text,
        object: &object_text,
        includes: &[],
        run: false,
    };
    let prepared = prepare(&query, Some(&plan)).expect("prepared");
    assert_eq!(prepared.exit, 0, "{}", prepared.text);
    let text = prepared.text;
    assert!(text.contains("compile_recipe=recipe.c.o.pattern"), "{text}");
    assert!(
        text.contains(&format!("compile_source={}", source.display_slash())),
        "{text}"
    );
    assert!(
        text.contains(&format!("compile_include.0={}", core.display_slash())),
        "{text}"
    );
    // The command is the package's own recipe, expanded for this board.
    assert!(text.contains("compile_command="), "{text}");
}

#[test]
fn a_sketch_on_a_platform_without_a_cpp_recipe_is_refused_in_band() {
    let fixture = Fixture::new();
    fixture.package("1.2.3");
    fixture.gcc_tool("7-2017q4");
    let (_core, sketch) = compile_fixture(&fixture);
    let source = sketch.join("Blink.ino");
    fs::write(source.as_path(), "void setup() {}\n").expect("sketch");
    let object = sketch.join("build").join("Blink.ino.cpp.o");
    let data_dir = fixture.path().to_string_lossy().to_string();
    let query = FqbnQuery {
        raw: "Demo:dummy:demo",
        version: Some("1.2.3"),
        data_dir: Some(data_dir.as_str()),
        json: false,
        recipe: None,
        props: &[],
        sketch: None,
        library_roots: &[],
    };
    let source_text = source.display_slash();
    let object_text = object.display_slash();
    let plan = CompileQuery {
        source: &source_text,
        object: &object_text,
        includes: &[],
        run: false,
    };
    let prepared = prepare(&query, Some(&plan)).expect("a refusal is in-band");
    assert_eq!(prepared.exit, 1, "{}", prepared.text);
    assert!(
        prepared.text.contains("compile_error="),
        "{}",
        prepared.text
    );
    // The demo platform declares no `recipe.cpp.o.pattern`, so the generated
    // sketch unit cannot be compiled and the refusal names the missing recipe.
    assert!(
        prepared.text.contains("recipe.cpp.o.pattern"),
        "the refusal names the missing recipe: {}",
        prepared.text
    );
    // The resolution is still printed: the properties remain the answer.
    assert!(
        prepared.text.contains("fqbn=Demo:dummy:demo"),
        "{}",
        prepared.text
    );
}

#[test]
fn sources_lists_the_core_library() {
    let fixture = Fixture::new();
    fixture.package("1.2.3");
    fixture.gcc_tool("7-2017q4");
    let (core, _sketch) = compile_fixture(&fixture);
    let data_dir = fixture.path().to_string_lossy().to_string();
    let query = FqbnQuery {
        raw: "Demo:dummy:demo",
        version: Some("1.2.3"),
        data_dir: Some(data_dir.as_str()),
        json: false,
        recipe: None,
        props: &[],
        sketch: None,
        library_roots: &[],
    };
    let text = sources_and_render(&query).expect("sources");
    assert_eq!(
        text.trim(),
        core.join("wiring.c").display_slash(),
        "headers are not sources: {text}"
    );
}

/// The demo platform plus the C++ recipe a sketch needs: a sketch is
/// preprocessed into one `.cpp`, and that recipe is what compiles it.
pub(super) const DEMO_PLATFORM_CPP: &str = "\
name=Demo Dummy Core
version=1.2.3
compiler.path={runtime.tools.arm-none-eabi-gcc.path}/bin/
compiler.c.cmd=arm-none-eabi-gcc
compiler.cpp.cmd=arm-none-eabi-g++
recipe.c.o.pattern=\"{compiler.path}{compiler.c.cmd}\" -c \"{source_file}\"
recipe.cpp.o.pattern=\"{compiler.path}{compiler.cpp.cmd}\" -c \"{source_file}\" -o \"{object_file}\"
";

#[test]
fn a_sketch_is_planned_through_its_preprocessed_unit() {
    let fixture = Fixture::new();
    fixture.package_full(MENU_BOARDS, DEMO_PLATFORM_CPP, "1.2.3");
    fixture.gcc_tool("7-2017q4");
    let (core, sketch) = compile_fixture(&fixture);
    // The real AVR core ships Arduino.h; its presence is what makes the
    // prelude include it.
    fs::write(core.join("Arduino.h").as_path(), "#pragma once\n").expect("Arduino.h");
    let source = sketch.join("Blink.ino");
    fs::write(
        source.as_path(),
        "void setup() { helper(); }\nvoid loop() {}\nvoid helper() {}\n",
    )
    .expect("sketch");
    let object = sketch.join("build").join("Blink.ino.o");
    let data_dir = fixture.path().to_string_lossy().to_string();
    let query = FqbnQuery {
        raw: "Demo:dummy:demo",
        version: Some("1.2.3"),
        data_dir: Some(data_dir.as_str()),
        json: false,
        recipe: None,
        props: &[],
        sketch: None,
        library_roots: &[],
    };
    let source_text = source.display_slash();
    let object_text = object.display_slash();
    let plan = CompileQuery {
        source: &source_text,
        object: &object_text,
        includes: &[],
        run: false,
    };
    let prepared = prepare(&query, Some(&plan)).expect("prepared");
    assert_eq!(prepared.exit, 0, "{}", prepared.text);
    let text = prepared.text;
    assert!(
        text.contains("compile_recipe=recipe.cpp.o.pattern"),
        "{text}"
    );
    assert!(
        text.contains("compile_source=") && text.contains("Blink.ino.cpp"),
        "the compiled unit is the generated one: {text}"
    );
    // The plan is printed, not compiled: `--run` is what spawns anything.
    assert!(!text.contains("compile_exit="), "{text}");
}
