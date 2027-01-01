//! `fbuild symbols --quiet` / `--verbose` — how much of the run's own
//! narration reaches the terminal (FastLED/fbuild#2660, item 7).
//!
//! Neither flag changes the report itself: the text table, the `--json`
//! document and the `--output-dir` files are the product and come out the same
//! either way. What changes is the narration around it.
//!
//! * `--quiet` hides the notices — which `build_info.json` the toolchain hints
//!   came from, a stale `cppfilt_path` / `nm_path`, a metadata file that names
//!   no environment, and the "Wrote N symbols to …" summary. It never hides an
//!   error, and never an analysis degradation: those say that the numbers
//!   below them changed (FastLED/fbuild#2680).
//! * `--verbose` keeps the notices and adds how the report was resolved (the
//!   ELF, the environment, the tool hints, the linker map). A report is
//!   usually run against someone else's build directory, so "which `nm` did
//!   this believe in" is the first question a surprising number raises.
//!
//! Both flags are clap-level conflicts, so one run is quiet or verbose, never
//! both (`args.rs`).

use std::fmt::Display;
use std::path::Path;

use crate::output;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Verbosity {
    /// Neither flag: the notices print.
    #[default]
    Normal,
    /// `--quiet`: they do not.
    Quiet,
    /// `--verbose`: they print, and the resolution is described.
    Verbose,
}

impl Verbosity {
    /// `--quiet` and `--verbose` conflict in `args.rs`, so at most one is set;
    /// the mapping is spelled out here anyway so the quiet side can never be
    /// reached by accident.
    #[must_use]
    pub fn from_flags(quiet: bool, verbose: bool) -> Self {
        match (quiet, verbose) {
            (true, _) => Self::Quiet,
            (_, true) => Self::Verbose,
            _ => Self::Normal,
        }
    }

    /// False only under `--quiet`: whether this run prints its notices.
    #[must_use]
    pub fn shows_notices(self) -> bool {
        self != Self::Quiet
    }

    /// True only with `--verbose`: whether the resolution is described.
    #[must_use]
    pub fn shows_detail(self) -> bool {
        self == Self::Verbose
    }

    /// An actionable hint about the run's inputs — a stale tool path, metadata
    /// that names no environment. Hidden by `--quiet`.
    pub fn notice(self, message: impl Display) {
        if self.shows_notices() {
            output::visible_warning(message);
        }
    }

    /// A plain note on stderr (no `WARNING:` prefix). Hidden by `--quiet`.
    pub fn note(self, message: impl Display) {
        if self.shows_notices() {
            output::diagnostic(message);
        }
    }

    /// The report's own summary line ("Wrote N symbols to …"): it narrates the
    /// run rather than the report, so `--quiet` hides it and the report — the
    /// text table, the JSON, the written files — still prints.
    pub fn summary(self, message: impl Display) {
        if self.shows_notices() {
            output::result(message);
        }
    }

    /// How the report was resolved, one `symbols: verbose: <fact>: <value>`
    /// line per fact. Printed only with `--verbose`.
    pub fn describe(&self, facts: &[(&str, String)]) {
        if !self.shows_detail() {
            return;
        }
        for (fact, value) in facts {
            output::diagnostic(format!("symbols: verbose: {fact}: {value}"));
        }
    }

    /// Says that a `cppfilt_path` in the build metadata is no longer on disk,
    /// and what demangled the names instead (FastLED/fbuild#2660 item 4).
    /// `stale` is the metadata's path, `used` the stand-in that was resolved.
    pub fn stale_cppfilt_notice(self, stale: Option<&Path>, used: Option<&Path>) {
        let Some(stale) = stale else {
            return;
        };
        let used = match used {
            Some(path) => format!("using {} instead", path.display()),
            None => {
                "names come from the built-in demangler (pass --cppfilt to run one)".to_string()
            }
        };
        self.notice(format!(
            "symbols: build_info cppfilt_path {} does not exist; {used}",
            stale.display()
        ));
    }
}

/// A path as the report spells it, for the `--verbose` block.
#[must_use]
pub fn describe_path(path: &Path) -> String {
    path.display().to_string()
}

/// The same for a hint that may be absent, spelled `none`.
#[must_use]
pub fn describe_optional(path: Option<&Path>) -> String {
    path.map_or_else(|| "none".to_string(), describe_path)
}

#[cfg(test)]
mod tests {
    use super::Verbosity;

    #[test]
    fn a_flag_picks_the_verbosity() {
        assert_eq!(Verbosity::from_flags(false, false), Verbosity::Normal);
        assert_eq!(Verbosity::from_flags(true, false), Verbosity::Quiet);
        assert_eq!(Verbosity::from_flags(false, true), Verbosity::Verbose);
    }

    #[test]
    fn defaults_are_normal() {
        assert_eq!(Verbosity::default(), Verbosity::Normal);
    }

    #[test]
    fn quiet_hides_notices_and_shows_no_detail() {
        assert!(!Verbosity::Quiet.shows_notices());
        assert!(!Verbosity::Quiet.shows_detail());
    }

    #[test]
    fn verbose_shows_both() {
        assert!(Verbosity::Verbose.shows_notices());
        assert!(Verbosity::Verbose.shows_detail());
    }

    #[test]
    fn normal_shows_notices_but_no_detail() {
        assert!(Verbosity::Normal.shows_notices());
        assert!(!Verbosity::Normal.shows_detail());
    }
}
