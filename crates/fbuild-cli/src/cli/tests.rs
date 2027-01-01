//! Unit tests for CLI argument normalization and `fbuild ci` parsing.

use super::args::{
    BLOAT_SUBCOMMANDS, BloatCmd, Cli, Commands, DaemonAction, IdeAction, rewrite_argv,
};
use super::compile_many::{build_ci_pio_env, normalize_ci_sketch_entry, normalize_ci_sketches};
use clap::{CommandFactory, Parser};

#[test]
fn deploy_admin_and_no_admin_conflict() {
    assert!(Cli::try_parse_from(["fbuild", "deploy", "--admin", "--no-admin"]).is_err());
}

// ---------- `fbuild install` CLI shape (FastLED/fbuild#1433) ----------

#[test]
fn install_parses_repeated_envs_and_flags() {
    let cli = Cli::try_parse_from([
        "fbuild", "install", "proj", "-e", "uno", "-e", "esp32s3", "--check", "--json", "-j", "4",
    ])
    .expect("parse");
    match cli.command {
        Some(Commands::Install {
            project_dir,
            environments,
            all_envs,
            check,
            dry_run,
            json,
            jobs,
        }) => {
            assert_eq!(project_dir.as_deref(), Some("proj"));
            assert_eq!(environments, vec!["uno", "esp32s3"]);
            assert!(check && json && !dry_run && !all_envs);
            assert_eq!(jobs, Some(4));
        }
        _ => panic!("expected Commands::Install"),
    }
}

#[test]
fn install_env_conflicts_with_all_envs() {
    assert!(Cli::try_parse_from(["fbuild", "install", "-e", "uno", "--all-envs"]).is_err());
}

#[test]
fn install_check_conflicts_with_dry_run() {
    assert!(Cli::try_parse_from(["fbuild", "install", "--check", "--dry-run"]).is_err());
}

// ---------- `fbuild ide` / `fbuild ide select` CLI shape ----------

#[test]
fn ide_with_no_args_has_no_project_dir_and_no_action() {
    let cli = Cli::try_parse_from(["fbuild", "ide"]).expect("parse");
    match cli.command {
        Some(Commands::Ide {
            project_dir,
            action,
            no_launch,
            ..
        }) => {
            assert_eq!(project_dir, None);
            assert!(action.is_none());
            assert!(!no_launch);
        }
        _ => panic!("expected Commands::Ide"),
    }
}

#[test]
fn ide_with_project_dir_is_not_mistaken_for_select() {
    let cli = Cli::try_parse_from(["fbuild", "ide", "myproject"]).expect("parse");
    match cli.command {
        Some(Commands::Ide {
            project_dir,
            action,
            ..
        }) => {
            assert_eq!(project_dir, Some("myproject".to_string()));
            assert!(action.is_none());
        }
        _ => panic!("expected Commands::Ide"),
    }
}

#[test]
fn ide_flags_parse() {
    let cli = Cli::try_parse_from([
        "fbuild",
        "ide",
        "myproject",
        "-e",
        "esp32dev",
        "--no-launch",
    ])
    .expect("parse");
    match cli.command {
        Some(Commands::Ide {
            project_dir,
            environment,
            no_launch,
            action,
        }) => {
            assert_eq!(project_dir, Some("myproject".to_string()));
            assert_eq!(environment, Some("esp32dev".to_string()));
            assert!(no_launch);
            assert!(action.is_none());
        }
        _ => panic!("expected Commands::Ide"),
    }
}

// ---------- `fbuild build-progress` CLI shape ----------

#[test]
fn build_progress_parses_with_no_args() {
    let cli = Cli::try_parse_from(["fbuild", "build-progress"]).expect("parse");
    assert!(matches!(cli.command, Some(Commands::BuildProgress)));
}

// ---------- `fbuild boards` CLI shape ----------

