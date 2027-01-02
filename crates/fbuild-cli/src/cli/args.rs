//! Clap-derived CLI parser, subcommand enums, and small argv helpers.
//!
//! Carved out of `main.rs` so the parser definition can live alongside
//! `KNOWN_SUBCOMMANDS` / `rewrite_args` / `resolve_project_dir` without
//! pulling in the handler bodies.

use clap::{Parser, Subcommand, ValueEnum};
use fbuild_build::shrink::ShrinkMode;

use super::monitor_parse::parse_jobs;

/// CLI mirror of [`ShrinkMode`] (FastLED/fbuild#493 / #496).
///
/// Carries the `#[derive(ValueEnum)]` so `clap` can parse `--shrink=<mode>`
/// without pulling clap into `fbuild-build`. The two enums are kept in
/// 1:1 correspondence via the `From` impl below.
#[derive(ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
#[clap(rename_all = "kebab-case")]
pub enum CliShrinkMode {
    Auto,
    Off,
    Safe,
    Aggressive,
    Printf,
}

impl From<CliShrinkMode> for ShrinkMode {
    fn from(value: CliShrinkMode) -> Self {
        match value {
            CliShrinkMode::Auto => ShrinkMode::Auto,
            CliShrinkMode::Off => ShrinkMode::Off,
            CliShrinkMode::Safe => ShrinkMode::Safe,
            CliShrinkMode::Aggressive => ShrinkMode::Aggressive,
            CliShrinkMode::Printf => ShrinkMode::Printf,
        }
    }
}

#[derive(ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
#[clap(rename_all = "kebab-case")]
pub enum CleanScope {
    /// Remove the selected project build outputs.
    Sketch,
    /// Also remove the selected target's reusable framework objects.
    All,
    /// Also clear the active fbuild mode's global compiler-object cache.
    Cache,
}

#[derive(Parser)]
#[command(
    name = "fbuild",
    version,
    about = "PlatformIO-compatible embedded build tool"
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Option<Commands>,

    /// Project directory (positional, for `fbuild <dir>`)
    pub project_dir: Option<String>,

    /// Target environment
    #[arg(short = 'e', long)]
    pub environment: Option<String>,

    /// Verbose output
    #[arg(short, long)]
    pub verbose: bool,

    /// Serial port (e.g., COM5, /dev/ttyUSB0)
    #[arg(short = 'p', long)]
    pub port: Option<String>,

    /// Clean build before deploy
    #[arg(short = 'c', long)]
    pub clean: bool,

    /// Monitor after deploy; optionally pass flags as a string
    #[arg(long, num_args = 0..=1, default_missing_value = "")]
    pub monitor: Option<String>,

    /// Use PlatformIO compatibility mode
    #[arg(long)]
    pub platformio: bool,

    /// Monitor timeout in seconds
    #[arg(long)]
    pub timeout: Option<f64>,

    /// Halt monitor on error pattern
    #[arg(long)]
    pub halt_on_error: Option<String>,

    /// Halt monitor on success pattern
    #[arg(long)]
    pub halt_on_success: Option<String>,

    /// Expected output pattern for monitor
    #[arg(long)]
    pub expect: Option<String>,

    /// Flash-size reduction mode (FastLED/fbuild#493). MODE: auto (default
    /// when omitted), off, safe, aggressive, printf. Subcommand-level
    /// `--shrink` overrides this; `--no-shrink` always wins.
    #[arg(long, value_enum, num_args = 0..=1, default_missing_value = "auto", require_equals = true)]
    pub shrink: Option<CliShrinkMode>,

    /// Disable all shrink optimizations. Equivalent to `--shrink=off`.
    #[arg(long = "no-shrink", conflicts_with = "shrink")]
    pub no_shrink: bool,

    /// Suppress the passive update check that warns when a newer stable
    /// `fbuild` release exists. Also opts-out of the 24h cache write on
    /// this run. Env-var equivalent: `FBUILD_NO_UPDATE_CHECK=1`. CI
    /// (`CI=true`) is auto-suppressed. See FastLED/fbuild#626.
    #[arg(long = "no-update-check")]
    pub no_update_check: bool,

    /// Compile framework libraries from source instead of downloading
    /// fbuild's prebuilt per-chip archives (slower first build; use when
    /// offline or debugging an ABI problem). Env-var equivalent:
    /// `FBUILD_NO_PREBUILT_LIBS=1`. Also disables the research core-object
    /// opt-in, which it always wins over. See FastLED/fbuild#1882.
    #[arg(long = "no-prebuilt-libs", global = true)]
    pub no_prebuilt_libs: bool,

    /// Research opt-in: allow fbuild's exact-fingerprint prebuilt framework
    /// **core objects**. Hidden until the feature leaves research; deleted in
    /// the PR that flips the default. The public opt-out wins over it.
    #[arg(
        long = "prebuilt-core",
        global = true,
        hide = true,
        conflicts_with = "no_prebuilt_libs"
    )]
    pub prebuilt_core: bool,

    /// Enable Windows long paths with administrator approval (UAC)
    #[arg(long, global = true)]
    pub fix_win: bool,

    /// Fixed, one-shot registry repair helper; never starts a daemon.
    #[arg(long = "__fix-win-helper", hide = true, conflicts_with = "fix_win")]
    pub fix_win_helper: bool,
}

/// Default report options for the per-symbol bloat report. `fbuild symbols`
/// declares them as clap defaults and the `fbuild bloat <input>` shorthand
/// passes them straight through, so the two entry points cannot drift
/// (FastLED/fbuild#2654).
pub const SYMBOLS_TOP_DEFAULT: usize = 25;
pub const SYMBOLS_GRAPH_TOP_DEFAULT: usize = 10;
pub const SYMBOLS_GRAPH_MIN_BYTES_DEFAULT: u64 = 256;
pub const SYMBOLS_GRAPH_DEPTH_DEFAULT: &str = "adaptive";
pub const SYMBOLS_GRAPH_FAN_OUT_DEFAULT: usize = 5;
pub const SYMBOLS_GRAPH_COLLAPSE_DEFAULT: &str = "libc.a,libgcc.a";
pub const SYMBOLS_GRAPH_EXCLUDE_DEFAULT: &str = "";

/// The nested subcommands under `fbuild bloat`, in the order the shorthand
/// error message lists them. Also drives the argv rewrite for
/// `fbuild <dir> bloat <action> ...`.
pub const BLOAT_SUBCOMMANDS: &[&str] = &["graph", "lookup", "retained", "diff"];

