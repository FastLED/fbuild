//! Host-`gdb` fallback for `fbuild debug` (FastLED/fbuild#1144).
//!
//! fbuild's downloaded ESP32 toolchain carries no debugger: a 2026-11-30
//! measurement on the `riscv32-esp-elf` toolchain a stock ESP32-C6 build
//! uses found 33 binaries in `bin/` and **zero** gdb (Espressif ships the
//! debugger as the separate `<prefix>gdb` package). Without a third
//! resolution rung, `fbuild debug` therefore cannot run at all on a stock
//! host, which is the gap this module closes.
//!
//! A host `gdb` is only accepted when it **proves** it knows the target
//! architecture. The proof is an actual probe, because neither the binary
//! name nor the exit status means anything here: `gdb` answers `set
//! architecture bogusarch` with `Undefined item: "bogusarch".` and still
//! exits 0 (measured with GNU gdb 17.2 on 2026-12-01). The one honest
//! signal is the success line gdb prints on its own stdout:
//!
//! ```text
//! $ gdb --batch -nx -ex 'set architecture riscv:rv32' -ex quit
//! The target architecture is set to "riscv:rv32".
//! ```
//!
//! What the probe proves is *architecture support*, not a working attach:
//! reaching a stub over serial is a separate, still-unvalidated question
//! (#1144 comment: a live `target remote` on the ESP32-C6 got only console
//! text). Callers must keep saying so rather than presenting the fallback
//! as a validated debugging session.

use std::path::Path;
use std::time::Duration;

use fbuild_core::path::NormalizedPath;

/// How long the capability probe may take. gdb starts in well under a
/// second locally; the budget only exists so a wedged binary cannot hang
/// `fbuild debug` before it has even looked for a port.
pub(crate) const HOST_GDB_PROBE_TIMEOUT: Duration = Duration::from_secs(20);

/// The gdb architecture name for an MCU toolchain prefix, when a host gdb
/// could plausibly speak it. `None` means "do not offer the fallback" —
/// never guess an architecture name for a prefix we do not know.
pub(crate) fn host_gdb_arch(toolchain_prefix: &str) -> Option<&'static str> {
    if toolchain_prefix.starts_with("riscv32") {
        Some("riscv:rv32")
    } else if toolchain_prefix.starts_with("xtensa") {
        Some("xtensa")
    } else {
        None
    }
}

/// argv (after the program name) for the capability probe: a batch run
/// with `-nx` so a user's `~/.gdbinit` cannot influence the answer.
pub(crate) fn host_gdb_probe_args(arch: &str) -> Vec<String> {
    vec![
        "-batch".to_string(),
        "-nx".to_string(),
        "-ex".to_string(),
        format!("set architecture {arch}"),
        "-ex".to_string(),
        "quit".to_string(),
    ]
}

/// The architecture gdb reports it set, parsed from its own success line
/// (`The target architecture is set to "<arch>".`). Pure; `None` when the
/// output carries no such line at all.
pub(crate) fn arch_set_line_arch(output: &str) -> Option<&str> {
    const MARKER: &str = "The target architecture is set to \"";
    let start = output.find(MARKER)? + MARKER.len();
    let rest = &output[start..];
    let end = rest.find('"')?;
    Some(&rest[..end])
}

/// Whether a probe's combined output proves `requested` is supported. The
/// comparison is exact: a gdb that answers with a *different* architecture
/// did not accept the request.
pub(crate) fn host_gdb_accepts_arch(requested: &str, output: &str) -> bool {
    arch_set_line_arch(output) == Some(requested)
}

/// Run the capability probe against a real binary. Any spawn error or
/// timeout is a "no" — an unprovable gdb is never used.
pub(crate) fn probe_host_gdb(gdb_path: &Path, arch: &str) -> bool {
    let program = gdb_path.display().to_string();
    let probe_args = host_gdb_probe_args(arch);
    let mut argv = vec![program.as_str()];
    argv.extend(probe_args.iter().map(String::as_str));
    match fbuild_core::subprocess::run_command_blocking(
        &argv,
        None,
        None,
        Some(HOST_GDB_PROBE_TIMEOUT),
    ) {
        Ok(output) => {
            let mut combined = output.stdout;
            combined.push('\n');
            combined.push_str(&output.stderr);
            host_gdb_accepts_arch(arch, &combined)
        }
        Err(_) => false,
    }
}

