//! `fbuild bloat` end-to-end on a real ESP32-S3 FastLED master project.
//!
//! #434 phases 2+3 acceptance gate (FastLED/fbuild#442), re-landed on `main`
//! for FastLED/fbuild#2654. The project declares nothing but the board, the
//! framework and `lib_deps = FastLED#master`, so the test proves the whole
//! public surface end to end: the native ESP32 orchestrator builds it without
//! PlatformIO, `build_info.json` records the four toolchain paths (#428), and
//! `fbuild bloat <dir>` — no flags, no `--nm`, no `--output-dir` — writes
//! `report.json` + `report.md` into the documented default directory and
//! prints both absolute paths.
//!
//! `#[ignore]`-marked: it clones FastLED master, downloads the xtensa
//! toolchain and framework, links a 6 MB image and demangles every symbol.
//! `.github/workflows/esp32s3-size-parity.yml` runs it once a day:
//!
//! ```text
//! soldr cargo build -p fbuild-daemon --bin fbuild-daemon
//! soldr cargo test -p fbuild-cli --test it bloat_esp32s3_end_to_end:: \
//!     -- --ignored --nocapture --test-threads=1
//! ```

use fbuild_test_support::daemon_isolation::keep_real_stores;
use std::fs;
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

use fbuild_paths::get_project_build_root;
use serde_json::Value;

/// The environment the project declares, and the board it names.
const ENV_NAME: &str = "esp32s3";

/// The pioarduino release FastLED's own `generic-esp` pin selects, so the test
/// measures fbuild's pipeline rather than a framework version drift.
const PLATFORM_URL: &str = "https://github.com/pioarduino/platform-espressif32/releases/download/55.03.35/platform-espressif32.zip";

/// The default report directory's leaf name (`default_report_dir`).
const REPORT_DIR_NAME: &str = "bloat-report";

/// 15-min wall-clock cap for `--ignored` real-toolchain builds
/// (FastLED/fbuild#806). A cold run on CI is ~3 min.
const BUILD_TIMEOUT: Duration = Duration::from_secs(900);

/// The report only reads the ELF, but a cold `nm` + `c++filt` pass over a
/// 3000-symbol ESP32 image with a sidecar graph per symbol is not instant.
const REPORT_TIMEOUT: Duration = Duration::from_secs(300);

/// The sketch #442 describes: FastLED, a single NeoPixel, `FastLED.show()`.
const SKETCH: &str = "#include <Arduino.h>\n\
#include <FastLED.h>\n\
\n\
CRGB leds[1];\n\
\n\
void setup() {\n\
  FastLED.addLeds<NEOPIXEL, 4>(leds, 1);\n\
}\n\
\n\
void loop() {\n\
  leds[0] = CRGB::Red;\n\
  FastLED.show();\n\
  delay(1000);\n\
  leds[0] = CRGB::Black;\n\
  FastLED.show();\n\
  delay(1000);\n\
}\n";

/// Materialise the project skeleton in `project`.
fn scaffold(project: &Path) {
    fs::write(
        project.join("platformio.ini"),
        format!(
            "[env:{ENV_NAME}]\nplatform = {PLATFORM_URL}\nboard = esp32-s3-devkitc-1\nframework = arduino\nlib_deps = https://github.com/FastLED/FastLED#master\n"
        ),
    )
    .expect("write platformio.ini");

    let src = project.join("src");
    fs::create_dir_all(&src).expect("create src");
    fs::write(src.join("main.cpp"), SKETCH).expect("write sketch");
}

/// Run the compiled `fbuild` binary and kill it at `budget`.
///
/// `Command::output()` blocks forever if the spawned process — or the daemon it
/// dials — wedges, and this test drives a real build (FastLED/fbuild#806).
fn run_fbuild(args: &[&str], cwd: &Path, budget: Duration) -> Output {
    // allow-direct-spawn: integration test driver invoking the compiled binary.
    let mut fbuild = Command::new(env!("CARGO_BIN_EXE_fbuild"));
    keep_real_stores(&mut fbuild);
    let mut child = fbuild
        .args(args)
        .current_dir(cwd)
        .env("FBUILD_DEV_MODE", "1")
        .env("FBUILD_NO_UPDATE_CHECK", "1")
        .env("RUST_LOG", "error")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn fbuild");

    let deadline = Instant::now() + budget;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => return child.wait_with_output().expect("wait_with_output"),
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    panic!(
                        "`fbuild {}` did not finish within {budget:?} (FastLED/fbuild#806)",
                        args.join(" ")
                    );
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            Err(e) => panic!("try_wait: {e}"),
        }
    }
}