#[test]
fn boards_parses_with_no_args() {
    let cli = Cli::try_parse_from(["fbuild", "boards"]).expect("parse");
    assert!(matches!(cli.command, Some(Commands::Boards)));
}

// ---------- `fbuild libraries` CLI shape ----------

#[test]
fn libraries_with_no_args_has_no_project_dir_or_env() {
    let cli = Cli::try_parse_from(["fbuild", "libraries"]).expect("parse");
    match cli.command {
        Some(Commands::Libraries {
            project_dir,
            environment,
        }) => {
            assert_eq!(project_dir, None);
            assert_eq!(environment, None);
        }
        _ => panic!("expected Commands::Libraries"),
    }
}

#[test]
fn libraries_accepts_project_dir_and_environment_flag() {
    let cli =
        Cli::try_parse_from(["fbuild", "libraries", "/tmp/proj", "-e", "uno"]).expect("parse");
    match cli.command {
        Some(Commands::Libraries {
            project_dir,
            environment,
        }) => {
            assert_eq!(project_dir, Some("/tmp/proj".to_string()));
            assert_eq!(environment, Some("uno".to_string()));
        }
        _ => panic!("expected Commands::Libraries"),
    }
}

#[test]
fn ide_select_with_no_project_dir_parses_as_select_action() {
    let cli = Cli::try_parse_from(["fbuild", "ide", "select"]).expect("parse");
    match cli.command {
        Some(Commands::Ide { action, .. }) => {
            assert!(matches!(
                action,
                Some(IdeAction::Select {
                    project_dir: None,
                    environment: None
                })
            ));
        }
        _ => panic!("expected Commands::Ide"),
    }
}

#[test]
fn ide_select_with_project_dir_and_environment_parses() {
    let cli =
        Cli::try_parse_from(["fbuild", "ide", "select", "myproject", "-e", "uno"]).expect("parse");
    match cli.command {
        Some(Commands::Ide { action, .. }) => match action {
            Some(IdeAction::Select {
                project_dir,
                environment,
            }) => {
                assert_eq!(project_dir, Some("myproject".to_string()));
                assert_eq!(environment, Some("uno".to_string()));
            }
            other => panic!("expected IdeAction::Select, got {other:?}"),
        },
        _ => panic!("expected Commands::Ide"),
    }
}

#[test]
fn hidden_usb_recovery_helper_arguments_parse() {
    let cli = Cli::try_parse_from([
        "fbuild",
        "__usb-recovery-helper",
        "--request",
        "request.json",
        "--result",
        "result.json",
    ])
    .expect("parse hidden helper");
    assert!(matches!(
        cli.command,
        Some(Commands::UsbRecoveryHelper { .. })
    ));
}

#[test]
fn normalize_ino_path_strips_to_parent_dir() {
    let entry = "examples/Blink/Blink.ino";
    let got = normalize_ci_sketch_entry(entry);
    assert_eq!(
        got,
        std::path::Path::new("examples/Blink").to_string_lossy()
    );
}

#[test]
fn normalize_ino_path_is_case_insensitive() {
    let entry = "examples/Blink/Blink.INO";
    let got = normalize_ci_sketch_entry(entry);
    assert_eq!(
        got,
        std::path::Path::new("examples/Blink").to_string_lossy()
    );
}

#[test]
fn normalize_passes_through_project_dirs() {
    let entry = "examples/Blink";
    assert_eq!(normalize_ci_sketch_entry(entry), "examples/Blink");
}

#[test]
fn normalize_bare_ino_becomes_dot() {
    let entry = "Blink.ino";
    assert_eq!(normalize_ci_sketch_entry(entry), ".");
}

#[test]
fn normalize_batch_preserves_order() {
    let entries = vec![
        "examples/Blink/Blink.ino".to_string(),
        "examples/Fire2012".to_string(),
    ];
    let got = normalize_ci_sketches(&entries);
    assert_eq!(got.len(), 2);
    assert_eq!(
        got[0],
        std::path::Path::new("examples/Blink").to_string_lossy()
    );
    assert_eq!(got[1], "examples/Fire2012");
}