/// Where a resolved `gdb` binary came from. The command says this out
/// loud, because a host fallback is NOT the build's toolchain and must
/// never be presented as one (FastLED/fbuild#1144).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GdbOrigin {
    /// `<prefix>gdb` beside the build's own `gcc` (from `build_info.json`).
    BuildToolchain,
    /// An architecture-prefixed gdb found on `PATH`.
    Path,
    /// A plain `gdb` on `PATH` that proved it knows the target
    /// architecture; not part of the build's toolchain.
    HostFallback,
}

impl GdbOrigin {
    /// Short, factual phrase for the `Using gdb: ...` diagnostic.
    pub(crate) fn describe(self) -> &'static str {
        match self {
            GdbOrigin::BuildToolchain => "from the build's own toolchain",
            GdbOrigin::Path => "from PATH (toolchain-named binary)",
            GdbOrigin::HostFallback => {
                "host fallback: not the build's toolchain; architecture support probed, live attach unvalidated (#1144)"
            }
        }
    }
}

/// A resolved debugging binary plus how it was found.
#[derive(Debug, Clone)]
pub(crate) struct ResolvedGdb {
    pub path: NormalizedPath,
    pub origin: GdbOrigin,
}

impl ResolvedGdb {
    pub(crate) fn new(path: NormalizedPath, origin: GdbOrigin) -> Self {
        Self { path, origin }
    }
}

/// Find a host `gdb` on `dirs` that proves it supports the toolchain's
/// architecture, using the real probe.
pub(crate) fn find_host_gdb(
    dirs: &[NormalizedPath],
    toolchain_prefix: &str,
) -> Option<NormalizedPath> {
    find_host_gdb_with(dirs, toolchain_prefix, probe_host_gdb)
}

/// [`find_host_gdb`] with the probe injected, so the search/verification
/// wiring is testable without a real gdb binary on the test host.
pub(crate) fn find_host_gdb_with(
    dirs: &[NormalizedPath],
    toolchain_prefix: &str,
    probe: impl Fn(&Path, &str) -> bool,
) -> Option<NormalizedPath> {
    let arch = host_gdb_arch(toolchain_prefix)?;
    let candidate = super::debug::find_gdb_in_dirs(dirs, &["gdb".to_string()])?;
    probe(candidate.as_path(), arch).then_some(candidate)
}

#[cfg(test)]
mod tests {
    use super::*;

    // The first two fixtures are REAL GNU gdb 17.2 output captured
    // 2026-12-01 on this repo's dev host — not invented strings. Note that
    // the failing case still exits 0, which is why the parse, not the exit
    // status, is the gate.
    const REAL_SUCCESS_RISCV: &str = "The target architecture is set to \"riscv:rv32\".\n";
    const REAL_SUCCESS_XTENSA: &str = "The target architecture is set to \"xtensa\".\n";
    const REAL_REJECTION: &str = "Undefined item: \"bogusarch\".\n";

    #[test]
    fn arch_is_named_only_for_prefixes_we_know() {
        assert_eq!(host_gdb_arch("riscv32-esp-elf-"), Some("riscv:rv32"));
        assert_eq!(host_gdb_arch("xtensa-esp32s3-elf-"), Some("xtensa"));
        assert_eq!(host_gdb_arch("arm-none-eabi-"), None);
        assert_eq!(host_gdb_arch(""), None);
    }

    #[test]
    fn probe_args_are_a_hermetic_batch_run() {
        let args = host_gdb_probe_args("riscv:rv32");
        assert_eq!(
            args,
            vec![
                "-batch",
                "-nx",
                "-ex",
                "set architecture riscv:rv32",
                "-ex",
                "quit",
            ]
        );
        assert!(args.contains(&"-nx".to_string()), "user init must not run");
    }

