//! Which process a device lease belongs to.
//!
//! The daemon ends a lease when its owner process exits, and `fbuild device
//! lease` itself exits at once. Unless `--owner-pid` names a process, the owner
//! is the nearest ancestor that is neither a shell nor a launcher: the agent,
//! editor, script interpreter or terminal the command was run from. When only
//! shells and launchers lie between this command and the top of the process
//! tree, the outermost of them is the owner.

use crate::daemon_client::{LeaseOwnerClaim, caller_info};
use fbuild_core::platform::process::{ProcessInfo, process_info};

/// Shells run one command and exit, or sit under the terminal that owns them.
const SHELLS: &[&str] = &[
    "sh",
    "ash",
    "bash",
    "busybox",
    "cmd",
    "csh",
    "dash",
    "elvish",
    "fish",
    "ksh",
    "mksh",
    "nu",
    "powershell",
    "pwsh",
    "tcsh",
    "zsh",
];

/// Programs that only start another program and wait for it.
const LAUNCHERS: &[&str] = &[
    "doas", "env", "fbuild", "nice", "nohup", "pipx", "setsid", "soldr", "stdbuf", "sudo", "time",
    "timeout", "uv", "uvx", "xargs",
];

/// Processes that outlive any work, so a lease owned by one would never end.
const ROOTS: &[&str] = &[
    "docker-init",
    "dumb-init",
    "explorer",
    "init",
    "launchd",
    "systemd",
    "tini",
];

fn is_one_of(process: &ProcessInfo, names: &[&str]) -> bool {
    let name = process.name.trim_start_matches('-').to_ascii_lowercase();
    names.contains(&name.as_str())
}

/// Pick the owner from `ancestors`, nearest first.
fn choose_ancestor(ancestors: &[ProcessInfo]) -> Option<&ProcessInfo> {
    /// The kernel's first process, which is pid 1 in a container too.
    const FIRST_PROCESS: u32 = 1;
    let below_root = ancestors
        .iter()
        .position(|process| process.pid == FIRST_PROCESS || is_one_of(process, ROOTS))
        .map_or(ancestors, |root| &ancestors[..root]);
    below_root
        .iter()
        .find(|process| !is_one_of(process, SHELLS) && !is_one_of(process, LAUNCHERS))
        .or(below_root.last())
}

fn ancestors_of_this_process() -> Vec<ProcessInfo> {
    // Bounded in case the host reports a cycle while processes come and go.
    const MAX_DEPTH: usize = 64;
    std::iter::successors(process_info(std::process::id()), |process| {
        process.parent_pid.and_then(process_info)
    })
    .skip(1)
    .take(MAX_DEPTH)
    .collect()
}

/// The owner to send for a lease request.
pub(super) fn resolve(
    owner_pid: Option<u32>,
    label: Option<String>,
) -> fbuild_core::Result<LeaseOwnerClaim> {
    let pid = match owner_pid {
        Some(pid) => pid,
        None => {
            choose_ancestor(&ancestors_of_this_process())
                .ok_or_else(|| {
                    fbuild_core::FbuildError::Other(
                        "no long-lived parent process found to own the lease; pass --owner-pid \
                         <pid> with a process that lives as long as the work on the board"
                            .to_string(),
                    )
                })?
                .pid
        }
    };
    let (_, cwd) = caller_info();
    Ok(LeaseOwnerClaim { pid, cwd, label })
}

/// One line telling the user which process was chosen and what follows.
pub(super) fn explain(claim: &LeaseOwnerClaim, chosen_by_user: bool) -> String {
    let name = process_info(claim.pid).map_or(String::new(), |info| format!(" ({})", info.name));
    let how = if chosen_by_user {
        "from --owner-pid"
    } else {
        "nearest parent that is not a shell or launcher; --owner-pid overrides"
    };
    format!(
        "  owner: pid {}{name}, {how}\n  the lease ends when this process exits",
        claim.pid
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chain(names: &[&str]) -> Vec<ProcessInfo> {
        names
            .iter()
            .enumerate()
            .map(|(index, name)| ProcessInfo {
                pid: 100 + index as u32,
                parent_pid: Some(101 + index as u32),
                name: name.to_string(),
                start_stamp: index.to_string(),
                exited: false,
            })
            .collect()
    }

    fn chosen(names: &[&str]) -> Option<String> {
        choose_ancestor(&chain(names)).map(|process| process.name.clone())
    }

    #[test]
    fn shells_and_launchers_are_skipped() {
        for names in [
            &["bash", "agent", "zsh", "terminal", "systemd"][..],
            &["uv", "bash", "agent"],
            &["cmd", "agent", "explorer"],
            &["-zsh", "agent", "launchd"],
            &["PowerShell", "agent"],
            &["agent", "bash"],
        ] {
            assert_eq!(chosen(names).as_deref(), Some("agent"), "{names:?}");
        }
    }

    #[test]
    fn the_outermost_shell_owns_the_lease_when_there_is_nothing_else() {
        assert_eq!(
            chosen(&["uv", "bash", "fish", "systemd", "systemd"]).as_deref(),
            Some("fish")
        );
        assert_eq!(chosen(&["cmd", "explorer"]).as_deref(), Some("cmd"));
        assert_eq!(chosen(&["sh"]).as_deref(), Some("sh"));
    }

    #[test]
    fn a_process_that_never_exits_is_not_an_owner() {
        assert_eq!(chosen(&["systemd"]), None);
        assert_eq!(chosen(&[]), None);
        let mut container = chain(&["bash", "entrypoint"]);
        container[1].pid = 1;
        assert_eq!(choose_ancestor(&container).unwrap().name, "bash");
    }

    #[test]
    fn this_process_has_a_living_ancestor_that_is_not_itself() {
        let claim = resolve(None, Some("bench".to_string())).unwrap();
        assert_ne!(claim.pid, std::process::id());
        assert!(process_info(claim.pid).is_some());
        assert!(claim.cwd.is_some());
        assert!(explain(&claim, false).contains("--owner-pid"));
        assert_eq!(resolve(Some(42), None).unwrap().pid, 42);
    }
}