/// The path `fbuild` printed for `report.json` / `report.md`.
fn printed_path(stdout: &str, leaf: &str) -> String {
    stdout
        .lines()
        .flat_map(|line| line.split_whitespace())
        .find(|token| token.ends_with(leaf))
        .unwrap_or_else(|| panic!("stdout never names {leaf}:\n{stdout}"))
        .to_string()
}

#[test]
#[ignore = "network: clones FastLED master and downloads the ESP32-S3 toolchain + framework"]
fn bloat_reports_a_fastled_master_esp32s3_build_with_no_flags() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let project = tmp.path();
    scaffold(project);

    // 1. The project builds with the native orchestrator (no PlatformIO).
    let build = run_fbuild(&["build", "."], project, BUILD_TIMEOUT);
    assert_eq!(
        build.status.code(),
        Some(0),
        "fbuild build failed:\n{}",
        String::from_utf8_lossy(&build.stderr)
    );

    // 2. #428: the toolchain paths the report resolves without `--nm`.
    let info_path = project.join("build_info.json");
    let build_info: Value = serde_json::from_str(
        &fs::read_to_string(&info_path).expect("fbuild build writes build_info.json"),
    )
    .expect("build_info.json is JSON");
    let env = build_info
        .get(ENV_NAME)
        .unwrap_or_else(|| panic!("build_info.json names {ENV_NAME}: {build_info}"));
    for key in ["nm_path", "cppfilt_path", "readelf_path", "objdump_path"] {
        let value = env.get(key).and_then(Value::as_str).unwrap_or_default();
        assert!(
            !value.is_empty(),
            "build_info.json.{ENV_NAME}.{key} must name the toolchain binary"
        );
    }

    // 3. The turnkey report: no flags, no `--nm`, no `--output-dir`.
    let report = run_fbuild(&["bloat", "."], project, REPORT_TIMEOUT);
    let stdout = String::from_utf8_lossy(&report.stdout);
    assert_eq!(
        report.status.code(),
        Some(0),
        "fbuild bloat failed:\n{}",
        String::from_utf8_lossy(&report.stderr)
    );

    // 4. Both reports landed in the default directory, and stdout names them.
    let expected_dir = get_project_build_root(project)
        .join(ENV_NAME)
        .join(REPORT_DIR_NAME);
    for leaf in ["report.json", "report.md"] {
        let printed = printed_path(&stdout, leaf);
        let expected = expected_dir.join(leaf);
        assert_eq!(
            printed,
            expected.to_string_lossy(),
            "stdout names {leaf} at the default directory"
        );
        assert!(expected.is_file(), "default report directory holds {leaf}");
    }

    // 5. The report describes THIS image, with generous bounds so FastLED
    //    master drift cannot flake it (measured 2026-12-30: image_flash
    //    356683 B, 3078 symbols, 13 output sections).
    let json = fs::read_to_string(expected_dir.join("report.json")).expect("report.json readable");
    let report_json: Value = serde_json::from_str(&json).expect("report.json is JSON");
    let image_flash = report_json["image_flash"].as_u64().unwrap_or_default();
    assert!(
        (200_000..800_000).contains(&image_flash),
        "image_flash reads this firmware's own flash bytes: {image_flash}"
    );
    let symbols = report_json["symbols"].as_array().expect("symbols rows");
    assert!(
        symbols.len() > 1_500,
        "the report carries FastLED + framework symbols: {}",
        symbols.len()
    );
    let sections = report_json["output_sections"]
        .as_array()
        .expect("output sections");
    assert!(
        !sections.is_empty(),
        "the report carries the ELF's output sections"
    );
    assert!(
        report_json["demangler"]
            .as_str()
            .unwrap_or_default()
            .contains("c++filt"),
        "the demangler comes from build_info.json, not PATH: {}",
        report_json["demangler"]
    );

    // 6. ELF discovery is independent of `prog_path`: the orchestrator records
    //    the `.bin`, and the report still analysed the sibling `.elf`.
    let elf = report_json["elf_path"].as_str().unwrap_or_default();
    assert!(
        elf.ends_with("firmware.elf"),
        "the report analysed the ELF: {elf}"
    );
}