    #[test]
    fn real_gdb_success_lines_are_accepted() {
        assert!(host_gdb_accepts_arch("riscv:rv32", REAL_SUCCESS_RISCV));
        assert!(host_gdb_accepts_arch("xtensa", REAL_SUCCESS_XTENSA));
        // Embedded in a longer log, as combined stdout+stderr arrives.
        let combined = format!("GNU gdb (GDB) 17.2\n{REAL_SUCCESS_RISCV}");
        assert_eq!(arch_set_line_arch(&combined), Some("riscv:rv32"));
    }

    #[test]
    fn real_gdb_rejection_is_refused_even_though_the_exit_status_was_zero() {
        assert_eq!(arch_set_line_arch(REAL_REJECTION), None);
        assert!(!host_gdb_accepts_arch("bogusarch", REAL_REJECTION));
        assert!(!host_gdb_accepts_arch("riscv:rv32", REAL_REJECTION));
        assert!(!host_gdb_accepts_arch("riscv:rv32", ""));
    }

    #[test]
    fn a_different_reported_architecture_is_not_acceptance() {
        // gdb normalising the request to something else means the asked-for
        // target is not what it would drive.
        assert!(!host_gdb_accepts_arch("riscv:rv32", REAL_SUCCESS_XTENSA));
    }

    #[test]
    fn unknown_toolchain_prefix_never_offers_a_host_fallback() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = NormalizedPath::from(tmp.path());
        std::fs::write(dir.join("gdb"), b"").unwrap();
        let found = find_host_gdb_with(&[dir], "arm-none-eabi-", |_, _| true);
        assert_eq!(found, None, "an unknown arch must not be probed at all");
    }

    #[test]
    fn host_fallback_requires_a_passing_probe() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = NormalizedPath::from(tmp.path());
        let gdb_name = fbuild_core::platform::executable::native_name("gdb");
        std::fs::write(dir.join(&gdb_name), b"").unwrap();

        // Found and verified -> the same path comes back.
        let accepted =
            find_host_gdb_with(std::slice::from_ref(&dir), "riscv32-esp-elf-", |p, a| {
                assert_eq!(a, "riscv:rv32");
                assert!(p.ends_with(&gdb_name));
                true
            });
        assert_eq!(accepted, Some(dir.join(&gdb_name)));

        // Found but the probe refuses -> no gdb, never an unproven one.
        let refused =
            find_host_gdb_with(std::slice::from_ref(&dir), "riscv32-esp-elf-", |_, _| false);
        assert_eq!(refused, None);
    }

    #[test]
    fn absent_host_gdb_is_none_without_probing() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = NormalizedPath::from(tmp.path());
        let probed = std::cell::Cell::new(false);
        let found = find_host_gdb_with(&[dir], "xtensa-esp32-elf-", |_, _| {
            probed.set(true);
            true
        });
        assert_eq!(found, None);
        assert!(!probed.get());
    }

    /// End-to-end through the REAL probe: a fake `gdb` on disk that prints
    /// gdb's success line is accepted, and one that prints the real
    /// rejection text is refused.
    #[test]
    fn real_probe_runs_the_binary_and_grades_its_output() {
        if fbuild_core::platform::host::is_windows() {
            // The fixture is a POSIX shell script; the parse itself is
            // covered above on every host.
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let good = NormalizedPath::from(tmp.path().join("good"));
        let bad = NormalizedPath::from(tmp.path().join("bad"));
        std::fs::create_dir_all(&good).unwrap();
        std::fs::create_dir_all(&bad).unwrap();
        let gdb_name = fbuild_core::platform::executable::native_name("gdb");

        let write_script = |dir: &NormalizedPath, body: &str| {
            let path = dir.join(&gdb_name);
            std::fs::write(&path, body).unwrap();
            fbuild_core::platform::fs::set_executable(path.as_path()).unwrap();
        };
        write_script(
            &good,
            "#!/bin/sh\nprintf 'The target architecture is set to \"%s\".\\n' riscv:rv32\n",
        );
        write_script(&bad, "#!/bin/sh\necho 'Undefined item: \"riscv:rv32\".'\n");

        assert_eq!(
            find_host_gdb(&[good], "riscv32-esp-elf-"),
            Some(
                NormalizedPath::from(tmp.path().join("good"))
                    .join(fbuild_core::platform::executable::native_name("gdb"))
            )
        );
        assert_eq!(find_host_gdb(&[bad], "riscv32-esp-elf-"), None);
    }
}