#[derive(Subcommand)]
pub enum Commands {
    /// Sign in with GitHub for seven days.
    Login,
    /// Revoke this FastLED Link sign-in.
    Logout,
    /// Manage FastLED Link controllers.
    Link {
        /// Link server host or origin to sign in to (e.g. `fastled.dev`).
        ///
        /// Without a host, `list`, `pair` and `unpair` manage controllers on
        /// the selected origin.
        #[arg(value_name = "HOST")]
        host: Option<String>,
        #[command(subcommand)]
        action: Option<super::link::Action>,
    },
    /// Fine-grained per-symbol bloat analysis of an ELF or project.
    ///
    /// `<input>` may be either an ELF file or a project directory; when
    /// a directory is given, `fbuild symbols` walks `build_info.json`
    /// first then `.fbuild/build/**/firmware.elf`, `.pio/build/**/firmware.elf`
    /// and finally any `*.elf` directly inside the directory.
    ///
    /// Reads the symbols from the ELF, demangles via
    /// `c++filt`, parses the alongside linker map (auto-detected as
    /// `<elf-stem>.map` or `firmware.map`), and emits a table that
    /// attributes each live symbol to its source archive + object +
    /// output section. Map-derived rows for anonymous rodata pools
    /// (`.rodata.<owner>.str1.<N>` etc.) are tagged
    /// `source: "map-derived"`.
    ///
    /// Outputs:
    ///   * default: text report to stdout
    ///   * `--json <path>`: structured JSON only
    ///   * `--output-dir <dir>`: BOTH `report.json` (machine) and
    ///     `report.md` (human, GitHub-friendly tables) side by side
    Symbols {
        /// ELF file OR project directory. Defaults to the current
        /// directory, so `fbuild symbols` with no argument reports on
        /// the project you are standing in, like `fbuild build`
        /// (FastLED/fbuild#2660).
        #[arg(value_name = "INPUT", default_value = ".")]
        input: String,
        /// Pick this environment from `build_info.json` and its `<env>` build
        /// subdirectory. Without it a copied project can resolve an ELF by
        /// `prog_path` order alone; the error names the alternatives (#2660).
        #[arg(short = 'e', long)]
        environment: Option<String>,
        /// Hide the run's notices: the stale tool hints, which metadata the
        /// toolchain paths came from, and the "Wrote N symbols to …" summary.
        /// The report, errors and analysis degradations are never hidden
        /// (FastLED/fbuild#2660).
        #[arg(long, conflicts_with = "verbose")]
        quiet: bool,
        /// Say how the report was resolved: the ELF, the environment, the
        /// `nm` / `c++filt` / `objdump` hints and the linker map
        /// (FastLED/fbuild#2660).
        #[arg(short, long)]
        verbose: bool,
        #[command(flatten)]
        map: super::map_source::MapSource,
        /// List the symbols with this `nm` (e.g. `xtensa-esp32s3-elf-nm`)
        /// instead of reading them from the ELF. Its sibling `c++filt` and
        /// `objdump` are used too, before those named in `build_info.json`.
        #[arg(long)]
        nm: Option<String>,
        /// Path to `c++filt` (highest precedence). When omitted, fbuild
        /// reads `cppfilt_path` from `build_info.json`, then derives it
        /// from the resolved nm path.
        #[arg(long = "cppfilt")]
        cppfilt: Option<String>,
        /// Path to a `build_info.json` (or `build_info_<env>.json`) that
        /// carries toolchain paths. When omitted, fbuild walks up from
        /// the ELF directory looking for one. See #428.
        #[arg(long = "build-info")]
        build_info: Option<String>,
        /// Check the report against the ELF's section table and fail if a
        /// number is wrong. For CI.
        #[arg(long, hide = true)]
        check: bool,
        /// Fail with a non-zero exit when the image needs more than this
        /// many bytes of flash. Measured from the ELF section headers
        /// (`image_flash`), so it does not depend on symbol attribution or
        /// the linker map — the size gate CI can call without a wrapper
        /// (FastLED/fbuild#2661). Equal to the budget passes.
        #[arg(long = "max-image-flash")]
        max_image_flash: Option<u64>,
        /// Fail with a non-zero exit when static RAM needs more than this
        /// many bytes. Measured from the ELF section headers
        /// (`static_ram`), without heap and stack. Equal to the budget
        /// passes.
        #[arg(long = "max-image-ram")]
        max_image_ram: Option<u64>,
        /// Write structured report to PATH as JSON instead of the text
        /// table. PATH is created when missing, like `--output-dir`.
        /// Mutually compatible with `--output-dir`.
        #[arg(long)]
        json: Option<String>,
        /// Write BOTH `report.json` and `report.md` side by side in
        /// this directory. Created if missing.
        #[arg(long = "output-dir")]
        output_dir: Option<String>,
        /// Number of top symbols / archives to show in the text /
        /// markdown report.
        #[arg(long, default_value_t = SYMBOLS_TOP_DEFAULT)]
        top: usize,
        /// Skip embedded Graphviz `.dot` blocks in `report.md` and
        /// don't write sidecar `graphs/*.dot` files. Use when a slim
        /// report is preferred (e.g. CI bloat-budget gates that diff
        /// only the JSON).
        #[arg(long = "no-graph")]
        no_graph: bool,
        /// How many top symbols get an embedded back-reference graph
        /// in `report.md` (default 10, capped by `--top`).
        #[arg(long = "graph-top", default_value_t = SYMBOLS_GRAPH_TOP_DEFAULT)]
        graph_top: usize,
        /// Minimum size in bytes for a sidecar `.dot` file to be
        /// written under `<output-dir>/graphs/`. Default 256 keeps
        /// the per-symbol output to non-trivial contributors.
        #[arg(long = "graph-min-bytes", default_value_t = SYMBOLS_GRAPH_MIN_BYTES_DEFAULT)]
        graph_min_bytes: u64,
        /// Traversal depth: `adaptive` stops the first time a branch
        /// leaves the root archive; `<N>` forces an exact hop count.
        #[arg(long = "graph-depth", default_value = SYMBOLS_GRAPH_DEPTH_DEFAULT)]
        graph_depth: String,
        /// Per-node fan-out cap (default 5). Excess referencers
        /// collapse into a single `(… and N more)` super-node.
        #[arg(long = "graph-fan-out", default_value_t = SYMBOLS_GRAPH_FAN_OUT_DEFAULT)]
        graph_fan_out: usize,
        /// Comma-separated archive list to collapse into per-archive
        /// super-nodes. Default `libc.a,libgcc.a` hides the libc
        /// internal-wrapper layer so non-libc callers stand out.
        #[arg(long = "graph-collapse-archive", default_value = SYMBOLS_GRAPH_COLLAPSE_DEFAULT)]
        graph_collapse_archive: String,
        /// Comma-separated archive list to drop from the graph
        /// entirely. Default empty.
        #[arg(long = "graph-exclude-archive", default_value = SYMBOLS_GRAPH_EXCLUDE_DEFAULT)]
        graph_exclude_archive: String,
    },
    /// Bloat-related subcommands: `graph` (back-reference Graphviz
    /// export, fbuild #463) and `lookup` (single-symbol query).
    ///
    /// With no subcommand, `bloat <input>` runs the per-symbol report —
    /// the same analysis as `fbuild symbols <input>`, which keeps the
    /// full flag surface (`--json`, `--output-dir`, the graph options).
    /// `docs/symbols.md` calls `fbuild bloat .` the sanctioned command
    /// for a bloat audit, so the shorthand must parse
    /// (FastLED/fbuild#2654).
    Bloat {
        /// ELF file OR project directory, resolved exactly like
        /// `fbuild symbols`. Omit to pick a subcommand.
        input: Option<String>,
        /// Pick this environment, exactly like `fbuild symbols -e`.
        #[arg(short = 'e', long)]
        environment: Option<String>,
        #[command(subcommand)]
        cmd: Option<BloatCmd>,
    },
    /// Build firmware
    Build {
        project_dir: Option<String>,
        #[arg(short = 'e', long)]
        environment: Option<String>,
        #[arg(short = 'c', long)]
        clean: bool,
        /// Remove project output and matching reusable framework caches before building
        #[arg(long)]
        clean_all: bool,
        #[arg(short, long)]
        verbose: bool,
        #[arg(short = 'j', long, value_parser = parse_jobs)]
        jobs: Option<usize>,
        #[arg(long, group = "build_profile")]
        quick: bool,
        #[arg(long, group = "build_profile")]
        release: bool,
        #[arg(long)]
        platformio: bool,
        /// Verify daemon starts and environment resolves, but skip the actual build
        #[arg(long)]
        dry_run: bool,
        /// Build target: 'compiledb' generates compile_commands.json without compiling
        #[arg(short = 't', long, value_parser = ["compiledb"])]
        target: Option<String>,
        /// Run per-symbol memory analysis after building; optionally write report to PATH
        /// instead of streaming to console
        #[arg(long, num_args = 0..=1, default_missing_value = "")]
        symbol_analysis: Option<String>,
        /// Disable elapsed-time prefix on build output lines
        #[arg(long)]
        no_timestamp: bool,
        /// Export build artifacts to a tooling-friendly directory
        #[arg(long)]
        output_dir: Option<String>,
        /// Flash-size reduction mode. MODE: auto, off, safe, aggressive,
        /// printf. Overrides the global `--shrink`. See FastLED/fbuild#493.
        #[arg(long, value_enum, num_args = 0..=1, default_missing_value = "auto", require_equals = true)]
        shrink: Option<CliShrinkMode>,
        /// Disable all shrink optimizations. Equivalent to `--shrink=off`.
        #[arg(long = "no-shrink", conflicts_with = "shrink")]
        no_shrink: bool,
        /// Build with -Wl,--noinhibit-exec so over-budget regions still emit
        /// firmware.elf for bloat analysis. The link exit code remains non-zero
        /// but the ELF survives. See FastLED/fbuild#594.
        #[arg(long)]
        bloat_analysis: bool,
        /// Run the bloat analyzer after a successful link and write the
        /// default report directory
        /// (`<project>/.fbuild/build/<env>/bloat-report/`).
        ///
        /// Distinct from `--bloat-analysis`, which only keeps an
        /// over-budget ELF at link time. This re-lands phase 5 of #434
        /// (`build --bloat`, FastLED/fbuild#2654/#441): the report covers
        /// the ELF the build just produced, and a failed analyzer warns
        /// without failing the build.
        #[arg(long)]
        bloat: bool,
    },
    /// Remove project outputs and optionally reusable or compiler caches.
    Clean {
        /// Cleanup scope: project outputs only, matching caches, or all compiler objects.
        #[arg(value_enum)]
        scope: CleanScope,
        project_dir: Option<String>,
        #[arg(short = 'e', long)]
        environment: Option<String>,
        #[arg(long, group = "clean_profile")]
        quick: bool,
        #[arg(long, group = "clean_profile")]
        release: bool,
    },
    /// Deploy firmware to device
    Deploy {
        /// Upload the ESP application via FastLED Link (kitchen, @user/kitchen, fastled.dev/@user/kitchen) or HTTP OTA (http://lights.local).
        /// Plain HTTP exposes credentials and firmware. Use only on a trusted LAN.
        #[arg(long, value_name = "URL", conflicts_with_all = [
            "port", "monitor", "qemu", "platformio", "lease_id", "lease_wait",
            "transport", "protocol", "to", "target", "emulator", "baud_rate",
            "output_dir", "timeout", "admin", "no_admin", "expect", "halt_on_error",
            "halt_on_success", "no_probe_rs", "skip_flash_size_preflight",
        ])]
        ota: Option<String>,
        /// HTTP Basic username (default: admin). Prompt for a password on HTTP 401.
        #[arg(long, requires = "ota")]
        ota_user: Option<String>,
        /// Read one password line from stdin. An empty line explicitly selects a blank password.
        #[arg(long, requires = "ota")]
        ota_password_stdin: bool,
        project_dir: Option<String>,
        #[arg(short = 'e', long)]
        environment: Option<String>,
        /// Serial port: a node path (COM5, /dev/ttyUSB0) or `ser=<USB serial>`
        /// to pick the device carrying that USB serial at use time (see `fbuild port scan`).
        #[arg(short = 'p', long)]
        port: Option<String>,
        /// Exclusive device-lease id this workflow holds (`fbuild device
        /// lease --track-serial`); admits the deploy on a leased board.
        #[arg(long = "lease-id")]
        lease_id: Option<String>,
        /// Wait up to this many seconds for a foreign exclusive lease to be
        /// released, then deploy in FIFO order. Omit to fail fast.
        #[arg(long = "lease-wait", value_name = "SECONDS")]
        lease_wait: Option<u64>,
        /// CH32V deploy protocol: `wlink` (default) or factory USB-ISP `isp`
        #[arg(long, value_parser = ["wlink", "isp"])]
        protocol: Option<String>,
        /// RP2040 deploy transport: `picotool` (default, PICOBOOT-primary),
        /// `uf2` (mass-storage primary, historical order) or `swd` (CMSIS-DAP
        /// probe via probe-rs; reaches a board that never enumerates USB).
        /// `picotool`/`uf2` automatically retry over SWD when they fail and a
        /// debug probe is attached (FastLED/fbuild#1423)
        #[arg(long, value_parser = ["picotool", "uf2", "swd"])]
        transport: Option<String>,
        #[arg(short = 'c', long)]
        clean: bool,
        /// Remove project output and matching reusable framework caches before deploying
        #[arg(long)]
        clean_all: bool,
        /// Monitor after deploy; optionally pass flags as a string
        /// e.g., --monitor="--timeout 60 --halt-on-success \"TEST PASSED\""
        #[arg(long, num_args = 0..=1, default_missing_value = "")]
        monitor: Option<String>,
        #[arg(short, long)]
        verbose: bool,
        #[arg(long)]
        platformio: bool,
        #[arg(long)]
        timeout: Option<f64>,
        #[arg(long)]
        halt_on_error: Option<String>,
        #[arg(long)]
        halt_on_success: Option<String>,
        #[arg(long)]
        expect: Option<String>,
        /// Disable timestamp prefix on monitor output lines
        #[arg(long)]
        no_timestamp: bool,
        /// Skip the build step and deploy existing firmware (upload-only mode)
        #[arg(long)]
        skip_build: bool,
        /// Deploy to the native QEMU emulator instead of a physical device
        #[arg(long)]
        qemu: bool,
        /// Timeout in seconds for QEMU execution (default: 30)
        #[arg(long, default_value = "30")]
        qemu_timeout: u32,
        /// Override the board's default upload baud rate
        #[arg(short = 'b', long = "baud", alias = "baud-rate")]
        baud_rate: Option<u32>,
        /// Force the LPC deployer to use lpc21isp instead of probe-rs SWD
        #[arg(long = "no-probe-rs")]
        no_probe_rs: bool,
        /// Skip the declared-vs-detected flash-size preflight and flash anyway.
        /// This is the `FBUILD_SKIP_FLASH_SIZE_PREFLIGHT` hatch, forwarded
        /// through the daemon request (a live daemon does not inherit the
        /// calling shell's environment; FastLED/fbuild#2279)
        #[arg(long = "skip-flash-size-preflight")]
        skip_flash_size_preflight: bool,
        /// Deploy destination: device (default) or emulator
        #[arg(long = "to", value_parser = ["device", "emu", "emulator"])]
        to: Option<String>,
        /// Emulator backend when deploying to `emu`
        #[arg(long, value_parser = ["avr8js", "qemu", "simavr"])]
        emulator: Option<String>,
        /// Legacy deploy target alias: device, qemu, or avr8js
        #[arg(long, value_parser = ["device", "qemu", "avr8js"], hide = true)]
        target: Option<String>,
        /// Export build artifacts to a tooling-friendly directory
        #[arg(long)]
        output_dir: Option<String>,
        /// Flash-size reduction mode. MODE: auto, off, safe, aggressive,
        /// printf. Overrides the global `--shrink`. See FastLED/fbuild#493.
        #[arg(long, value_enum, num_args = 0..=1, default_missing_value = "auto", require_equals = true)]
        shrink: Option<CliShrinkMode>,
        /// Disable all shrink optimizations. Equivalent to `--shrink=off`.
        #[arg(long = "no-shrink", conflicts_with = "shrink")]
        no_shrink: bool,
        /// Permit one UAC-gated, one-shot USB PnP recovery only when the
        /// daemon returns a typed recoverable endpoint. This never elevates
        /// the daemon, build, cache, or normal deployment process.
        #[arg(long, conflicts_with = "no_admin")]
        admin: bool,
        /// Never request UAC; print physical recovery guidance instead.
        #[arg(long = "no-admin", conflicts_with = "admin")]
        no_admin: bool,
    },
    /// Internal one-shot elevated USB recovery entry point. It is hidden so
    /// users cannot mistake it for general administrator mode.
    #[command(name = "__usb-recovery-helper", hide = true)]
    UsbRecoveryHelper {
        #[arg(long)]
        request: String,
        #[arg(long)]
        result: String,
    },
    /// Internal publisher tool: pack a compiled core-object tree into the
    /// prebuilt v1 archive and the Catalog entry that describes it. Hidden
    /// because it is a maintainer action, and it never uploads anything.
    /// FastLED/fbuild#1882.
    #[command(name = "__prebuilt-pack", hide = true)]
    PrebuiltPack {
        /// Compiled core-object tree to publish.
        #[arg(long)]
        objects: String,
        /// Directory to write the archive, release.json and the Catalog shard.
        #[arg(long)]
        out: String,
        /// Bucket key vendor segment.
        #[arg(long, default_value = "espressif")]
        vendor: String,
        /// Bucket key product segment (default: the core-object product).
        #[arg(long)]
        product: Option<String>,
        /// Bucket key channel: release or nightly.
        #[arg(long, default_value = "release")]
        channel: String,
        /// Upstream ref verbatim, e.g. 3.3.12.
        #[arg(long)]
        reference: String,
        /// Chip the objects were compiled for, e.g. esp32dev.
        #[arg(long)]
        chip: String,
        /// Framework the client queries with.
        #[arg(long, default_value = "arduino-esp32")]
        framework: String,
        /// 64-hex fingerprint from Esp32Framework::prebuilt_core_plan.
        #[arg(long)]
        fingerprint: String,
        /// Unit manifest: one `<unit-id><TAB><source-path>` line per compiled
        /// unit. The object file is derived with the same
        /// CompilerBase::object_path the client hydrates to, and the archive
        /// then carries the `objects.json` that makes it servable.
        #[arg(long)]
        units: String,
        /// Client platform arch, e.g. esp32.
        #[arg(long)]
        arch: String,
        /// Client platform ABI, e.g. gcc@14.2.0.
        #[arg(long)]
        abi: String,
        /// HTTPS base URL the key is served under, without a trailing slash.
        #[arg(long = "base-url")]
        base_url: String,
        /// Oldest client that may read the entry.
        #[arg(long, default_value_t = 1)]
        min_client_version: u32,
    },
    /// Monitor serial output
    Monitor {
        project_dir: Option<String>,
        #[arg(short = 'e', long)]
        environment: Option<String>,
        /// Serial port: a node path (COM5, /dev/ttyUSB0) or `ser=<USB serial>`
        /// to pick the device carrying that USB serial at use time (see `fbuild port scan`).
        #[arg(short = 'p', long)]
        port: Option<String>,
        #[arg(short = 'b', long = "baud", alias = "baud-rate")]
        baud_rate: Option<u32>,
        #[arg(short, long)]
        verbose: bool,
        #[arg(long)]
        platformio: bool,
        #[arg(long)]
        timeout: Option<f64>,
        #[arg(long)]
        halt_on_error: Option<String>,
        #[arg(long)]
        halt_on_success: Option<String>,
        #[arg(long)]
        expect: Option<String>,
        /// Disable timestamp prefix on each output line
        #[arg(long)]
        no_timestamp: bool,
        /// Workflow lease id to operate under (`fbuild device lease --exclusive`)
        #[arg(long = "lease-id")]
        lease_id: Option<String>,
    },
    /// Reset device without re-flashing
    Reset {
        /// Project directory
        #[arg(default_value = ".")]
        project_dir: String,
        /// Target environment
        #[arg(short = 'e', long)]
        environment: Option<String>,
        /// Serial port: a node path (COM5, /dev/ttyUSB0) or `ser=<USB serial>`
        /// to pick the device carrying that USB serial at use time (see `fbuild port scan`).
        #[arg(short = 'p', long)]
        port: Option<String>,
        /// Verbose output
        #[arg(short, long)]
        verbose: bool,
        /// Exclusive device-lease id this workflow holds (`fbuild device
        /// lease --exclusive`); a reset on a board leased to another workflow
        /// is refused unless this names the holder (FastLED/fbuild#2151).
        #[arg(long = "lease-id")]
        lease_id: Option<String>,
    },
    /// Purge cached packages
    Purge {
        target: Option<String>,
        #[arg(long)]
        dry_run: bool,
        #[arg(long)]
        project_dir: Option<String>,
        /// Run LRU garbage collection instead of full purge
        #[arg(long)]
        gc: bool,
    },
    /// Resolve dependencies from `platformio.ini` and write a
    /// deterministic JSON `platformio.lock` (FastLED/fbuild#618 Phase 1).
    ///
    /// Phase 1 classifies every `lib_deps` entry per env (registry /
    /// GitHub / git+ / http archive / symlink / file / local path)
    /// and writes the lockfile atomically. Local sources get status
    /// `unlocked`; remote sources get `unresolved` pending Phase 2
    /// network resolution. See docs/sync.md.
    Sync {
        /// Project directory.
        #[arg(default_value = ".")]
        project_dir: String,
        /// Sync a single environment; skips the multi-env prompt.
        #[arg(short = 'e', long)]
        environment: Option<String>,
        /// Accept multi-env scope non-interactively.
        #[arg(long)]
        yes: bool,
        /// Require a fresh lockfile; never write.
        #[arg(long)]
        locked: bool,
        /// Validate lockfile freshness without installing or writing.
        #[arg(long)]
        check: bool,
        /// Print planned changes; don't write.
        #[arg(long = "dry-run")]
        dry_run: bool,
        /// Repin every dep to the current registry/tag latest (Phase 2).
        #[arg(long)]
        upgrade: bool,
        /// Repin only the named dep (Phase 2).
        #[arg(long = "upgrade-package")]
        upgrade_package: Option<String>,
    },
    /// Download everything an environment's build needs — platform,
    /// toolchains, framework, tools and lib_deps — without compiling, one
    /// line per package. `--check` and `--dry-run` never touch the network;
    /// registry entries that need metadata or a platform manifest fail clearly in
    /// those modes. `--check` exits 2 when anything would need fetching.
    /// FastLED/fbuild#1433.
    Install {
        /// Project directory.
        project_dir: Option<String>,
        /// Environment to provision (repeatable). Defaults to the project's
        /// default environment.
        #[arg(short = 'e', long = "environment", conflicts_with = "all_envs")]
        environments: Vec<String>,
        /// Provision every environment in platformio.ini.
        #[arg(long)]
        all_envs: bool,
        /// Report what is missing without fetching; exit 2 if anything is.
        #[arg(long, conflicts_with = "dry_run")]
        check: bool,
        /// List resolved packages without fetching. For non-ESP32 platforms,
        /// version-pinned platforms and registry package entries require install mode.
        #[arg(long = "dry-run")]
        dry_run: bool,
        /// Print a JSON manifest (rows plus `packages_hash`) instead of text.
        #[arg(long)]
        json: bool,
        /// Environments provisioned in parallel.
        #[arg(short = 'j', long, value_parser = parse_jobs)]
        jobs: Option<usize>,
    },
    /// Manage the fbuild daemon
    Daemon {
        #[command(subcommand)]
        action: DaemonAction,
    },
    /// Show daemon logs or other information
    Show {
        /// What to show (currently only 'daemon' for daemon logs)
        target: String,
        /// Don't follow the log file (just print last lines and exit)
        #[arg(long)]
        no_follow: bool,
        /// Number of lines to show initially (default: 50)
        #[arg(long, default_value = "50")]
        lines: usize,
    },
    /// Manage connected devices
    Device {
        #[command(subcommand)]
        action: DeviceAction,
    },
    /// Start MCP (Model Context Protocol) server for AI assistant integration
    Mcp,
    /// Run clang-tidy static analysis on project sources
    ClangTidy {
        project_dir: Option<String>,
        #[arg(short = 'e', long)]
        environment: Option<String>,
        #[arg(short, long)]
        verbose: bool,
    },
    /// Run include-what-you-use analysis on project sources
    Iwyu {
        project_dir: Option<String>,
        #[arg(short = 'e', long)]
        environment: Option<String>,
        #[arg(short, long)]
        verbose: bool,
    },
    /// Emit clangd / editor config (.clangd, plus per-editor project config)
    /// for the default env so go-to-definition and include resolution work
    /// in the IDE
    #[command(name = "clangd-config")]
    ClangdConfig {
        project_dir: Option<String>,
        #[arg(short = 'e', long)]
        environment: Option<String>,
        #[arg(short, long)]
        verbose: bool,
        /// Editor to emit per-editor project config for
        #[arg(long, value_parser = ["vscode", "zed"], default_value = "vscode")]
        editor: String,
        /// Regenerate compile_commands.json even if it already exists
        /// (FastLED/fbuild#1076 Phase 0: DB regeneration is a first-class,
        /// cheap operation)
        #[arg(long)]
        refresh: bool,
    },
    /// Open (or configure) this project as an IDE workspace on stock Zed:
    /// installs declared deps, refreshes the clangd compile database, emits
    /// `.clangd` / `.zed/settings.json` / `.zed/tasks.json`, then launches
    /// Zed (FastLED/fbuild#1076 Phase 1)
    Ide {
        project_dir: Option<String>,
        #[arg(short = 'e', long)]
        environment: Option<String>,
        /// Generate/refresh IDE config but don't launch the Zed process.
        #[arg(long)]
        no_launch: bool,
        #[command(subcommand)]
        action: Option<IdeAction>,
    },
    /// Attach GDB to a device's on-chip debug stub (FastLED/fbuild#1144).
    /// ESP32 family only in this release: build (unless --no-flash) →
    /// flash via the existing deploy path → find the port → launch gdb
    /// against the exact build's ELF. Other platforms print a first-class
    /// "not supported"/"planned" message and exit nonzero-but-clean — see
    /// the capability matrix in `docs/reference/cli.md`.
    Debug {
        project_dir: Option<String>,
        #[arg(short = 'e', long)]
        environment: Option<String>,
        /// Attach to the existing build/flash instead of rebuilding and
        /// reflashing first. Fails with a clear message if no ELF exists yet.
        #[arg(long)]
        no_flash: bool,
        /// Serial port to attach gdb over (e.g. "COM5", "/dev/ttyUSB0").
        /// Auto-detected when omitted and exactly one CDC device is present.
        #[arg(short = 'p', long)]
        port: Option<String>,
        /// Exclusive device lease you hold on the board
        #[arg(long)]
        lease_id: Option<String>,
    },
    /// Open the live Serial Plotter in a native window.
    Plotter {
        /// Require the native window (default, without browser fallback).
        #[arg(long, conflicts_with = "browser")]
        native: bool,
        /// Open in the system browser instead.
        #[arg(long)]
        browser: bool,
        /// Pin the page to this serial port (e.g. "COM3", "/dev/ttyUSB0")
        /// instead of requiring a manual pick in the page's port selector.
        #[arg(short = 'p', long)]
        port: Option<String>,
    },
    /// Open the daemon-served Build Progress web page in the default
    /// browser (FastLED/fbuild#1076 Phase 2, second panel): daemon
    /// state/current-operation polled from `/api/daemon/info` every ~2s
    /// plus a live activity tail over the existing `/ws/logs` broadcast
    /// websocket
    BuildProgress,
    /// Open the daemon-served Board Manager web page in the default
    /// browser (FastLED/fbuild#1076 Phase 2): a read-only, searchable
    /// table over fbuild's embedded board database
    /// (`GET /api/ide/boards`). Browsing/inspection only — no
    /// install/mutation actions.
    Boards,
    /// Open the daemon-served Library Manager web page in the default
    /// browser (FastLED/fbuild#1076 Phase 2): a read-only table of the
    /// current project/environment's declared `lib_deps`, classified by
    /// source and annotated with best-effort install state
    /// (`GET /api/ide/libraries?project=&env=`). Browsing/inspection
    /// only — no install/mutation actions.
    Libraries {
        project_dir: Option<String>,
        #[arg(short = 'e', long)]
        environment: Option<String>,
    },
    /// Build firmware and run it in an emulator for testing
    TestEmu {
        project_dir: Option<String>,
        #[arg(short = 'e', long)]
        environment: Option<String>,
        #[arg(short, long)]
        verbose: bool,
        /// Timeout in seconds for the emulator run
        #[arg(long)]
        timeout: Option<f64>,
        /// Halt on error pattern (regex)
        #[arg(long)]
        halt_on_error: Option<String>,
        /// Halt on success pattern (regex)
        #[arg(long)]
        halt_on_success: Option<String>,
        /// Expected output pattern (regex)
        #[arg(long)]
        expect: Option<String>,
        /// Disable timestamp prefix on output lines
        #[arg(long)]
        no_timestamp: bool,
        /// Emulator backend: "qemu", "avr8js", or "simavr" (auto-detected if omitted)
        #[arg(long, value_parser = ["avr8js", "qemu", "simavr"])]
        emulator: Option<String>,
        /// Flash-size reduction mode. MODE: auto, off, safe, aggressive,
        /// printf. Overrides the global `--shrink`. See FastLED/fbuild#493.
        #[arg(long, value_enum, num_args = 0..=1, default_missing_value = "auto", require_equals = true)]
        shrink: Option<CliShrinkMode>,
        /// Disable all shrink optimizations. Equivalent to `--shrink=off`.
        #[arg(long = "no-shrink", conflicts_with = "shrink")]
        no_shrink: bool,
    },
    /// Run clang-query on project sources
    ClangQuery {
        project_dir: Option<String>,
        #[arg(short = 'e', long)]
        environment: Option<String>,
        #[arg(short, long)]
        verbose: bool,
        /// clang-query matcher expression
        #[arg(short = 'm', long)]
        matcher: Option<String>,
    },
    /// Manage `.fetch` blob pointers (fetch / verify / add).
    ///
    /// `.fetch` files are tiny JSON manifests checked into source control
    /// that point at remote binary blobs (sha256-verified). At build time
    /// fbuild downloads + caches them; this command lets you operate on
    /// them outside of a build.
    ///
    /// `.lnk` is still read for pointers written before the split
    /// (FastLED/fbuild#1369). Note that FastLED's *runtime* asset links are
    /// also `.lnk` but a different, plain-text format read on-device by
    /// `fl::parse_lnk` — those are not fbuild's and are skipped.
    Lnk {
        #[command(subcommand)]
        action: LnkAction,
    },
    /// Build a flash filesystem image (LittleFS/SPIFFS) from the project's
    /// `data/` directory — PlatformIO's `buildfs` (FastLED/fbuild#1358).
    ///
    /// The filesystem partition's offset and size come from the board's
    /// partition CSV, so the image is sized for the region the firmware
    /// mounts and an oversized `data/` fails here instead of failing to
    /// mount on the device.
    ///
    /// Flash the image with `fbuild uploadfs`.
    Buildfs(super::buildfs::BuildfsArgs),
    /// Flash a filesystem image to the partition it was built for —
    /// PlatformIO's `uploadfs` (FastLED/fbuild#1358).
    ///
    /// The offset and capacity check come from the same partition CSV
    /// `fbuild buildfs` sizes the image with, so the image is written exactly
    /// where the firmware mounts it. A missing image is built first unless
    /// `--no-build` is given, and `--verify` reads the region back afterwards.
    Uploadfs(super::uploadfs::UploadfsArgs),
    /// Resolve an Arduino FQBN (`vendor:architecture:board[:menu=value,...]`)
    /// against installed Arduino packages and print the normalized board and
    /// platform properties (FastLED/fbuild#1298).
    ///
    /// Consumes only packages an Arduino tool already installed at
    /// `<data_dir>/packages/<vendor>/hardware/<architecture>/<version>/`
    /// (or installed here with `--install --package-index`); resolution itself
    /// downloads nothing. `--compile`/`--archive`/`--link` run the package's
    /// own recipes for one unit, and `--run` is what spawns anything.
    Fqbn {
        /// FQBN, e.g. `arduino:avr:uno` or `Demo:dummy:demo:cpu=fast`
        fqbn: String,
        /// Installed package version; required when several are installed
        #[arg(long)]
        version: Option<String>,
        /// Arduino data directory (default: $ARDUINO_DIRECTORIES_DATA, else
        /// the conventional install location, e.g. ~/.arduino15)
        #[arg(long)]
        arduino_data_dir: Option<String>,
        /// Emit one JSON document instead of `key=value` lines
        #[arg(long)]
        json: bool,
        /// Install the package and its tools from --package-index, then report
        #[arg(long, requires = "package_index")]
        install: bool,
        /// Local Arduino `package_<vendor>_index.json` to install from
        #[arg(long, value_name = "FILE", requires = "install")]
        package_index: Option<String>,
        /// Expand this `platform.txt` build recipe (`recipe.c.o.pattern`, …)
        /// into the command it names, for this board, without executing it
        #[arg(long, value_name = "KEY")]
        recipe: Option<String>,
        /// Builder-supplied recipe property, `key=value` (e.g.
        /// `--prop source_file=/w/Blink.c --prop build.arch=AVR`); repeatable.
        /// A name the package already defines is refused, never overridden.
        #[arg(long = "prop", value_name = "KEY=VALUE")]
        prop: Vec<String>,
        /// Plan the compile of one translation unit (`.c`, `.cpp`, `.S`), or of
        /// an Arduino sketch (`.ino`), through the package's own
        /// `recipe.*.o.pattern`. A `.ino` is preprocessed first — its tabs are
        /// concatenated with `#include <Arduino.h>` and the auto-generated
        /// prototype block into `build.path/sketch/<name>.ino.cpp`, exactly as
        /// the Arduino builder does. The builder-derived
        /// properties (`build.arch`, `build.core.path`, `build.variant.path`,
        /// `build.path`, `includes`, the file pair) are derived, not guessed;
        /// `--prop runtime.ide.version=…` supplies what only a build knows.
        #[arg(long, value_name = "FILE")]
        compile: Option<String>,
        /// Object file (`--compile` writes it; `--archive`/`--link` consume
        /// them, one per `--object`)
        #[arg(long, value_name = "FILE")]
        object: Vec<String>,
        /// Rebuild this archive from the --object files through the package's
        /// `recipe.ar.pattern` (one invocation per object; a stale archive is
        /// removed first, so no member from an earlier build survives)
        #[arg(long, value_name = "FILE", conflicts_with = "compile")]
        archive: Option<String>,
        /// Link the --object files (plus --core-archive, when one is named)
        /// into `<name>.elf` through `recipe.c.combine.pattern`
        #[arg(long, value_name = "FILE", conflicts_with_all = ["compile", "archive"])]
        link: Option<String>,
        /// Core archive to link against: the file a previous `--archive` run
        /// wrote (`core.a`). Named separately from --archive so a link never
        /// silently rebuilds the archive it is linking.
        #[arg(long, value_name = "FILE", requires = "link")]
        core_archive: Option<String>,
        /// Convert the linked `<name>.elf` into the package's firmware images
        /// through every non-empty `recipe.objcopy.<ext>.pattern` (the AVR core
        /// writes `.hex` and `.eep`; the Seeeduino `mbed` core writes `.bin`).
        /// The steps run in name order, so a `.zip` step that packages the
        /// `.hex` sees the file an earlier step wrote. The ELF only has to
        /// exist when the step runs, so `--link` and `--objcopy` in one
        /// invocation work.
        #[arg(long, value_name = "FILE", conflicts_with = "compile")]
        objcopy: Option<String>,
        /// Flash an image through the package's own uploader: expands
        /// `tools.<tool>.upload.pattern`, where `<tool>` is the board's
        /// `upload.tool[.<protocol>]`. The image is the file `--objcopy`
        /// wrote (`.hex`, `.bin`), never the ELF, and it must exist.
        /// `--run` spawns the uploader — and with no `--run` the command is
        /// only printed, because flashing is the one step that cannot be
        /// undone by reading its output.
        #[arg(long, value_name = "FILE", conflicts_with = "compile")]
        upload: Option<String>,
        /// The port (or network address) the uploader is given as
        /// `{serial.port}`; required with --upload, never defaulted
        #[arg(long, value_name = "PORT", requires = "upload")]
        port: Option<String>,
        /// Protocol selecting `upload.tool.<protocol>` (`serial`, `network`,
        /// …); without it `upload.tool.default` is used
        #[arg(long, value_name = "PROTOCOL", requires = "upload")]
        protocol: Option<String>,
        /// Use `tools.<tool>.upload.params.verbose` instead of `…quiet`
        #[arg(long, requires = "upload")]
        upload_verbose: bool,
        /// Extra include directory for --compile; repeatable
        #[arg(long = "include", value_name = "DIR")]
        include: Vec<String>,
        /// Execute the planned step(s) instead of only printing them; the exit
        /// code reports the compiler's, archiver's or linker's verdict
        #[arg(long)]
        run: bool,
        /// List the package core library's compilable sources
        #[arg(long)]
        sources: bool,
        /// Sketch whose `#include` lines start library discovery (the primary
        /// tab, `<dir>/<name>.ino`); the selected libraries and their
        /// compilable sources are reported, and a `--compile` of the sketch
        /// gains their include directories
        #[arg(long, value_name = "FILE")]
        sketch: Option<String>,
        /// Extra directory that holds libraries (a sketchbook `libraries/`
        /// layout); repeatable. Searched after the package's bundled
        /// `libraries/` and the Arduino data directory's, so it can add a
        /// library but not silently shadow one
        #[arg(long = "library-root", value_name = "DIR")]
        library_root: Vec<String>,
        /// Build the --sketch end to end from this FQBN into DIR (`build.path`):
        /// compile the core and archive it, discover and compile the libraries
        /// the sketch includes, preprocess and compile the sketch, link the ELF
        /// and write the package's firmware images — each stage through the
        /// package's own recipe, stopping at the first failure and naming it.
        /// Unlike the single-step flags this one runs by default; `--json`
        /// renders the same report as one document.
        #[arg(
            long,
            value_name = "DIR",
            requires = "sketch",
            conflicts_with_all = ["compile", "archive", "link", "objcopy", "upload", "sources", "install"]
        )]
        build: Option<String>,
    },
    /// Diagnostic: drive the LDF-style library-selection resolver and print
    /// the selected library set. Useful for debugging FastLED/fbuild#202 /
    /// `#204`-style "library not found" issues without running a full build.
    LibSelect {
        /// Project directory (defaults to ".").
        project_dir: Option<String>,
        /// Target environment.
        #[arg(short = 'e', long)]
        environment: Option<String>,
        /// Show selection origin per library, unresolved headers, etc.
        #[arg(long, conflicts_with = "json")]
        explain: bool,
        /// Emit machine-readable JSON instead of plain text.
        #[arg(long, conflicts_with = "explain")]
        json: bool,
    },
    /// Two-stage compile of many sketches against the same board
    /// (FastLED/fbuild#238). Builds the framework + library archives once
    /// (stage 1) and fans out per-sketch compile + link in parallel
    /// (stage 2). Independent parallelism knobs for each stage so memory-
    /// heavy framework work stays modest while sketch work saturates cores.
    CompileMany {
        /// Board id (e.g. "uno", "teensy41"). Used to dispatch to the
        /// right platform orchestrator and to pick the matching
        /// `[env:<board>]` (or first env with `board = <board>`) inside
        /// each sketch's `platformio.ini`.
        #[arg(long)]
        board: String,
        /// Parallelism for stage 1 (framework + library compile). When
        /// omitted, defaults to `min(cores, 2)`.
        #[arg(long)]
        framework_jobs: Option<usize>,
        /// Parallelism for stage 2 (per-sketch compile + link). When
        /// omitted, defaults to `cores`.
        #[arg(long)]
        sketch_jobs: Option<usize>,
        /// Build profile.
        #[arg(long, group = "compile_many_profile")]
        quick: bool,
        #[arg(long, group = "compile_many_profile")]
        release: bool,
        /// Verbose compiler output.
        #[arg(short, long)]
        verbose: bool,
        /// Emit JSONL per stage-2 worker with seed/build timing.
        #[arg(long)]
        diag_stage2: bool,
        /// Sketch project directories (each must contain `platformio.ini`).
        #[arg(required = true)]
        sketches: Vec<String>,
    },
    /// PlatformIO-compatible CI command (FastLED/fbuild#242). Drop-in
    /// replacement for `pio ci` that delegates to the `compile-many`
    /// two-stage primitive (FastLED/fbuild#241).
    Ci {
        /// Board id (e.g. "uno", "teensy41"). Matches `pio ci --board`.
        #[arg(short = 'b', long)]
        board: String,
        /// Extra library search directory (repeatable). Mapped to the
        /// `PLATFORMIO_LIB_EXTRA_DIRS` env var, ';' separated on Windows
        /// and ':' separated elsewhere. Matches `pio ci --lib`.
        #[arg(short = 'l', long = "lib")]
        libs: Vec<String>,
        /// Path to a `platformio.ini` to use instead of the per-sketch
        /// one. Mapped to `PLATFORMIO_PROJECT_CONFIG`. Matches
        /// `pio ci --project-conf`.
        #[arg(short = 'c', long = "project-conf")]
        project_conf: Option<String>,
        /// Accepted for compatibility with `pio ci`; build directories
        /// are always kept under `.fbuild/build/...` (no-op).
        #[arg(long)]
        keep_build_dir: bool,
        /// Accepted for compatibility with `pio ci`. Not yet honored;
        /// emits a warning when set.
        #[arg(long)]
        build_dir: Option<String>,
        /// Parallelism for stage 1 (framework + library compile).
        #[arg(long)]
        framework_jobs: Option<usize>,
        /// Parallelism for stage 2 (per-sketch compile + link).
        #[arg(long)]
        sketch_jobs: Option<usize>,
        /// Build profile.
        #[arg(long, group = "ci_profile")]
        quick: bool,
        #[arg(long, group = "ci_profile")]
        release: bool,
        /// Verbose compiler output.
        #[arg(short, long)]
        verbose: bool,
        /// Emit JSONL per stage-2 worker with seed/build timing.
        #[arg(long)]
        diag_stage2: bool,
        /// Sketches to build. Each entry is either a project directory
        /// containing `platformio.ini` or a `.ino` file whose parent
        /// directory is the project. Matches `pio ci` positional args.
        #[arg(required = true)]
        sketches: Vec<String>,
        /// Flash-size reduction mode. MODE: auto, off, safe, aggressive,
        /// printf. Overrides the global `--shrink`. See FastLED/fbuild#493.
        #[arg(long, value_enum, num_args = 0..=1, default_missing_value = "auto", require_equals = true)]
        shrink: Option<CliShrinkMode>,
        /// Disable all shrink optimizations. Equivalent to `--shrink=off`.
        #[arg(long = "no-shrink", conflicts_with = "shrink")]
        no_shrink: bool,
    },
    /// Serial-port utilities (FastLED/fbuild#686 mirror of FastLED's
    /// `ci/util/serial_probe.py`). The current actions are all under
    /// `fbuild serial probe …` — `list`, `find`, and `read`.
    Serial {
        #[command(subcommand)]
        action: super::serial_probe::SerialAction,
    },
    /// End-to-end bring-up orchestrator (FastLED/fbuild#697).
    /// Consolidates the build → flash → reset → monitor → RPC
    /// pipeline that today is split between fbuild and FastLED's
    /// Python `bash autoresearch`. Scaffold today; full
    /// implementation per #697 follow-ups.
    Bringup(super::bringup::BringupArgs),
    /// Serial-port enumeration with FastLED/boards-backed
    /// vendor/product resolution (FastLED/fbuild#741). Renders a
    /// two-row block per port: row 1 = port + VID:PID + descriptor,
    /// row 2 = `└─ vendor / product` from the tiered USB resolver
    /// (`fbuild_core::usb::resolve`).
    Port {
        #[command(subcommand)]
        action: super::port_scan::PortAction,
    },

    /// Read-only host diagnostics (FastLED/fbuild#1750). `fbuild doctor
    /// --check-disk` prints the free space of every root a cold ESP32 build
    /// writes plus the bytes the caches could give back, without building.
    Doctor(super::doctor::DoctorArgs),

    /// Save / restore / list / verify the fbuild cache as a single
    /// portable `.tar.zst` archive (toolchains, platforms, framework,
    /// downloaded archives, sqlite index). FastLED/fbuild#527. Per-board
    /// build payloads (`core`, `framework-libs`, `library-selection`) and
    /// `zccache` are opt-in via `--include` (FastLED/fbuild#1433).
    Cache {
        #[command(subcommand)]
        action: super::cache::CacheAction,
    },
}