#[tokio::test]
async fn build_pio_env_joins_libs_with_platform_separator() {
    let libs = vec!["a".to_string(), "b".to_string()];
    let env = build_ci_pio_env(&libs, None).await;
    let expected = if fbuild_core::platform::host::is_windows() {
        "a;b"
    } else {
        "a:b"
    };
    assert_eq!(
        env.get("PLATFORMIO_LIB_EXTRA_DIRS").map(String::as_str),
        Some(expected)
    );
    assert!(!env.contains_key("PLATFORMIO_PROJECT_CONFIG"));
}

#[tokio::test]
async fn build_pio_env_omits_libs_key_when_empty() {
    let env = build_ci_pio_env(&[], None).await;
    assert!(env.is_empty());
}

#[tokio::test]
async fn build_pio_env_falls_back_to_as_given_when_canonicalize_fails() {
    let bogus = "/this/path/does/not/exist/conf.ini";
    let env = build_ci_pio_env(&[], Some(bogus)).await;
    assert_eq!(
        env.get("PLATFORMIO_PROJECT_CONFIG").map(String::as_str),
        Some(bogus)
    );
}

#[test]
fn ci_subcommand_round_trips_through_clap() {
    let argv = [
        "fbuild",
        "ci",
        "--board",
        "uno",
        "--lib",
        "./libs",
        "--lib",
        "./more",
        "-c",
        "custom.ini",
        "examples/Blink/Blink.ino",
    ];
    let cli = Cli::try_parse_from(argv).expect("parse");
    match cli.command {
        Some(Commands::Ci {
            board,
            libs,
            project_conf,
            sketches,
            ..
        }) => {
            assert_eq!(board, "uno");
            assert_eq!(libs, vec!["./libs".to_string(), "./more".to_string()]);
            assert_eq!(project_conf.as_deref(), Some("custom.ini"));
            assert_eq!(sketches, vec!["examples/Blink/Blink.ino".to_string()]);
        }
        _ => panic!("expected Ci subcommand"),
    }
}

#[test]
fn ci_short_board_flag_b_is_accepted() {
    let argv = ["fbuild", "ci", "-b", "uno", "examples/Blink"];
    let cli = Cli::try_parse_from(argv).expect("parse");
    match cli.command {
        Some(Commands::Ci {
            board, sketches, ..
        }) => {
            assert_eq!(board, "uno");
            assert_eq!(sketches, vec!["examples/Blink".to_string()]);
        }
        _ => panic!("expected Ci subcommand"),
    }
}

#[test]
fn ci_requires_at_least_one_sketch() {
    let argv = ["fbuild", "ci", "--board", "uno"];
    assert!(Cli::try_parse_from(argv).is_err());
}

#[test]
fn daemon_running_process_json_flag_is_accepted() {
    let argv = ["fbuild", "daemon", "running-process", "--json"];
    let cli = Cli::try_parse_from(argv).expect("parse");
    match cli.command {
        Some(Commands::Daemon {
            action: DaemonAction::RunningProcess { json },
        }) => assert!(json),
        _ => panic!("expected daemon running-process subcommand"),
    }
}

#[test]
fn daemon_servicedef_alias_uses_running_process_action() {
    let argv = ["fbuild", "daemon", "servicedef"];
    let cli = Cli::try_parse_from(argv).expect("parse");
    match cli.command {
        Some(Commands::Daemon {
            action: DaemonAction::RunningProcess { json },
        }) => assert!(!json),
        _ => panic!("expected daemon servicedef alias"),
    }
}

#[test]
fn ci_quick_and_release_are_mutually_exclusive() {
    let argv = ["fbuild", "ci", "-b", "uno", "--quick", "--release", "."];
    assert!(Cli::try_parse_from(argv).is_err());
}

