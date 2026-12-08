//! Warm-timing sampling for the AC#5 gate.
//!
//! A single warm sample per example makes the gate host-noise sensitive. On a
//! 16-core host on 2026-12-07 one example breached 50 ms twice out of eight
//! runs (Chromancer 50.69 ms while a sibling `nix eval` held 4 cores; Blink
//! 58.89 ms on a run that followed a load spike) while every example's steady
//! band stayed at 36-45 ms (48 samples, median 38.87 ms). Reporting the MEDIAN
//! of N warm calls keeps the gate honest: a real resolver regression raises
//! every sample and still breaches, while one scheduling hiccup cannot red it.
//! The spread (`min`/`max`) is still recorded so noise remains visible.

/// Warm calls measured per example after the priming call, by default.
pub const DEFAULT_WARM_SAMPLES: usize = 5;

/// Median of `samples`, or `None` when there is nothing to measure.
///
/// An even sample count averages the two middle values.
pub fn median_of(samples: &[f64]) -> Option<f64> {
    if samples.is_empty() {
        return None;
    }
    let mut sorted = samples.to_vec();
    sorted.sort_by(f64::total_cmp);
    let mid = sorted.len() / 2;
    Some(if sorted.len().is_multiple_of(2) {
        (sorted[mid - 1] + sorted[mid]) / 2.0
    } else {
        sorted[mid]
    })
}

/// Parse `--warm-samples <n>` / `--warm-samples=<n>`, defaulting to
/// [`DEFAULT_WARM_SAMPLES`]. Zero is refused: a gate needs a sample.
pub fn parse_warm_samples(args: &[String]) -> Result<usize, String> {
    let flag = "--warm-samples";
    let prefix = format!("{flag}=");
    let mut iter = args.iter().skip(1);
    while let Some(arg) = iter.next() {
        let raw = if arg == flag {
            match iter.next() {
                Some(value) => value.as_str(),
                None => return Err(format!("{flag} requires a value")),
            }
        } else if let Some(rest) = arg.strip_prefix(prefix.as_str()) {
            rest
        } else {
            continue;
        };
        let parsed: usize = raw
            .parse()
            .map_err(|error| format!("{flag} expects a positive integer, got {raw:?}: {error}"))?;
        if parsed == 0 {
            return Err(format!("{flag} must be at least 1 (a gate needs a sample)"));
        }
        return Ok(parsed);
    }
    Ok(DEFAULT_WARM_SAMPLES)
}