/// Subcommands for `fbuild lnk`.
#[derive(Subcommand)]
pub enum LnkAction {
    /// Walk the current dir (or a project root) and fetch every
    /// blob-pointer-referenced blob into the disk cache. Cache hits are
    /// no-ops.
    Pull {
        /// Project root to scan. Defaults to the current directory.
        project_dir: Option<String>,
        /// Also write each resolved blob out as a normal file, so tools that
        /// are not fbuild can consume it (an SD-card copy, the fastled-wasm
        /// VFS packer, `cp` in a release script). The default destination is
        /// the build tree's `resources/` directory, so the source tree stays
        /// clean.
        #[arg(long)]
        materialize: bool,
        /// Write the materialized files under this directory instead of the
        /// build tree. Implies `--materialize`.
        #[arg(long, value_name = "DIR")]
        materialize_dir: Option<String>,
        /// Write each blob beside its pointer (`data/a.bin.fetch` →
        /// `data/a.bin`). Implies `--materialize`; the generated names are
        /// added to the scanned root's `.gitignore`.
        #[arg(long)]
        in_place: bool,
    },
    /// Verify every pointed-at blob in the cache matches its sha256,
    /// without touching the network. Reports mismatches; exits non-zero on
    /// any.
    Check {
        /// Project root to scan. Defaults to the current directory.
        project_dir: Option<String>,
    },
    /// Download a URL once, compute its sha256, and write a new `.fetch`
    /// JSON pointing at it. Useful for adding new resources without
    /// hand-editing JSON.
    Add {
        /// URL to download.
        url: String,
        /// Where to write the pointer. Defaults to the URL's basename with
        /// a `.fetch` suffix, in the current directory; an explicit path is
        /// used exactly as given.
        #[arg(short = 'o', long)]
        output: Option<String>,
    },
}

