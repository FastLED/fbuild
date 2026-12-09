//! Runtime CDC target selection for RP-series deployment.

use std::collections::BTreeSet;

use fbuild_core::{FbuildError, Result};

use super::PicoCdcPort;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct RequestedRuntimeTarget {
    pub(super) port: String,
    pub(super) serial_number: Option<String>,
    pub(super) vendor_id: u16,
    pub(super) product_id: u16,
}

pub(super) fn serial_selector(selector: &str) -> Option<&str> {
    selector
        .get(..4)
        .filter(|prefix| prefix.eq_ignore_ascii_case("SER="))
        .map(|_| &selector[4..])
        .filter(|serial| !serial.is_empty())
}

/// Identity/health line for refusing or reporting a known-unhealthy record
/// (FastLED/fbuild#1147: diagnostic visibility is not deploy eligibility).
pub(super) fn describe_unhealthy(port: &PicoCdcPort) -> String {
    let problem = port
        .health
        .problem_code()
        .map(|code| format!("; problem code {code}"))
        .unwrap_or_default();
    let instance = port
        .instance_id
        .as_deref()
        .map(|value| format!("; instance {value}"))
        .unwrap_or_default();
    format!(
        "{} (health {}{problem}{instance})",
        port.name,
        port.health.label()
    )
}

/// Snapshot only CDC names that were eligible before the flash. A stale
/// Windows devnode may later return healthy under the same COM name; treating
/// that historical phantom name as already present would hide the recovered
/// endpoint from post-flash discovery.
pub(super) fn preflash_eligible_port_names(candidates: &[PicoCdcPort]) -> BTreeSet<String> {
    candidates
        .iter()
        .filter(|candidate| !candidate.health.is_known_unhealthy())
        .map(|candidate| candidate.name.clone())
        .collect()
}

fn matches_usb_serial(port: &PicoCdcPort, serial: &str) -> bool {
    port.serial_number
        .as_deref()
        .is_some_and(|value| value.eq_ignore_ascii_case(serial))
}

