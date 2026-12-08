//! Unit tests for the warm-sampling helpers in `warm_sample.rs`.
//!
//! The bench binaries carry `test = false` (FastLED/fbuild#1577), so the
//! helpers live in their own module and this target includes it by path.

#[path = "warm_sample.rs"]
mod warm_sample;

use warm_sample::{DEFAULT_WARM_SAMPLES, median_of, parse_warm_samples};

fn args(list: &[&str]) -> Vec<String> {
    list.iter().map(|value| value.to_string()).collect()
}

#[test]
fn median_of_odd_count_is_the_middle_sample() {
    assert_eq!(median_of(&[30.0, 10.0, 20.0]), Some(20.0));
}

#[test]
fn median_of_even_count_averages_the_two_middles() {
    assert_eq!(median_of(&[40.0, 10.0, 30.0, 20.0]), Some(25.0));
}

#[test]
fn median_of_nothing_is_none() {
    assert_eq!(median_of(&[]), None);
}

/// The 2026-12-07 Blink samples: one 58.89 ms hiccup among four 36-40 ms calls
/// breached the single-sample gate but must not move the median past 50 ms.
#[test]
fn one_load_spike_does_not_breach_the_gate() {
    let samples = [39.78, 36.61, 58.89, 38.70, 36.18];
    let median = median_of(&samples).expect("samples present");
    assert!(
        median < 50.0,
        "median {median} ms should stay under the gate"
    );
    assert!(samples.iter().cloned().fold(f64::MIN, f64::max) > 50.0);
}

/// A real regression lifts every sample, so the median must still breach.
#[test]
fn a_uniform_regression_still_breaches() {
    let samples = [61.0, 64.5, 58.2, 63.1, 60.4];
    let median = median_of(&samples).expect("samples present");
    assert!(median > 50.0, "median {median} ms must breach the gate");
}

#[test]
fn warm_samples_defaults_to_five() {
    assert_eq!(
        parse_warm_samples(&args(&["bench"])),
        Ok(DEFAULT_WARM_SAMPLES)
    );
    assert_eq!(DEFAULT_WARM_SAMPLES, 5);
}

#[test]
fn warm_samples_reads_separate_and_equals_forms() {
    assert_eq!(
        parse_warm_samples(&args(&["bench", "--warm-samples", "3"])),
        Ok(3)
    );
    assert_eq!(
        parse_warm_samples(&args(&["bench", "--warm-samples=11"])),
        Ok(11)
    );
}

#[test]
fn warm_samples_refuses_zero_and_garbage_and_a_dangling_flag() {
    assert!(parse_warm_samples(&args(&["bench", "--warm-samples", "0"])).is_err());
    assert!(parse_warm_samples(&args(&["bench", "--warm-samples", "many"])).is_err());
    assert!(parse_warm_samples(&args(&["bench", "--warm-samples"])).is_err());
}