#[derive(Clone, Copy, Debug, clap::ValueEnum)]
pub enum OnOff {
    On,
    Off,
}

#[derive(Subcommand)]
pub enum DeviceAction {
    /// List all connected devices
    List {
        /// Refresh device discovery before listing
        #[arg(long)]
        refresh: bool,
    },
    /// Show detailed status of a device
    Status {
        /// Serial port (e.g. COM3, /dev/ttyUSB0)
        port: String,
    },
    /// Acquire a lease on a device
    Lease {
        /// Serial port (e.g. COM3, /dev/ttyUSB0)
        port: String,
        /// Lease type: "exclusive" (default) or "monitor"
        #[arg(short = 't', long, default_value = "exclusive")]
        lease_type: String,
        /// Description for the lease
        #[arg(short, long, default_value = "")]
        description: String,
        /// Follow this USB device by serial number across port renumbering
        #[arg(long)]
        track_serial: bool,
        /// Expire an exclusive lease after this many seconds
        #[arg(long)]
        ttl_seconds: Option<std::num::NonZeroU32>,
        /// Process the lease belongs to; the lease ends when it exits
        /// (default: the nearest parent that is not a shell or launcher)
        #[arg(long)]
        owner_pid: Option<u32>,
        /// Name of the agent or job, shown to others next to the owner process.
        /// Needed to tell apart several agents that run in one process
        #[arg(long)]
        owner_label: Option<String>,
    },
    /// Release a lease on a device
    Release {
        /// Serial port (e.g. COM3, /dev/ttyUSB0)
        port: String,
        /// Specific lease ID to release (releases your own leases if omitted)
        #[arg(long)]
        lease_id: Option<String>,
        /// Without --lease-id, release the leases of this process
        /// (default: the nearest parent that is not a shell or launcher)
        #[arg(long)]
        owner_pid: Option<u32>,
        /// Label the lease was taken with, if it has one
        #[arg(long)]
        owner_label: Option<String>,
        /// Also release leases that belong to other owners
        #[arg(long, conflicts_with = "lease_id")]
        force: bool,
    },
    /// Show or change whether a board may only be used under a lease
    RequireLease {
        /// Apply to every user of this machine's daemon; omit to show the setting
        #[arg(value_enum)]
        state: Option<OnOff>,
    },
    /// Forcibly take a device from the current holder
    Take {
        /// Serial port (e.g. COM3, /dev/ttyUSB0)
        port: String,
        /// Mandatory reason for preemption
        #[arg(short, long)]
        reason: String,
        /// Description for the new lease (the reason if omitted)
        #[arg(short, long, default_value = "")]
        description: String,
        /// Expire the new lease after this many seconds
        #[arg(long)]
        ttl_seconds: Option<std::num::NonZeroU32>,
        /// Process the lease belongs to; the lease ends when it exits
        /// (default: the nearest parent that is not a shell or launcher)
        #[arg(long)]
        owner_pid: Option<u32>,
        /// Name of the agent or job, shown to others next to the owner process.
        /// Needed to tell apart several agents that run in one process
        #[arg(long)]
        owner_label: Option<String>,
    },
}