#[test]
fn compile_many_diag_stage2_flag_is_accepted() {
    let argv = [
        "fbuild",
        "compile-many",
        "--board",
        "uno",
        "--diag-stage2",
        "examples/Blink",
    ];
    let cli = Cli::try_parse_from(argv).expect("parse");
    match cli.command {
        Some(Commands::CompileMany { diag_stage2, .. }) => {
            assert!(diag_stage2);
        }
        _ => panic!("expected CompileMany subcommand"),
    }
}

// `--shrink` / `--no-shrink` parsing (FastLED/fbuild#496, part of #493).
// The flag is plumbed onto the global Cli and every build-adjacent subcommand
// but is otherwise unused in Phase 1a — these tests just exercise clap's
// surface so a future refactor doesn't silently break parsing.

#[test]
fn build_accepts_shrink_safe() {
    let argv = ["fbuild", "build", "--shrink=safe", "tests/platform/uno"];
    let cli = Cli::try_parse_from(argv).expect("parse");
    match cli.command {
        Some(Commands::Build { shrink, .. }) => {
            assert_eq!(
                shrink,
                Some(super::args::CliShrinkMode::Safe),
                "build --shrink=safe should parse to Safe",
            );
        }
        _ => panic!("expected Build subcommand"),
    }
}

#[test]
fn build_bare_shrink_defaults_to_auto() {
    let argv = ["fbuild", "build", "--shrink", "tests/platform/uno"];
    let cli = Cli::try_parse_from(argv).expect("parse");
    match cli.command {
        Some(Commands::Build { shrink, .. }) => {
            assert_eq!(shrink, Some(super::args::CliShrinkMode::Auto));
        }
        _ => panic!("expected Build subcommand"),
    }
}

#[test]
fn build_no_shrink_flag_is_accepted() {
    let argv = ["fbuild", "build", "--no-shrink", "tests/platform/uno"];
    let cli = Cli::try_parse_from(argv).expect("parse");
    match cli.command {
        Some(Commands::Build {
            shrink, no_shrink, ..
        }) => {
            assert_eq!(shrink, None);
            assert!(no_shrink);
        }
        _ => panic!("expected Build subcommand"),
    }
}

#[test]
fn build_clean_all_is_accepted() {
    let argv = ["fbuild", "build", "--clean-all", "tests/platform/uno"];
    let cli = Cli::try_parse_from(argv).expect("parse");
    match cli.command {
        Some(Commands::Build { clean_all, .. }) => assert!(clean_all),
        _ => panic!("expected Build subcommand"),
    }
}

#[test]
fn deploy_clean_all_is_accepted() {
    let argv = ["fbuild", "deploy", "--clean-all", "tests/platform/uno"];
    let cli = Cli::try_parse_from(argv).expect("parse");
    match cli.command {
        Some(Commands::Deploy { clean_all, .. }) => assert!(clean_all),
        _ => panic!("expected Deploy subcommand"),
    }
}

#[test]
fn clean_scope_and_profile_are_accepted() {
    let argv = ["fbuild", "clean", "all", "tests/platform/uno", "--quick"];
    let cli = Cli::try_parse_from(argv).expect("parse");
    match cli.command {
        Some(Commands::Clean {
            scope,
            project_dir,
            quick,
            release,
            ..
        }) => {
            assert_eq!(scope, super::args::CleanScope::All);
            assert_eq!(project_dir.as_deref(), Some("tests/platform/uno"));
            assert!(quick);
            assert!(!release);
        }
        _ => panic!("expected Clean subcommand"),
    }
}

#[test]
fn clean_cache_scope_is_accepted() {
    let argv = [
        "fbuild",
        "clean",
        "cache",
        "tests/platform/uno",
        "--release",
    ];
    let cli = Cli::try_parse_from(argv).expect("parse");
    match cli.command {
        Some(Commands::Clean {
            scope,
            project_dir,
            quick,
            release,
            ..
        }) => {
            assert_eq!(scope, super::args::CleanScope::Cache);
            assert_eq!(project_dir.as_deref(), Some("tests/platform/uno"));
            assert!(!quick);
            assert!(release);
        }
        _ => panic!("expected Clean subcommand"),
    }
}

