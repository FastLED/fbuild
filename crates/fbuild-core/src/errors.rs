//! The top-level [`FbuildError`] type and the [`Result`] alias.
//!
//! Split out of `lib.rs` to keep every file under the LOC gate; `lib.rs`
//! re-exports both so `fbuild_core::FbuildError` keeps working.

/// Top-level error type for fbuild operations.
#[derive(Debug, thiserror::Error)]
pub enum FbuildError {
    #[error("build failed: {0}")]
    BuildFailed(String),

    #[error("deploy failed: {0}")]
    DeployFailed(String),

    /// A timed-out in-process deploy operation did not release its serial port
    /// within the release grace, so the port is still held open by an abandoned
    /// blocking thread (FastLED/fbuild#2709).
    ///
    /// Callers must surface this error directly instead of falling back to
    /// another tool (such as `esptool`) that would immediately fail with a
    /// misleading `EBUSY` / "Device or resource busy" error.
    #[error(
        "{operation} timed out after {budget_secs}s on {port}, and {port} is still held \
         by the abandoned operation {grace_secs}s later"
    )]
    PortStillHeld {
        operation: String,
        port: String,
        budget_secs: u64,
        grace_secs: u64,
    },

    /// Pre-deploy artifact size check failed — the firmware binary
    /// would not fit in the board's flash region. FastLED/fbuild#690.
    ///
    /// Carries structured fields so `bash autoresearch <board>` can
    /// show the user exactly what overflowed without parsing the
    /// `Display` string.
    #[error(
        "firmware too large for board `{board}`: artifact is {actual} bytes, \
         board flash region is {max} bytes ({percent_used:.1}% required vs 100%)"
    )]
    FirmwareTooLarge {
        board: String,
        actual: u64,
        max: u64,
        percent_used: f64,
    },

    /// Requested deploy method is not in the board's supported list.
    /// FastLED/fbuild#692.
    ///
    /// Fail-fast guard so a user picking the wrong `upload_protocol`
    /// gets "this board doesn't do OTA" instead of a 30-180 s
    /// backend-specific timeout. The `Display` impl spells out every
    /// supported alternative so the next attempt has a chance of
    /// being right.
    #[error(
        "deploy method `{requested}` is not supported on board `{board}`. \
         Supported: {supported}. Use one of those instead."
    )]
    UnsupportedDeployMethod {
        board: String,
        requested: String,
        /// Comma-separated for the `Display` impl; structured access
        /// via `.supported_methods()` if reconstruction is needed.
        supported: String,
    },

    /// A bundled board fbuild knows it cannot build: its platform has no
    /// orchestrator, or it needs a core fbuild does not install.
    /// FastLED/fbuild#2039.
    ///
    /// Raised at board resolution, before any package download, so the user
    /// sees the board and the reason instead of a compiler failure.
    #[error("board '{board}' cannot be built by fbuild: {reason}")]
    UnsupportedBoard { board: String, reason: String },

    #[error("serial error: {0}")]
    SerialError(String),

    #[error("config error: {0}")]
    ConfigError(String),

    #[error("package error: {0}")]
    PackageError(String),

    #[error("daemon error: {0}")]
    DaemonError(String),

    #[error("{message}")]
    CommandFailed { message: String, exit_code: i32 },

    /// A subprocess was terminated by a signal instead of exiting.
    ///
    /// A kill is not a verdict about the input: the compiler never evaluated
    /// the source. It is a distinct kind precisely so a caller that caches
    /// failures can tell the two apart and leave the transient one uncached
    /// (FastLED/fbuild#1628 ask 2, #1630).
    #[error("{message}")]
    ProcessTerminated { message: String, exit_code: i32 },

    #[error("timeout: {0}")]
    Timeout(String),

    #[error("io error: {0}")]
    Io(#[from] std::io::Error),

    #[error("{0}")]
    Other(String),
}

pub type Result<T> = std::result::Result<T, FbuildError>;

impl FbuildError {
    /// True when a subprocess was killed by a signal rather than exiting.
    ///
    /// Such a failure says nothing about the source — nothing was compiled and
    /// no diagnostic was written — so a caller that remembers failures
    /// (framework libraries keep a persistent negative-cache marker) must skip
    /// that write; a retry must recompile, not replay the kill
    /// (FastLED/fbuild#1628 ask 2, #1630).
    pub fn is_signal_kill(&self) -> bool {
        matches!(self, Self::ProcessTerminated { .. })
    }

    /// True when an abandoned in-process blocking operation still owns the
    /// target serial port after its release grace expired (FastLED/fbuild#2709).
    ///
    /// Callers must not fall back to another deploy tool while the port is
    /// still held open — that fallback would only fail with a misleading
    /// `EBUSY` ("Device or resource busy") and hide the root cause.
    pub fn is_port_still_held(&self) -> bool {
        matches!(self, Self::PortStillHeld { .. })
    }
}