#[derive(Subcommand)]
pub enum DaemonAction {
    /// Stop the daemon gracefully
    Stop,
    /// Show daemon status
    Status,
    /// Restart the daemon (stop then start)
    Restart,
    /// List running daemon instances
    List,
    /// Kill a daemon process (bypasses graceful shutdown)
    Kill {
        /// PID of the daemon to kill (auto-detected if omitted)
        #[arg(long)]
        pid: Option<u32>,
        /// Force kill (SIGKILL/TerminateProcess) instead of graceful termination
        #[arg(short, long)]
        force: bool,
    },
    /// Kill all fbuild-daemon processes
    KillAll {
        /// Force kill (SIGKILL/TerminateProcess) instead of graceful termination
        #[arg(short, long)]
        force: bool,
    },
    /// Show lock status (project locks, serial sessions)
    Locks,
    /// Clear stale locks
    ClearLocks {
        /// Include serial sessions in stale lock cleanup
        #[arg(long)]
        serial: bool,
        /// Close only sessions that the daemon can classify as stale
        #[arg(long)]
        stale: bool,
        /// Target a serial session by port (for example COM11 or /dev/ttyUSB0)
        #[arg(long)]
        port: Option<String>,
        /// Target a serial session by client id
        #[arg(long = "client-id")]
        client_id: Option<String>,
        /// Close a targeted live serial session; requires --port or --client-id
        #[arg(long)]
        force: bool,
    },
    /// Show disk cache statistics
    CacheStats,
    /// Run disk cache garbage collection
    Gc,
    /// Tail daemon logs (alias for `fbuild show daemon`)
    Monitor {
        /// Don't follow the log file (just print last lines and exit)
        #[arg(long)]
        no_follow: bool,
        /// Number of lines to show initially
        #[arg(long, default_value = "50")]
        lines: usize,
    },
    /// Preview running-process service metadata and deferred broker wiring
    #[command(alias = "servicedef")]
    RunningProcess {
        /// Emit machine-readable JSON instead of text
        #[arg(long)]
        json: bool,
    },
}

