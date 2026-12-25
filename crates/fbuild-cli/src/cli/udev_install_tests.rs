use super::*;

fn desktop() -> HostEnv {
    HostEnv {
        has_display: true,
        stdin_is_tty: true,
        pkexec: Some(NormalizedPath::from("/usr/bin/pkexec")),
        sudo: Some(NormalizedPath::from("/usr/bin/sudo")),
        ..HostEnv::default()
    }
}

#[test]
fn root_runs_directly() {
    let env = HostEnv {
        is_root: true,
        ..desktop()
    };
    assert_eq!(choose_elevation(&env), Some(Elevation::Direct));
}

#[test]
fn desktop_prefers_the_polkit_dialog() {
    assert_eq!(
        choose_elevation(&desktop()),
        Some(Elevation::Pkexec(NormalizedPath::from("/usr/bin/pkexec")))
    );
}

#[test]
fn terminal_without_polkit_uses_sudo() {
    let env = HostEnv {
        pkexec: None,
        has_display: false,
        ..desktop()
    };
    assert_eq!(
        choose_elevation(&env),
        Some(Elevation::Sudo(NormalizedPath::from("/usr/bin/sudo")))
    );
}

#[test]
fn display_without_tty_or_polkit_uses_sudo_askpass() {
    let env = HostEnv {
        pkexec: None,
        stdin_is_tty: false,
        askpass: Some(NormalizedPath::from("/usr/bin/ssh-askpass")),
        ..desktop()
    };
    assert_eq!(
        choose_elevation(&env),
        Some(Elevation::SudoAskpass {
            sudo: NormalizedPath::from("/usr/bin/sudo"),
            askpass: NormalizedPath::from("/usr/bin/ssh-askpass"),
        })
    );
}

#[test]
fn nothing_to_prompt_with_yields_none() {
    let env = HostEnv {
        sudo: Some(NormalizedPath::from("/usr/bin/sudo")),
        ..HostEnv::default()
    };
    assert_eq!(choose_elevation(&env), None);
}

#[test]
fn never_prompts_automatically_in_ci_opt_out_or_headless() {
    assert!(may_prompt_automatically(&desktop()));
    assert!(!may_prompt_automatically(&HostEnv {
        ci: true,
        ..desktop()
    }));
    assert!(!may_prompt_automatically(&HostEnv {
        no_elevate: true,
        ..desktop()
    }));
    assert!(!may_prompt_automatically(&HostEnv {
        has_display: false,
        stdin_is_tty: false,
        ..desktop()
    }));
}

/// Every process started from a desktop session inherits `DISPLAY`, so a
/// display does not mean someone is watching (FastLED/fbuild#2617). The
/// explicit `fbuild port udev --install` may still use it.
#[test]
fn a_display_without_a_terminal_only_serves_the_explicit_install() {
    let env = HostEnv {
        stdin_is_tty: false,
        ..desktop()
    };
    assert!(!may_prompt_automatically(&env));
    assert_eq!(
        choose_elevation(&env),
        Some(Elevation::Pkexec(NormalizedPath::from("/usr/bin/pkexec")))
    );
}

const DIALOG_OWNER_ENV: &str = "FBUILD_TEST_DIALOG_OWNER";

/// Not a check of its own: the process that
/// [`killing_fbuild_closes_the_open_dialog`] starts and kills.
#[test]
fn dialog_owner_role() {
    if std::env::var_os(DIALOG_OWNER_ENV).is_some() {
        confirm(&desktop(), "fake dialog");
    }
}