#[test]
fn clean_quick_and_release_conflict() {
    let argv = ["fbuild", "clean", "sketch", "--quick", "--release"];
    assert!(Cli::try_parse_from(argv).is_err());
}

#[test]
fn shrink_and_no_shrink_together_is_rejected() {
    // clap's `conflicts_with` should turn this into a parse error.
    let argv = [
        "fbuild",
        "build",
        "--shrink=safe",
        "--no-shrink",
        "tests/platform/uno",
    ];
    assert!(
        Cli::try_parse_from(argv).is_err(),
        "--shrink and --no-shrink must conflict",
    );
}

#[test]
fn build_accepts_all_shrink_modes() {
    for mode in ["auto", "off", "safe", "aggressive", "printf"] {
        let arg = format!("--shrink={mode}");
        let argv = ["fbuild", "build", &arg, "tests/platform/uno"];
        let cli = Cli::try_parse_from(argv)
            .unwrap_or_else(|e| panic!("--shrink={mode} should parse but got: {e}"));
        assert!(matches!(cli.command, Some(Commands::Build { .. })));
    }
}

#[test]
fn global_shrink_flag_is_accepted() {
    let argv = ["fbuild", "--shrink=safe", "build", "tests/platform/uno"];
    let cli = Cli::try_parse_from(argv).expect("parse");
    assert_eq!(cli.shrink, Some(super::args::CliShrinkMode::Safe));
}

// ---------- prebuilt artifact switches (FastLED/fbuild#1882, decision 8b) ----------

#[test]
fn build_accepts_the_hidden_core_opt_in() {
    let cli = Cli::try_parse_from(["fbuild", "build", "--prebuilt-core", "tests/platform/uno"])
        .expect("--prebuilt-core must parse");
    assert!(cli.prebuilt_core);
    assert!(!cli.no_prebuilt_libs);
    assert!(matches!(cli.command, Some(Commands::Build { .. })));
}

#[test]
fn no_prebuilt_libs_is_global_and_parses_before_the_subcommand() {
    let cli = Cli::try_parse_from([
        "fbuild",
        "--no-prebuilt-libs",
        "build",
        "tests/platform/uno",
    ])
    .expect("--no-prebuilt-libs must parse");
    assert!(cli.no_prebuilt_libs);
    assert!(!cli.prebuilt_core);
}

#[test]
fn the_opt_out_and_the_core_opt_in_conflict() {
    let argv = [
        "fbuild",
        "build",
        "--prebuilt-core",
        "--no-prebuilt-libs",
        "tests/platform/uno",
    ];
    assert!(
        Cli::try_parse_from(argv).is_err(),
        "--prebuilt-core and --no-prebuilt-libs must conflict",
    );
}

#[test]
fn the_rejected_spellings_do_not_parse() {
    for spelling in ["--prebuilt", "--no-prebuilt", "--prebuilt-libs-core"] {
        let argv = ["fbuild", "build", spelling, "tests/platform/uno"];
        assert!(
            Cli::try_parse_from(argv).is_err(),
            "{spelling} must not parse (decision 8b)",
        );
    }
}

#[test]
fn help_hides_the_research_opt_in_but_documents_the_opt_out() {
    let mut command = Cli::command();
    let mut buffer: Vec<u8> = Vec::new();
    command
        .write_long_help(&mut buffer)
        .expect("write long help");
    let help = String::from_utf8(buffer).expect("help is utf-8");
    assert!(
        help.contains("--no-prebuilt-libs"),
        "--no-prebuilt-libs is the public switch and must be documented",
    );
    assert!(
        !help.contains("prebuilt-core"),
        "--prebuilt-core is a research opt-in and must stay hidden",
    );
    assert!(
        !help.contains("--prebuilt ") && !help.contains("--no-prebuilt "),
        "the rejected spellings must not appear in --help; got:\n{help}",
    );
}