/// Subcommands under `fbuild bloat`. The parent enum lives so
/// `bloat`-themed actions cohabit cleanly: `graph` (fbuild #463),
/// `lookup`, `retained` (#2676) and `diff` ship today, and the report
/// itself is the parent command's shorthand (`fbuild bloat <input>`).
/// The CI budget gate lives on `fbuild symbols --max-image-flash`
/// (#2661), the default output directory shipped with the report
/// shorthand (#2751) and the #442 end-to-end test landed with
/// `bloat_esp32s3_end_to_end.rs` (#2763, run by
/// `.github/workflows/esp32s3-size-parity.yml`). What is still
/// outstanding on #2654 is only the `bloat`-vs-`symbols` rename ruling.
/// `fbuild build --bloat` is the post-link entry point (#441).
#[derive(Subcommand)]
pub enum BloatCmd {
    /// Render a Graphviz `.dot` back-reference graph rooted at one
    /// symbol. Walks the `referenced_by` data emitted by
    /// `fbuild symbols` (#459) outward, applying cross-archive
    /// termination + per-node fan-out caps + collapse-archive rules
    /// so dense hubs like `printf` stay readable.
    ///
    /// An unknown symbol is an error (exit 1), and several matches are
    /// an error (exit 2) naming the qualified selectors — never a
    /// one-node graph (FastLED/fbuild#2658).
    Graph {
        /// ELF file OR project directory (same resolution as
        /// `fbuild symbols`).
        input: String,
        /// Target symbol (mangled OR demangled — fbuild matches on
        /// either).
        #[arg(long, short = 's')]
        symbol: String,
        #[command(flatten)]
        map: super::map_source::MapSource,
        /// Cross-toolchain `nm` (auto-resolved when omitted).
        #[arg(long)]
        nm: Option<String>,
        /// Cross-toolchain `c++filt` (derived from `nm` stem when
        /// omitted).
        #[arg(long = "cppfilt")]
        cppfilt: Option<String>,
        /// Path to a `build_info.json` that carries toolchain paths.
        #[arg(long = "build-info")]
        build_info: Option<String>,
        /// Output path for the `.dot` file. Defaults to stdout.
        #[arg(short = 'o', long = "output")]
        output: Option<String>,
        /// Traversal depth: `adaptive` (default) or `<N>` for a fixed
        /// hop count.
        #[arg(long, default_value = "adaptive")]
        depth: String,
        /// Per-node fan-out cap (excess collapses into a `(… and N
        /// more)` super-node).
        #[arg(long = "fan-out", default_value = "5")]
        fan_out: usize,
        /// Hard cap on traversal depth (safety belt for adaptive).
        #[arg(long = "max-depth", default_value = "4")]
        max_depth: u32,
        /// Comma-separated archive list to collapse into per-archive
        /// super-nodes.
        #[arg(long = "collapse-archive", default_value = "libc.a,libgcc.a")]
        collapse_archive: String,
        /// Comma-separated archive list to drop from the graph.
        #[arg(long = "exclude-archive", default_value = "")]
        exclude_archive: String,
    },
    /// Attribute bytes by removal: an immediate-dominator tree over the typed
    /// reference graph answers "what do I get back if I remove this?".
    ///
    /// Prints exclusive retained bytes per symbol (removing it frees all of
    /// them), the roots that keep the image alive, per-archive and per-object
    /// roll-ups, strongly connected components (bytes that cannot be removed
    /// piecewise), the unreachable-from-any-root bucket, and the reachable
    /// share of sized bytes as a confidence figure (#2676).
    Retained {
        /// ELF file OR project directory (same resolution as `fbuild symbols`).
        input: String,
        /// Rows in each ranked table (0 keeps every row).
        #[arg(long, default_value = "20")]
        top: usize,
        /// Emit the whole report as JSON instead of the text block.
        #[arg(long)]
        json: bool,
        #[command(flatten)]
        map: super::map_source::MapSource,
        /// Cross-toolchain `nm` (auto-resolved when omitted).
        #[arg(long)]
        nm: Option<String>,
        /// Cross-toolchain `c++filt` (derived from `nm` stem when omitted).
        #[arg(long = "cppfilt")]
        cppfilt: Option<String>,
        /// Path to a `build_info.json` that carries toolchain paths.
        #[arg(long = "build-info")]
        build_info: Option<String>,
    },
    /// Print the bloat metric for a single demangled (or mangled)
    /// symbol — size, archive, object, region, per-symbol callers,
    /// callees, TU-level referencers. Designed for AI optimisation
    /// passes that know the symbol they want to query without
    /// re-rendering the whole top-N report.
    ///
    /// Resolution: exact demangled match wins; falls back to a
    /// substring search; `--symbol-mangled` is always exact. Either
    /// name can match multiple symbols; append `@0xADDRESS` or
    /// `@0xADDRESS@SECTION` for overlapping output sections.
    ///
    /// Machine output (FastLED/fbuild#2658): stdout carries exactly one
    /// JSON envelope `{status: hit|ambiguous|miss, query, matches: [...]}`
    /// and nothing else; diagnostics go to stderr. Exit codes: 0 hit,
    /// 1 miss, 2 ambiguous (several rows matched; re-run with a
    /// qualified `name@0xADDRESS`).
    /// Per-symbol delta between two bloat reports: `added` / `removed` /
    /// `grew` / `shrunk` rows plus the net flash and RAM change.
    ///
    /// Each input may be a `report.json` written by `fbuild symbols --json`,
    /// an ELF, or a project directory — the same resolution as `fbuild
    /// bloat` itself, so two reports can be diffed without re-running the
    /// analyzer (FastLED/fbuild#2654, phase 4 of #434, #440).
    Diff {
        /// Report A: `report.json`, an ELF, or a project directory.
        a: String,
        /// Report B, same forms as A.
        b: String,
        /// Pick this environment when an input is a project directory.
        #[arg(short = 'e', long)]
        environment: Option<String>,
        /// Rows to show in the text table (0 keeps every row).
        #[arg(long, default_value_t = SYMBOLS_TOP_DEFAULT)]
        top: usize,
        /// Write the structured delta report to PATH as JSON.
        #[arg(long)]
        json: Option<String>,
        /// Cross-toolchain `nm` (auto-resolved when omitted).
        #[arg(long)]
        nm: Option<String>,
        /// Cross-toolchain `c++filt` (derived from `nm` stem when omitted).
        #[arg(long = "cppfilt")]
        cppfilt: Option<String>,
        /// Path to a `build_info.json` that carries toolchain paths.
        #[arg(long = "build-info")]
        build_info: Option<String>,
    },
    #[command(group = clap::ArgGroup::new("lookup_key").required(true))]
    Lookup {
        /// ELF file OR project directory (same resolution as
        /// `fbuild symbols`).
        input: String,
        /// Demangled symbol name. Exact match wins; falls back to
        /// substring search when no exact match. Several matches are
        /// listed; select one with `name@0xADDRESS`.
        #[arg(long, short = 's', group = "lookup_key")]
        symbol: Option<String>,
        /// Mangled symbol name. Exact match only.
        #[arg(long = "symbol-mangled", group = "lookup_key")]
        symbol_mangled: Option<String>,
        /// Emit the result as JSON instead of the human text block.
        #[arg(long)]
        json: bool,
        #[command(flatten)]
        map: super::map_source::MapSource,
        /// Cross-toolchain `nm` (auto-resolved when omitted).
        #[arg(long)]
        nm: Option<String>,
        /// Cross-toolchain `c++filt` (derived from `nm` stem when
        /// omitted).
        #[arg(long = "cppfilt")]
        cppfilt: Option<String>,
        /// Path to a `build_info.json` that carries toolchain paths.
        #[arg(long = "build-info")]
        build_info: Option<String>,
    },
}

