//! `fbuild symbols --max-image-flash` / `--max-image-ram`: the CI size-budget
//! gate (FastLED/fbuild#2661).
//!
//! The gate reads the two numbers that come from the ELF section headers and
//! therefore do not depend on symbol attribution, the linker map or `nm`:
//! `image_flash` (every byte that is programmed into flash, #1456) and
//! `static_ram` (code plus variables, without heap and stack, #2659). That is
//! what makes this gate usable from CI without a Python wrapper.
//!
//! A budget with nothing to measure against is an ERROR, not a pass: a gate
//! that silently stops gating is worse than no gate at all (#2680).

use fbuild_core::{FbuildError, Result};

/// A measured value over its budget.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BudgetViolation {
    /// The report field the budget names (`image_flash` / `static_ram`).
    pub metric: &'static str,
    /// Measured bytes.
    pub actual: u64,
    /// Budget in bytes.
    pub limit: u64,
}

impl BudgetViolation {
    /// `image_flash is 46080 B, over the 40960 B budget by 5120 B`.
    pub fn describe(&self) -> String {
        format!(
            "{} is {} B, over the {} B budget by {} B",
            self.metric,
            self.actual,
            self.limit,
            self.actual - self.limit
        )
    }
}

/// Check the two size budgets against the report's section-header measurements.
///
/// `max_image_flash` / `max_image_ram` are the budgets the user passed; a
/// budget that is `None` is not checked. Equal to the budget passes — the limit
/// is inclusive, so `--max-image-flash 32768` accepts exactly 32 KiB.
pub fn check_budgets(
    image_flash: Option<u64>,
    static_ram: Option<u64>,
    max_image_flash: Option<u64>,
    max_image_ram: Option<u64>,
) -> Result<Vec<BudgetViolation>> {
    let mut violations = Vec::new();
    for (metric, measured, limit) in [
        ("image_flash", image_flash, max_image_flash),
        ("static_ram", static_ram, max_image_ram),
    ] {
        let Some(limit) = limit else { continue };
        let Some(actual) = measured else {
            return Err(FbuildError::BuildFailed(format!(
                "cannot check the {metric} budget: the ELF carried no {metric} \
                 (its section headers could not be read); drop --max-{} or pass an ELF",
                metric.replace('_', "-")
            )));
        };
        if actual > limit {
            violations.push(BudgetViolation {
                metric,
                actual,
                limit,
            });
        }
    }
    Ok(violations)
}

#[cfg(test)]
mod tests {
    use super::check_budgets;

    #[test]
    fn no_budget_checks_nothing_even_when_unmeasurable() {
        let found = check_budgets(None, None, None, None).expect("no budget, no error");
        assert!(found.is_empty());
    }

    #[test]
    fn exactly_at_the_budget_passes() {
        let found = check_budgets(Some(32_768), Some(4_096), Some(32_768), Some(4_096))
            .expect("measurable");
        assert!(found.is_empty(), "the limit is inclusive: {found:?}");
    }

    #[test]
    fn flash_over_budget_is_one_violation_with_the_overage() {
        let found = check_budgets(Some(46_080), Some(100), Some(40_960), None).expect("measurable");
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].metric, "image_flash");
        assert_eq!(found[0].actual, 46_080);
        assert_eq!(found[0].limit, 40_960);
        assert_eq!(
            found[0].describe(),
            "image_flash is 46080 B, over the 40960 B budget by 5120 B"
        );
    }

    #[test]
    fn both_regions_report_in_flash_then_ram_order() {
        let found = check_budgets(Some(200), Some(100), Some(100), Some(64)).expect("measurable");
        assert_eq!(found.len(), 2);
        assert_eq!(found[0].metric, "image_flash");
        assert_eq!(
            found[0].describe(),
            "image_flash is 200 B, over the 100 B budget by 100 B"
        );
        assert_eq!(found[1].metric, "static_ram");
        assert_eq!(
            found[1].describe(),
            "static_ram is 100 B, over the 64 B budget by 36 B"
        );
    }

    #[test]
    fn a_budget_without_a_measurement_is_an_error_not_a_pass() {
        // The whole point of the gate: silently skipping it would let CI go
        // green on an image it never measured (#2680).
        let error =
            check_budgets(None, Some(10), Some(1_024), None).expect_err("no image_flash to check");
        let message = format!("{error}");
        assert!(
            message.contains("cannot check the image_flash budget"),
            "{message}"
        );
        assert!(message.contains("--max-image-flash"), "{message}");
        // The region without a budget is still allowed to be unmeasurable.
        assert!(
            check_budgets(None, Some(10), None, Some(20))
                .expect("ram only")
                .is_empty()
        );
    }
}