// ---------- `fbuild fqbn --archive` / `--link` CLI shape (FastLED/fbuild#1298) ----------

#[test]
fn fqbn_compile_still_accepts_run_and_one_object() {
    let cli = Cli::try_parse_from([
        "fbuild",
        "fqbn",
        "arduino:avr:uno",
        "--compile",
        "./Blink.cpp",
        "--object",
        "./build/Blink.cpp.o",
        "--run",
    ])
    .expect("--compile --run must parse: it is the pre-4c surface");
    match cli.command {
        Some(Commands::Fqbn {
            compile,
            object,
            run,
            archive,
            link,
            ..
        }) => {
            assert_eq!(compile.as_deref(), Some("./Blink.cpp"));
            assert_eq!(object, vec!["./build/Blink.cpp.o"]);
            assert!(run && archive.is_none() && link.is_none());
        }
        _ => panic!("expected Commands::Fqbn"),
    }
}

#[test]
fn fqbn_archive_takes_many_objects() {
    let cli = Cli::try_parse_from([
        "fbuild",
        "fqbn",
        "arduino:avr:uno",
        "--archive",
        "./build/core.a",
        "--object",
        "./build/wiring.c.o",
        "--object",
        "./build/Blink.cpp.o",
        "--prop",
        "runtime.ide.version=10607",
        "--run",
    ])
    .expect("parse");
    match cli.command {
        Some(Commands::Fqbn {
            archive,
            link,
            object,
            run,
            prop,
            ..
        }) => {
            assert_eq!(archive.as_deref(), Some("./build/core.a"));
            assert!(link.is_none());
            assert_eq!(object.len(), 2);
            assert!(run);
            assert_eq!(prop, vec!["runtime.ide.version=10607"]);
        }
        _ => panic!("expected Commands::Fqbn"),
    }
}

#[test]
fn fqbn_link_names_its_core_archive() {
    let cli = Cli::try_parse_from([
        "fbuild",
        "fqbn",
        "arduino:avr:uno",
        "--link",
        "./build/Blink.elf",
        "--object",
        "./build/Blink.cpp.o",
        "--core-archive",
        "./build/core.a",
        "--run",
    ])
    .expect("parse");
    match cli.command {
        Some(Commands::Fqbn {
            archive,
            link,
            core_archive,
            run,
            ..
        }) => {
            assert!(archive.is_none());
            assert_eq!(link.as_deref(), Some("./build/Blink.elf"));
            assert_eq!(core_archive.as_deref(), Some("./build/core.a"));
            assert!(run);
        }
        _ => panic!("expected Commands::Fqbn"),
    }
}

#[test]
fn fqbn_core_archive_needs_a_link_step() {
    assert!(
        Cli::try_parse_from([
            "fbuild",
            "fqbn",
            "arduino:avr:uno",
            "--core-archive",
            "./build/core.a",
            "--object",
            "./build/Blink.cpp.o",
        ])
        .is_err(),
        "a core archive is only meaningful as a link input"
    );
}

#[test]
fn fqbn_archive_conflicts_with_compile() {
    assert!(
        Cli::try_parse_from([
            "fbuild",
            "fqbn",
            "arduino:avr:uno",
            "--compile",
            "./Blink.cpp",
            "--archive",
            "./build/core.a",
            "--object",
            "./build/Blink.cpp.o",
        ])
        .is_err(),
        "one invocation is one compile step or one archive/link step"
    );
}

#[test]
fn ota_deploy_accepts_url_and_excludes_serial() {
    let args = [
        "fbuild",
        "deploy",
        "-e",
        "esp32c6",
        "--ota",
        "http://lights.local",
        "--ota-password-stdin",
    ];
    Cli::try_parse_from(args).expect("OTA without a serial device");
    for option in ["--monitor", "--qemu", "--port=COM5", "--platformio"] {
        assert!(Cli::try_parse_from(args.into_iter().chain([option])).is_err());
    }
    assert!(Cli::try_parse_from(["fbuild", "deploy", "--ota-user", "admin"]).is_err());
}

