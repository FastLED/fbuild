//! Fallback policy for the in-process (`espflash-native`) verify/write paths.
//!
//! A failed native verify/write normally falls back to `esptool`. The single
//! exception is [`FbuildError::PortStillHeld`]: the abandoned blocking
//! operation still owns the serial port, so a fallback tool would only fail
//! with a misleading `EBUSY` and hide the root cause (FastLED/fbuild#2709).

use fbuild_core::Result;

use super::verify::VerifyOutcome;
use crate::DeploymentResult;

/// Success -> the outcome; port still held -> `Err(PortStillHeld)`; any other
/// native failure -> `Ok(None)` so the caller falls back to `esptool`.
pub(super) fn native_verify_or_fallback_outcome(
    port: &str,
    outcome: Result<VerifyOutcome>,
) -> Result<Option<VerifyOutcome>> {
    match outcome {
        Ok(outcome) => Ok(Some(outcome)),
        Err(e) if e.is_port_still_held() => Err(e),
        Err(e) => {
            tracing::warn!(
                port,
                "native verify-flash failed ({}); falling back to esptool",
                e
            );
            Ok(None)
        }
    }
}

/// Success -> the deployment; port still held -> `Err(PortStillHeld)`; a
/// non-successful or otherwise failed native write -> `Ok(None)` (fall back).
pub(super) fn native_write_or_fallback_outcome(
    port: &str,
    label: &str,
    outcome: Result<DeploymentResult>,
) -> Result<Option<DeploymentResult>> {
    match outcome {
        Ok(result) if result.success => Ok(Some(result)),
        Ok(result) => {
            tracing::warn!(
                port,
                "native {} reported failure ({}); falling back to esptool",
                label,
                result.message
            );
            Ok(None)
        }
        Err(e) if e.is_port_still_held() => Err(e),
        Err(e) => {
            tracing::warn!(
                port,
                "native {} failed ({}); falling back to esptool",
                label,
                e
            );
            Ok(None)
        }
    }
}

#[cfg(test)]
mod tests {
    use fbuild_core::FbuildError;

    use super::*;

    fn still_held() -> FbuildError {
        FbuildError::PortStillHeld {
            operation: "native verify".to_string(),
            port: "/dev/ttyACM0".to_string(),
            budget_secs: 30,
            grace_secs: 60,
        }
    }

    #[test]
    fn verify_propagates_port_still_held_instead_of_falling_back() {
        let err = native_verify_or_fallback_outcome("/dev/ttyACM0", Err(still_held()))
            .expect_err("PortStillHeld must propagate instead of falling back to esptool");
        assert!(err.is_port_still_held());
        assert!(err.to_string().contains("/dev/ttyACM0 is still held"));
    }

    #[test]
    fn verify_falls_back_on_an_ordinary_error() {
        let ordinary = FbuildError::DeployFailed("sync failed".to_string());
        assert!(
            native_verify_or_fallback_outcome("/dev/ttyACM0", Err(ordinary))
                .expect("ordinary native verify error should fall back")
                .is_none()
        );
    }

    #[test]
    fn write_propagates_port_still_held_instead_of_falling_back() {
        let err =
            native_write_or_fallback_outcome("/dev/ttyACM0", "write-flash", Err(still_held()))
                .expect_err("PortStillHeld must propagate instead of falling back to esptool");
        assert!(err.is_port_still_held());
    }

    #[test]
    fn write_falls_back_on_an_ordinary_error() {
        let ordinary = FbuildError::DeployFailed("stub write error".to_string());
        assert!(
            native_write_or_fallback_outcome("/dev/ttyACM0", "write-flash", Err(ordinary))
                .expect("ordinary native write error should fall back")
                .is_none()
        );
    }
}