/// `fbuild ide <action>` — today only `select` (interactive environment
/// picker). Nested under `Commands::Ide` alongside its own `project_dir` /
/// `environment` / `no_launch` args: when the first token after `ide`
/// doesn't match a known action name, clap falls back to treating it as
/// `Commands::Ide`'s own `project_dir` positional (FastLED/fbuild#1076
/// Phase 1).
#[derive(Subcommand, Debug)]
pub enum IdeAction {
    /// Interactively choose (and persist) the PlatformIO environment used
    /// for this project's IDE config, then regenerate the compile database
    /// and `.clangd` / `.zed/*` files for it.
    Select {
        project_dir: Option<String>,
        /// Non-interactive: pick this environment directly instead of
        /// prompting.
        #[arg(short = 'e', long)]
        environment: Option<String>,
    },
}

/// Resolve project_dir: prefer the subcommand's value, fall back to the top-level positional arg,
/// then default to ".".  This lets callers write either `fbuild build <dir>` or `fbuild <dir> build`.
pub fn resolve_project_dir(
    subcommand_dir: Option<String>,
    top_level_dir: &Option<String>,
) -> String {
    let raw = subcommand_dir
        .or_else(|| top_level_dir.clone())
        .unwrap_or_else(|| ".".to_string());
    // Send the daemon an absolute path. A relative one is read against the
    // daemon's working directory, and every path derived from it stays
    // relative while the compiler runs from the project dir -- which is how
    // `fbuild ci/kitchensink build` lost its libraries' include paths
    // (FastLED/fbuild#1441). Lexical only: symlinks are not resolved.
    std::path::absolute(&raw)
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or(raw)
}