// ---------- `fbuild bloat` report shorthand (FastLED/fbuild#2654) ----------

#[test]
fn bloat_with_an_input_parses_as_the_report_shorthand() {
    let cli = Cli::try_parse_from(["fbuild", "bloat", "."]).expect("parse");
    match cli.command {
        Some(Commands::Bloat { input, cmd, .. }) => {
            assert_eq!(input.as_deref(), Some("."));
            assert!(
                cmd.is_none(),
                "no nested subcommand => the report shorthand"
            );
        }
        _ => panic!("expected Commands::Bloat"),
    }
}

#[test]
fn bloat_nested_subcommands_keep_their_own_input_positional() {
    let cli =
        Cli::try_parse_from(["fbuild", "bloat", "graph", "fw.elf", "-s", "main"]).expect("parse");
    match cli.command {
        Some(Commands::Bloat { input, cmd, .. }) => {
            assert!(input.is_none());
            match cmd {
                Some(BloatCmd::Graph {
                    input,
                    symbol,
                    output,
                    ..
                }) => {
                    assert_eq!(input, "fw.elf");
                    assert_eq!(symbol, "main");
                    assert!(output.is_none());
                }
                _ => panic!("expected BloatCmd::Graph"),
            }
        }
        _ => panic!("expected Commands::Bloat"),
    }
}

#[test]
fn bloat_retained_parses_its_own_flags() {
    // FastLED/fbuild#2676: `fbuild bloat retained` takes its own input
    // positional so `fbuild bloat <dir>` stays the report shorthand.
    let cli = Cli::try_parse_from([
        "fbuild", "bloat", "retained", "fw.elf", "--top", "5", "--json",
    ])
    .expect("parse");
    match cli.command {
        Some(Commands::Bloat { input, cmd, .. }) => {
            assert!(input.is_none(), "the nested subcommand owns its positional");
            match cmd {
                Some(BloatCmd::Retained {
                    input, top, json, ..
                }) => {
                    assert_eq!(input, "fw.elf");
                    assert_eq!(top, 5);
                    assert!(json);
                }
                _ => panic!("expected BloatCmd::Retained"),
            }
        }
        _ => panic!("expected Commands::Bloat"),
    }
}

#[test]
fn symbols_parses_the_image_budget_flags() {
    // FastLED/fbuild#2661: the CI size gate is two optional budgets on the
    // report command, and the shorthand `fbuild bloat <input>` carries none.
    let cli = Cli::try_parse_from([
        "fbuild",
        "symbols",
        "proj",
        "--max-image-flash",
        "1048576",
        "--max-image-ram",
        "262144",
    ])
    .expect("parse");
    match cli.command {
        Some(Commands::Symbols {
            max_image_flash,
            max_image_ram,
            ..
        }) => {
            assert_eq!(max_image_flash, Some(1_048_576));
            assert_eq!(max_image_ram, Some(262_144));
        }
        _ => panic!("expected Commands::Symbols"),
    }

    let shorthand = Cli::try_parse_from(["fbuild", "bloat", "."]).expect("parse");
    match shorthand.command {
        Some(Commands::Bloat { input, .. }) => assert_eq!(input.as_deref(), Some(".")),
        _ => panic!("expected Commands::Bloat"),
    }
}

#[test]
fn symbols_with_an_input_still_parses() {
    let cli =
        Cli::try_parse_from(["fbuild", "symbols", "proj", "--json", "out.json"]).expect("parse");
    match cli.command {
        Some(Commands::Symbols { input, json, .. }) => {
            assert_eq!(input, "proj");
            assert_eq!(json.as_deref(), Some("out.json"));
        }
        _ => panic!("expected Commands::Symbols"),
    }
}