/// Killing fbuild while the dialog is open must close the dialog
/// (FastLED/fbuild#2617). `kdialog` is a fake that records its pid and waits.
#[test]
fn killing_fbuild_closes_the_open_dialog() {
    use fbuild_core::platform::process as proc;
    if !fbuild_core::platform::host::is_linux() {
        return;
    }
    let dir = tempfile::TempDir::new().unwrap();
    let pid_file = dir.path().join("dialog.pid");
    let fake = dir.path().join("kdialog");
    // A shell writes the script so no write handle to it can leak from this
    // process into a concurrent test's child and make the exec fail ETXTBSY.
    let script = "printf '#!/bin/sh\\necho $$ > \"%s.tmp\"\\nmv \"%s.tmp\" \"%s\"\\nexec sleep 300\\n' \
         \"$2\" \"$2\" \"$2\" > \"$1\" && chmod +x \"$1\"";
    let wrote = fbuild_core::subprocess::run_command_blocking(
        &[
            "sh",
            "-c",
            script,
            "sh",
            fake.to_str().unwrap(),
            pid_file.to_str().unwrap(),
        ],
        None,
        None,
        Some(std::time::Duration::from_secs(30)),
    )
    .unwrap();
    assert!(wrote.success(), "{}", wrote.stderr);

    let mut path = vec![dir.path().to_path_buf()];
    path.extend(std::env::split_paths(&std::env::var_os("PATH").unwrap()));
    let mut command = proc::command(fbuild_core::platform::executable::current_image().unwrap());
    command
        .args(["--exact", "cli::udev_install::tests::dialog_owner_role"])
        .env(DIALOG_OWNER_ENV, "1")
        .env("PATH", std::env::join_paths(path).unwrap());
    let stdio = proc::ContainedStdio {
        stdin: proc::StdioSource::Null,
        stdout: proc::StdioSource::Null,
        stderr: proc::StdioSource::Null,
    };
    let mut owner = proc::spawn_contained(&mut command, stdio).unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    let dialog: u32 = loop {
        if let Ok(pid) = std::fs::read_to_string(&pid_file) {
            break pid.trim().parse().unwrap();
        }
        assert!(
            std::time::Instant::now() < deadline && owner.try_wait().unwrap().is_none(),
            "the dialog never opened"
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
    };
    assert!(proc::pid_is_alive(dialog));

    // Signal the owner alone; `ContainedChild::kill` stops its whole tree.
    proc::terminate_pid(owner.id(), proc::Termination::Force).unwrap();
    owner.wait().unwrap();
    let closed = proc::wait_for_pid_exit(dialog, std::time::Duration::from_secs(10));
    if !closed {
        let _ = proc::terminate_pid(dialog, proc::Termination::Force);
    }
    assert!(closed, "dialog {dialog} outlived the killed fbuild");
}

#[test]
fn nixos_installs_to_run_because_etc_is_a_store_symlink() {
    assert_eq!(rules_dir(&desktop()), ETC_RULES_DIR);
    assert_eq!(
        rules_dir(&HostEnv {
            nixos: true,
            ..desktop()
        }),
        RUN_RULES_DIR
    );
}

/// pkexec's dialog shows the program it runs, so argv[1] must be the named
/// helper and the destination must come right after it (a truncated dialog
/// still shows it). Every argument is a path fbuild generated.
#[test]
fn pkexec_runs_the_named_helper_with_the_destination_first() {
    let argv = elevated_argv(
        &Elevation::Pkexec(NormalizedPath::from("/usr/bin/pkexec")),
        Path::new("/tmp/fbuild-udev-x/fbuild-install-usb-rules"),
        Path::new("/run/udev/rules.d/70-fbuild.rules"),
        Path::new("/tmp/fbuild-udev-x/70-fbuild.rules"),
        Path::new("/run/udev/rules.d/99-fbuild.rules"),
        Path::new("/usr/bin/udevadm"),
    );
    assert_eq!(
        argv,
        [
            "/usr/bin/pkexec",
            "/tmp/fbuild-udev-x/fbuild-install-usb-rules",
            "/run/udev/rules.d/70-fbuild.rules",
            "/tmp/fbuild-udev-x/70-fbuild.rules",
            "/run/udev/rules.d/99-fbuild.rules",
            "/usr/bin/udevadm",
        ]
    );
    assert!(
        !argv.iter().any(|a| a == "-c"),
        "no shell one-liner in the dialog"
    );
}

#[test]
fn sudo_askpass_adds_dash_a() {
    let p = Path::new("/p");
    let argv = elevated_argv(
        &Elevation::SudoAskpass {
            sudo: NormalizedPath::from("/usr/bin/sudo"),
            askpass: NormalizedPath::from("/usr/bin/ssh-askpass"),
        },
        Path::new("/h"),
        p,
        p,
        p,
        p,
    );
    assert_eq!(&argv[..3], ["/usr/bin/sudo", "-A", "/h"]);
}

#[test]
fn helper_script_installs_to_its_first_argument() {
    assert!(HELPER_SCRIPT.starts_with("#!/bin/sh\n"));
    assert!(HELPER_SCRIPT.contains(r#"install -D -m 0644 "$2" "$1""#));
    assert!(HELPER_SCRIPT.contains("set -e"));
}

/// The user must be told what is installed, why, that it is one-time, and
/// how to do it themselves instead of granting fbuild root.
#[test]
fn explanation_says_what_why_once_and_the_manual_command() {
    let dest = Path::new("/etc/udev/rules.d/70-fbuild.rules");
    let text = explanation(dest, false);
    for needle in [
        "USB device rules",
        "without root",
        "one-time",
        "/etc/udev/rules.d/70-fbuild.rules",
        "To do it yourself instead",
        "sudo tee /etc/udev/rules.d/70-fbuild.rules",
        "udevadm control --reload-rules",
    ] {
        assert!(text.contains(needle), "missing {needle:?} in:\n{text}");
    }
    assert!(explanation(dest, true).contains("until reboot"));
}

#[test]
fn rules_current_compares_the_installed_file() {
    let dir = tempfile::TempDir::new().unwrap();
    assert!(!rules_current(dir.path(), "R\n"));
    std::fs::write(dir.path().join(UDEV_RULES_FILENAME), "R\n").unwrap();
    assert!(rules_current(dir.path(), "R\n"));
    assert!(!rules_current(dir.path(), "R2\n"));
}

#[test]
fn nixos_snippet_wraps_only_the_rules() {
    let s = nixos_snippet("# header\nSUBSYSTEM==\"usb\", X\n");
    assert_eq!(
        s,
        "services.udev.packages = [\n  (pkgs.writeTextDir \"lib/udev/rules.d/70-fbuild.rules\" ''\n      SUBSYSTEM==\"usb\", X\n  '')\n];\n"
    );
}
