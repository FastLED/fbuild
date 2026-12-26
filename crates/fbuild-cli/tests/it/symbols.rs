//! Output of `fbuild symbols` and `fbuild bloat` as a script sees it: streams,
//! files and exit codes (FastLED/fbuild#2660, #2680).

use std::path::Path;
use std::process::{Command, Output, Stdio};

/// The firmware the analyzer's own tests use.
fn unpack(name: &str, to: &Path) {
    let packed = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../fbuild-build-engine/testdata/symbols")
        .join(format!("{name}.zst"));
    let data = zstd::decode_all(std::fs::File::open(packed).unwrap()).unwrap();
    std::fs::write(to, data).unwrap();
}

struct Firmware(tempfile::TempDir);

impl Firmware {
    fn uno() -> Self {
        let dir = tempfile::tempdir().unwrap();
        unpack("uno.elf", &dir.path().join("firmware.elf"));
        unpack("uno.map", &dir.path().join("firmware.map"));
        Self(dir)
    }

    fn path(&self) -> &Path {
        self.0.path()
    }

    /// Run `fbuild` in the firmware's directory, without tools on PATH.
    fn run(&self, args: &[&str]) -> Output {
        let bin = std::env::var("CARGO_BIN_EXE_fbuild").expect("fbuild binary path");
        // allow-direct-spawn: integration test driver invoking the compiled fbuild binary.
        Command::new(bin)
            .args(args)
            .current_dir(self.path())
            .env("PATH", self.path())
            .env("FBUILD_NO_UPDATE_CHECK", "1")
            .env_remove("RUST_LOG")
            .stdin(Stdio::null())
            .output()
            .unwrap()
    }
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

fn json(bytes: &[u8]) -> serde_json::Value {
    serde_json::from_slice(bytes).unwrap_or_else(|e| panic!("{e}: {}", text(bytes)))
}

#[test]
fn json_dash_writes_the_report_to_stdout() {
    let firmware = Firmware::uno();
    let args = ["symbols", "--json", "-", "--output-dir", "out"];
    let output = firmware.run(&args);
    let report = json(&output.stdout);
    assert!(output.status.success());
    assert!(!firmware.path().join("-").exists());
    assert!(text(&output.stderr).contains("out"), "{output:?}");
    let written = std::fs::read(firmware.path().join("out/report.json")).unwrap();
    assert_eq!(json(&written), report);

    // Consumers read these; see docs/symbols.md.
    let keys: Vec<&str> = report
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    let mut expected = [
        "schema_version",
        "warnings",
        "demangler",
        "fbuild_version",
        "tools",
        "elf_path",
        "map_path",
        "total_flash",
        "total_ram",
        "image_flash",
        "static_ram",
        "symbols",
        "output_sections",
        "rollups",
        "sections",
        "attribution",
        "reference_analysis",
    ];
    expected.sort_unstable();
    let mut sorted = keys.clone();
    sorted.sort_unstable();
    assert_eq!(sorted, expected);
    assert_eq!(report["schema_version"], 1);
    assert_eq!(report["fbuild_version"], env!("CARGO_PKG_VERSION"));
}

#[test]
fn a_second_report_replaces_the_first() {
    let firmware = Firmware::uno();
    let graphs = || {
        std::fs::read_dir(firmware.path().join("new/out/graphs"))
            .into_iter()
            .flatten()
            .count()
    };
    let run = |extra: &[&str]| {
        let args = ["symbols", "firmware.elf", "--output-dir", "new/out"];
        let output = firmware.run(&[&args, extra].concat());
        assert!(output.status.success(), "{output:?}");
    };
    run(&["--graph-min-bytes", "64"]);
    let many = graphs();
    run(&["--graph-min-bytes", "256"]);
    let few = graphs();
    assert!(0 < few && few < many, "{few} of {many}");
    run(&["--no-graph"]);
    assert_eq!(graphs(), 0);

    let output = firmware.run(&["symbols", "--json", "missing/dir/report.json"]);
    assert!(output.status.success(), "{output:?}");
    json(&std::fs::read(firmware.path().join("missing/dir/report.json")).unwrap());
}

#[test]
fn the_graph_goes_to_stdout_or_to_a_file() {
    let firmware = Firmware::uno();
    let to = |path: &str| firmware.run(&["bloat", "graph", "-s", "main", "-o", path]);
    let stdout = text(&to("-").stdout);
    assert!(stdout.starts_with("digraph"), "{stdout}");
    assert!(!firmware.path().join("-").exists());
    assert!(to("graphs/main.dot").status.success());
    let file = std::fs::read_to_string(firmware.path().join("graphs/main.dot")).unwrap();
    assert_eq!(file.trim_end(), stdout.trim_end());
}

#[test]
fn errors_and_warnings_go_to_stderr_without_colour_codes() {
    let firmware = Firmware::uno();
    let output = firmware.run(&["symbols", "firmware.elf"]);
    assert!(output.status.success());
    let stderr = text(&output.stderr);
    assert!(stderr.contains("WARNING: no objdump"), "{stderr}");
    assert!(text(&output.stdout).contains("Warning: no objdump"));

    std::fs::write(firmware.path().join("firmware.hex"), ":00000001FF\n").unwrap();
    let output = firmware.run(&["symbols", "firmware.hex", "--no-map"]);
    assert!(!output.status.success());
    assert_eq!(text(&output.stdout), "");
    let stderr = text(&output.stderr);
    assert!(stderr.contains("ELF file is needed"), "{stderr}");
    assert!(!stderr.contains('\u{1b}'), "{stderr}");
}