#[test]
fn symbols_without_an_input_reports_on_the_current_directory() {
    // FastLED/fbuild#2660: a missing `<input>` must not be a clap usage error.
    // `fbuild symbols` is the command a human and a CI gate both run from the
    // project root, and `fbuild build` already works with no argument, so the
    // positional defaults to `.` instead of failing.
    let cli = Cli::try_parse_from(["fbuild", "symbols"]).expect("parse");
    match cli.command {
        Some(Commands::Symbols {
            input, output_dir, ..
        }) => {
            assert_eq!(input, ".");
            assert!(output_dir.is_none());
        }
        _ => panic!("expected Commands::Symbols"),
    }

    // A flag where the positional used to be required still parses: the
    // default must not swallow the next token.
    let with_flag = Cli::try_parse_from(["fbuild", "symbols", "--no-graph"]).expect("parse");
    match with_flag.command {
        Some(Commands::Symbols {
            input, no_graph, ..
        }) => {
            assert_eq!(input, ".");
            assert!(no_graph);
        }
        _ => panic!("expected Commands::Symbols"),
    }

    // An explicit input keeps winning, and so does the `fbuild <dir> symbols`
    // rewrite, so the default is only a fallback.
    let explicit = Cli::try_parse_from(["fbuild", "symbols", "other/proj"]).expect("parse");
    match explicit.command {
        Some(Commands::Symbols { input, .. }) => assert_eq!(input, "other/proj"),
        _ => panic!("expected Commands::Symbols"),
    }
}

#[test]
fn rewrite_argv_swaps_a_leading_dir_before_the_report_shorthand() {
    let rewritten = rewrite_argv(vec!["fbuild".into(), ".".into(), "bloat".into()]);
    assert_eq!(rewritten, vec!["fbuild", "bloat", "."]);
}

#[test]
fn rewrite_argv_puts_the_dir_after_a_nested_action() {
    // `fbuild . bloat lookup -s main` must reach `lookup`'s own positional
    // instead of inserting the dir where the action name belongs (#2654).
    let rewritten = rewrite_argv(vec![
        "fbuild".into(),
        ".".into(),
        "bloat".into(),
        "lookup".into(),
        "-s".into(),
        "main".into(),
    ]);
    assert_eq!(
        rewritten,
        vec!["fbuild", "bloat", "lookup", ".", "-s", "main"]
    );
}

#[test]
fn rewrite_argv_leaves_a_plain_command_alone() {
    let args = vec!["fbuild".into(), "build".into(), "proj".into()];
    assert_eq!(rewrite_argv(args.clone()), args);
}

// ---------- `fbuild bloat diff` (FastLED/fbuild#2654, #440) ----------

#[test]
fn bloat_diff_takes_two_report_positionals() {
    let cli = Cli::try_parse_from([
        "fbuild",
        "bloat",
        "diff",
        "before.json",
        "after.json",
        "--json",
        "delta.json",
        "--top",
        "5",
    ])
    .expect("parse");
    match cli.command {
        Some(Commands::Bloat {
            cmd:
                Some(BloatCmd::Diff {
                    a,
                    b,
                    top,
                    json,
                    environment,
                    nm,
                    cppfilt,
                    build_info,
                }),
            ..
        }) => {
            assert_eq!(a, "before.json");
            assert_eq!(b, "after.json");
            assert_eq!(top, 5);
            assert_eq!(json.as_deref(), Some("delta.json"));
            assert!(environment.is_none() && nm.is_none() && cppfilt.is_none());
            assert!(build_info.is_none());
        }
        _ => panic!("expected Commands::Bloat with BloatCmd::Diff"),
    }
}

#[test]
fn the_bloat_shorthand_error_names_diff_and_retained() {
    assert!(BLOAT_SUBCOMMANDS.contains(&"diff"));
    assert!(BLOAT_SUBCOMMANDS.contains(&"retained"));
}