pub(super) fn resolve_requested_runtime_target(
    selector: &str,
    candidates: &[PicoCdcPort],
) -> Result<RequestedRuntimeTarget> {
    let matches: Vec<_> = if let Some(serial) = serial_selector(selector) {
        candidates
            .iter()
            .filter(|candidate| matches_usb_serial(candidate, serial))
            .collect()
    } else {
        candidates
            .iter()
            .filter(|candidate| candidate.name == selector)
            .collect()
    };
    if matches.is_empty() {
        return Err(FbuildError::DeployFailed(format!(
            "RP2040 runtime selector {selector:?} did not match a catalogue-identified CDC port"
        )));
    }
    let eligible: Vec<_> = matches
        .iter()
        .copied()
        .filter(|candidate| !candidate.health.is_known_unhealthy())
        .collect();
    match eligible.as_slice() {
        [only] => Ok(RequestedRuntimeTarget {
            port: only.name.clone(),
            serial_number: only.serial_number.clone(),
            vendor_id: only.vendor_id,
            product_id: only.product_id,
        }),
        // An explicit selector never overrides known-unhealthy Windows PnP
        // state: a phantom/problem devnode is a historical record, not a live
        // endpoint, and opening or 1200-baud-touching it is guaranteed stale
        // (FastLED/fbuild#1147).
        [] => {
            let details = matches
                .iter()
                .map(|port| describe_unhealthy(port))
                .collect::<Vec<_>>()
                .join(", ");
            Err(FbuildError::DeployFailed(format!(
                "RP2040 runtime selector {selector:?} matches {details}, which Windows reports as not usable; fbuild will not open or reset a stale devnode record — reconnect the board (or enter BOOTSEL) and retry"
            )))
        }
        many => Err(FbuildError::DeployFailed(format!(
            "RP2040 runtime selector {selector:?} is ambiguous across: {}",
            many.iter()
                .map(|port| port.name.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ))),
    }
}

/// Select the post-flash runtime CDC endpoint from one fresh catalogue scan.
///
/// Known-unhealthy (phantom / present-problem) records stay visible in the
/// caller's diagnostics but are never eligible here (FastLED/fbuild#1147): a
/// serial or name match against a stale Windows devnode proves history, not a
/// live endpoint. Returning `Ok(None)` keeps the caller polling until its
/// bounded deadline, when the unhealthy records surface in the timeout
/// diagnostics.
pub(super) fn select_cdc_candidate(
    previous_port: Option<&str>,
    requested_serial: Option<&str>,
    before: &BTreeSet<String>,
    ports: &[PicoCdcPort],
) -> Result<Option<PicoCdcPort>> {
    let eligible: Vec<&PicoCdcPort> = ports
        .iter()
        .filter(|port| !port.health.is_known_unhealthy())
        .collect();
    if let Some(serial) = requested_serial {
        let matching: Vec<_> = eligible
            .iter()
            .filter(|port| matches_usb_serial(port, serial))
            .collect();
        return match matching.as_slice() {
            [] => Ok(None),
            [only] => Ok(Some((**only).clone())),
            many => Err(FbuildError::DeployFailed(format!(
                "multiple Raspberry Pi CDC interfaces have USB serial {serial}: {}",
                many.iter()
                    .map(|port| port.name.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ))),
        };
    }
    if let Some(old) = previous_port {
        if let Some(port) = eligible.iter().find(|port| port.name == old) {
            return Ok(Some((*port).clone()));
        }
    }
    let new_ports: Vec<_> = eligible
        .iter()
        .filter(|port| !before.contains(&port.name))
        .collect();
    match new_ports.as_slice() {
        [] => Ok(None),
        [only] => Ok(Some((**only).clone())),
        many => Err(FbuildError::DeployFailed(format!(
            "multiple new Raspberry Pi CDC ports appeared after deploy: {}; pass -p/--port to select one",
            many.iter()
                .map(|port| port.name.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fbuild_serial::ports::PortHealth;

    fn cdc(name: &str, serial_number: Option<&str>) -> PicoCdcPort {
        cdc_with_health(name, serial_number, PortHealth::Unknown)
    }

    fn cdc_with_health(name: &str, serial_number: Option<&str>, health: PortHealth) -> PicoCdcPort {
        PicoCdcPort {
            name: name.to_string(),
            serial_number: serial_number.map(str::to_string),
            vendor_id: 0x2e8a,
            product_id: 0xf00f,
            health,
            instance_id: Some(format!("USB\\VID_2E8A&PID_000A\\{name}")),
            parent_instance_id: None,
        }
    }

    fn selected_name(candidate: Option<PicoCdcPort>) -> Option<String> {
        candidate.map(|port| port.name)
    }

    #[test]
    fn changed_cdc_port_is_returned_instead_of_stale_port() {
        let before = BTreeSet::from(["COM7".to_string()]);
        let after = vec![cdc("COM12", Some("PICO-1"))];
        assert_eq!(
            selected_name(select_cdc_candidate(Some("COM7"), None, &before, &after).unwrap()),
            Some("COM12".to_string())
        );
    }

    #[test]
    fn phantom_name_can_return_as_a_healthy_post_flash_endpoint() {
        let before = preflash_eligible_port_names(&[
            cdc_with_health(
                "COM18",
                Some("PICO-1"),
                PortHealth::Phantom {
                    problem_code: None,
                    status: None,
                },
            ),
            cdc_with_health("COM27", Some("PICO-2"), PortHealth::HealthyPresent),
        ]);

        assert_eq!(before, BTreeSet::from(["COM27".to_string()]));
        assert_eq!(
            selected_name(
                select_cdc_candidate(
                    None,
                    None,
                    &before,
                    &[cdc_with_health(
                        "COM18",
                        Some("PICO-1"),
                        PortHealth::HealthyPresent,
                    )],
                )
                .unwrap()
            ),
            Some("COM18".to_string())
        );
    }

    #[test]
    fn usb_serial_selector_survives_port_renumbering() {
        let before = BTreeSet::from(["COM7".to_string()]);
        let after = vec![cdc("COM12", Some("PICO-1")), cdc("COM13", Some("PICO-2"))];
        assert_eq!(
            selected_name(
                select_cdc_candidate(Some("COM7"), Some("PICO-1"), &before, &after).unwrap()
            ),
            Some("COM12".to_string())
        );
        assert_eq!(
            resolve_requested_runtime_target("SER=PICO-2", &after).unwrap(),
            RequestedRuntimeTarget {
                port: "COM13".to_string(),
                serial_number: Some("PICO-2".to_string()),
                vendor_id: 0x2e8a,
                product_id: 0xf00f,
            }
        );
    }

    #[test]
    fn selected_runtime_target_retains_exact_picotool_identity() {
        let target =
            resolve_requested_runtime_target("SER=PICO-2", &[cdc("COM13", Some("PICO-2"))])
                .unwrap();

        assert_eq!(target.vendor_id, 0x2e8a);
        assert_eq!(target.product_id, 0xf00f);
        assert_eq!(target.serial_number.as_deref(), Some("PICO-2"));
    }

    #[test]
    fn multiple_new_cdc_ports_are_rejected() {
        let error = select_cdc_candidate(
            None,
            None,
            &BTreeSet::new(),
            &[cdc("COM12", None), cdc("COM13", None)],
        )
        .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("multiple new Raspberry Pi CDC ports")
        );
    }

    #[test]
    fn phantom_serial_match_is_never_selected() {
        let phantom = cdc_with_health(
            "COM12",
            Some("5303284720C4641C"),
            PortHealth::Phantom {
                problem_code: None,
                status: None,
            },
        );
        let result = select_cdc_candidate(
            Some("COM12"),
            Some("5303284720C4641C"),
            &BTreeSet::new(),
            &[phantom],
        )
        .unwrap();
        assert_eq!(result, None);
    }

    #[test]
    fn present_problem_previous_port_is_never_reselected() {
        let broken = cdc_with_health(
            "COM12",
            None,
            PortHealth::PresentProblem {
                problem_code: 31,
                status: None,
            },
        );
        let before = BTreeSet::from(["COM12".to_string()]);
        let result = select_cdc_candidate(Some("COM12"), None, &before, &[broken]).unwrap();
        assert_eq!(result, None);
    }

    #[test]
    fn healthy_record_wins_over_phantom_history_with_same_serial() {
        let ports = vec![
            cdc_with_health(
                "COM12",
                Some("5303284720C4641C"),
                PortHealth::Phantom {
                    problem_code: None,
                    status: None,
                },
            ),
            cdc_with_health(
                "COM27",
                Some("5303284720C4641C"),
                PortHealth::HealthyPresent,
            ),
        ];
        let selected = select_cdc_candidate(
            Some("COM12"),
            Some("5303284720C4641C"),
            &BTreeSet::from(["COM12".to_string()]),
            &ports,
        )
        .unwrap()
        .expect("the healthy renumbered endpoint must be selected");
        assert_eq!(selected.name, "COM27");
        assert_eq!(selected.health, PortHealth::HealthyPresent);
    }

    #[test]
    fn unhealthy_new_port_does_not_create_ambiguity() {
        let ports = vec![
            cdc_with_health(
                "COM12",
                None,
                PortHealth::Phantom {
                    problem_code: None,
                    status: None,
                },
            ),
            cdc_with_health("COM27", None, PortHealth::HealthyPresent),
        ];
        assert_eq!(
            selected_name(select_cdc_candidate(None, None, &BTreeSet::new(), &ports).unwrap()),
            Some("COM27".to_string())
        );
    }

    #[test]
    fn explicit_selector_matching_a_phantom_fails_with_health_details() {
        let ports = vec![cdc_with_health(
            "COM12",
            Some("5303284720C4641C"),
            PortHealth::Phantom {
                problem_code: Some(45),
                status: None,
            },
        )];
        for selector in ["COM12", "SER=5303284720C4641C"] {
            let message = resolve_requested_runtime_target(selector, &ports)
                .unwrap_err()
                .to_string();
            assert!(
                message.contains("health phantom"),
                "missing health: {message}"
            );
            assert!(
                message.contains("problem code 45"),
                "missing code: {message}"
            );
            assert!(
                message.contains("USB\\VID_2E8A&PID_000A\\COM12"),
                "missing instance: {message}"
            );
        }
    }

    #[test]
    fn unknown_health_remains_eligible_for_explicit_selection() {
        let ports = vec![cdc("COM5", Some("PICO-9"))];
        assert!(resolve_requested_runtime_target("COM5", &ports).is_ok());
        assert!(resolve_requested_runtime_target("SER=PICO-9", &ports).is_ok());
    }

    #[test]
    fn resolve_requested_runtime_target_prefers_healthy_over_phantom_and_problem() {
        let with_phantom = vec![
            cdc_with_health(
                "COM12",
                Some("5303284720C4641C"),
                PortHealth::Phantom {
                    problem_code: Some(45),
                    status: None,
                },
            ),
            cdc_with_health(
                "COM27",
                Some("5303284720C4641C"),
                PortHealth::HealthyPresent,
            ),
        ];
        let target = resolve_requested_runtime_target("SER=5303284720C4641C", &with_phantom)
            .expect("healthy renumbered endpoint must win over phantom history");
        assert_eq!(target.port, "COM27");
        assert_eq!(target.serial_number.as_deref(), Some("5303284720C4641C"));

        let with_problem = vec![
            cdc_with_health(
                "COM12",
                Some("5303284720C4641C"),
                PortHealth::PresentProblem {
                    problem_code: 31,
                    status: None,
                },
            ),
            cdc_with_health(
                "COM27",
                Some("5303284720C4641C"),
                PortHealth::HealthyPresent,
            ),
        ];
        let target = resolve_requested_runtime_target("SER=5303284720C4641C", &with_problem)
            .expect("healthy endpoint must win over present-problem record");
        assert_eq!(target.port, "COM27");
    }

    #[test]
    fn usb_serial_matching_is_case_insensitive_in_target_and_candidate_selection() {
        let ports = vec![
            cdc_with_health(
                "COM12",
                Some("5303284720C4641C"),
                PortHealth::Phantom {
                    problem_code: None,
                    status: None,
                },
            ),
            cdc_with_health(
                "COM27",
                Some("5303284720C4641C"),
                PortHealth::HealthyPresent,
            ),
        ];
        let target = resolve_requested_runtime_target("ser=5303284720c4641c", &ports)
            .expect("lowercase serial selector must match uppercase USB serial");
        assert_eq!(target.port, "COM27");
        assert_eq!(target.serial_number.as_deref(), Some("5303284720C4641C"));

        let selected = select_cdc_candidate(
            Some("COM12"),
            Some("5303284720c4641c"),
            &BTreeSet::from(["COM12".to_string()]),
            &ports,
        )
        .unwrap()
        .expect("lowercase requested_serial must match uppercase USB serial");
        assert_eq!(selected.name, "COM27");
    }

    #[test]
    fn unhealthy_only_serial_matches_keep_detailed_diagnostic() {
        let single_phantom = vec![cdc_with_health(
            "COM12",
            Some("5303284720C4641C"),
            PortHealth::Phantom {
                problem_code: Some(45),
                status: None,
            },
        )];
        let single_msg = resolve_requested_runtime_target("ser=5303284720c4641c", &single_phantom)
            .unwrap_err()
            .to_string();
        assert!(
            single_msg.contains("health phantom"),
            "missing health: {single_msg}"
        );
        assert!(
            single_msg.contains("problem code 45"),
            "missing code: {single_msg}"
        );

        let only_unhealthy = vec![
            cdc_with_health(
                "COM12",
                Some("5303284720C4641C"),
                PortHealth::Phantom {
                    problem_code: Some(45),
                    status: None,
                },
            ),
            cdc_with_health(
                "COM14",
                Some("5303284720C4641C"),
                PortHealth::PresentProblem {
                    problem_code: 31,
                    status: None,
                },
            ),
        ];
        let multi_msg = resolve_requested_runtime_target("SER=5303284720C4641C", &only_unhealthy)
            .unwrap_err()
            .to_string();
        assert!(
            multi_msg.contains("health phantom") && multi_msg.contains("problem code 31"),
            "expected unhealthy diagnostic details for all matching records: {multi_msg}"
        );
        assert!(
            !multi_msg.contains("is ambiguous across"),
            "unhealthy-only matches must not be reported as ambiguous: {multi_msg}"
        );
    }

    #[test]
    fn multiple_healthy_serial_matches_still_report_ambiguity() {
        let ports = vec![
            cdc_with_health(
                "COM10",
                Some("5303284720C4641C"),
                PortHealth::Phantom {
                    problem_code: None,
                    status: None,
                },
            ),
            cdc_with_health(
                "COM12",
                Some("5303284720C4641C"),
                PortHealth::HealthyPresent,
            ),
            cdc_with_health(
                "COM27",
                Some("5303284720C4641C"),
                PortHealth::HealthyPresent,
            ),
        ];
        let message = resolve_requested_runtime_target("SER=5303284720C4641C", &ports)
            .unwrap_err()
            .to_string();
        assert!(
            message.contains("is ambiguous across: COM12, COM27"),
            "expected healthy ambiguity list without phantom COM10: {message}"
        );
        assert!(
            !message.contains("COM10"),
            "phantom port must not appear in healthy ambiguity error: {message}"
        );
    }
}