/// Known subcommand names for arg rewriting.
pub const KNOWN_SUBCOMMANDS: &[&str] = &[
    "build",
    "clean",
    "deploy",
    "monitor",
    "reset",
    "purge",
    "show",
    "daemon",
    "device",
    "mcp",
    "clang-tidy",
    "iwyu",
    "clangd-config",
    "ide",
    "debug",
    "plotter",
    "build-progress",
    "boards",
    "libraries",
    "clang-query",
    "test-emu",
    "lib-select",
    "compile-many",
    "ci",
    "symbols",
    "bloat",
    "sync",
    "install",
    "buildfs",
    "uploadfs",
];

/// First-level subcommands whose first token is itself a subcommand, with
/// the actions they dispatch on. `fbuild <dir> bloat lookup …` must become
/// `fbuild bloat lookup <dir> …`: the input is `lookup`'s own positional,
/// so inserting the dir right after `bloat` made it read as the action
/// (FastLED/fbuild#2654).
const NESTED_SUBCOMMANDS: &[(&str, &[&str])] = &[("bloat", BLOAT_SUBCOMMANDS)];

/// Rewrite `fbuild <dir> <subcommand> ...` → `fbuild <subcommand> <dir> ...`
/// so that both `fbuild build <dir>` and `fbuild <dir> build` work.
pub fn rewrite_args() -> Vec<String> {
    rewrite_argv(std::env::args().collect())
}

/// The rewrite itself, taking its argv so it can be tested. Returns the argv
/// unchanged when no rewrite applies.
pub fn rewrite_argv(args: Vec<String>) -> Vec<String> {
    if args.len() >= 3 {
        let first = &args[1];
        let second = &args[2];
        // If first arg is NOT a subcommand and second IS, swap them
        if !first.starts_with('-')
            && !KNOWN_SUBCOMMANDS.contains(&first.as_str())
            && KNOWN_SUBCOMMANDS.contains(&second.as_str())
        {
            let nested_actions = NESTED_SUBCOMMANDS
                .iter()
                .find(|(parent, _)| parent == second)
                .map(|(_, actions)| *actions);
            let mut rewritten = Vec::with_capacity(args.len());
            rewritten.push(args[0].clone());
            rewritten.push(second.clone()); // subcommand first
            let mut consumed = 3;
            if let Some(actions) = nested_actions {
                if args.len() >= 4 && actions.contains(&args[3].as_str()) {
                    rewritten.push(args[3].clone()); // nested action second
                    consumed = 4;
                }
            }
            rewritten.push(first.clone()); // project_dir second
            rewritten.extend(args[consumed..].iter().cloned());
            return rewritten;
        }
    }
    args
}

/// Parse argv, naming the stamped build id in the long `--version` output
/// (FastLED/fbuild#1742).
///
/// `-V` keeps printing the bare workspace version, so scripts that parse it are
/// unaffected; only the long form gains the `+git.<commit>` build metadata.
/// The value is attached here rather than through a `#[command(version)]`
/// literal because it is computed by `fbuild-core`'s build script.
pub(super) fn parse_cli<I, T>(args: I) -> Cli
where
    I: IntoIterator<Item = T>,
    T: Into<std::ffi::OsString> + Clone,
{
    use clap::{CommandFactory, FromArgMatches};
    // clap's `long_version` borrows for the process lifetime and the workspace
    // does not enable clap's `string` feature, so the computed id is leaked
    // instead of widening a dependency feature for one startup string.
    let long_version: &'static str =
        Box::leak(fbuild_core::build_id::long_version().into_boxed_str());
    let matches = Cli::command()
        .long_version(long_version)
        .get_matches_from(args);
    match Cli::from_arg_matches(&matches) {
        Ok(cli) => cli,
        Err(error) => error.exit(),
    }
}
