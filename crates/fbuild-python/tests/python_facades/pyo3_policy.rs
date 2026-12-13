use std::{fs, ops::Range};

use fbuild_core::path::NormalizedPath;

fn repo_root() -> NormalizedPath {
    let manifest_dir = NormalizedPath::from(env!("CARGO_MANIFEST_DIR"));
    NormalizedPath::new(
        manifest_dir
            .as_path()
            .parent()
            .and_then(|path| path.parent())
            .expect("fbuild-python must remain under crates/"),
    )
}

fn yaml_indent(line: &str) -> usize {
    line.len() - line.trim_start().len()
}

fn yaml_mapping_entry(line: &str) -> Option<(&str, &str)> {
    let content = line.trim_start();
    if content.is_empty() || content.starts_with(['#', '-']) {
        return None;
    }
    let (key, value) = content.split_once(':')?;
    Some((key.trim(), value.trim()))
}

fn yaml_scalar(value: &str) -> &str {
    value
        .strip_prefix('"')
        .and_then(|value| value.strip_suffix('"'))
        .unwrap_or(value)
}

fn yaml_significant(line: &str) -> bool {
    let content = line.trim_start();
    !content.is_empty() && !content.starts_with('#')
}

fn yaml_mapping_block_in_scope(
    lines: &[&str],
    mut scope: Range<usize>,
    mut entry_indent: usize,
    path: &[&str],
) -> Option<(Range<usize>, usize)> {
    for key in path {
        let entry = scope.clone().find(|&index| {
            yaml_indent(lines[index]) == entry_indent
                && yaml_mapping_entry(lines[index]) == Some((*key, ""))
        })?;
        let end = ((entry + 1)..scope.end)
            .find(|&index| {
                yaml_significant(lines[index]) && yaml_indent(lines[index]) <= entry_indent
            })
            .unwrap_or(scope.end);
        scope = (entry + 1)..end;
        entry_indent += 2;
    }

    Some((scope, entry_indent))
}

fn yaml_mapping_block(lines: &[&str], path: &[&str]) -> Option<(Range<usize>, usize)> {
    yaml_mapping_block_in_scope(lines, 0..lines.len(), 0, path)
}

fn yaml_mapping_value_in_scope<'a>(
    lines: &[&'a str],
    scope: Range<usize>,
    entry_indent: usize,
    path: &[&str],
) -> Option<&'a str> {
    let (key, parent_path) = path.split_last()?;
    let (scope, entry_indent) =
        yaml_mapping_block_in_scope(lines, scope, entry_indent, parent_path)?;
    scope
        .filter_map(|index| {
            (yaml_indent(lines[index]) == entry_indent)
                .then(|| yaml_mapping_entry(lines[index]))
                .flatten()
        })
        .find_map(|(candidate, value)| (candidate == *key).then(|| yaml_scalar(value)))
}

fn yaml_mapping_value<'a>(lines: &[&'a str], path: &[&str]) -> Option<&'a str> {
    yaml_mapping_value_in_scope(lines, 0..lines.len(), 0, path)
}

fn yaml_step_mapping_value<'a>(
    lines: &[&'a str],
    step_name: &str,
    path: &[&str],
) -> Option<&'a str> {
    let (steps, item_indent) = yaml_mapping_block(lines, &["jobs", "build", "steps"])?;
    let step = steps.clone().find(|&index| {
        if yaml_indent(lines[index]) != item_indent {
            return false;
        }
        let Some(item) = lines[index].trim_start().strip_prefix("- ") else {
            return false;
        };
        yaml_mapping_entry(item)
            .is_some_and(|(key, value)| key == "name" && yaml_scalar(value) == step_name)
    })?;
    let step_end = ((step + 1)..steps.end)
        .find(|&index| yaml_significant(lines[index]) && yaml_indent(lines[index]) <= item_indent)
        .unwrap_or(steps.end);
    yaml_mapping_value_in_scope(lines, (step + 1)..step_end, item_indent + 2, path)
}

#[test]
fn pyo3_029_policy_stays_target_python_independent() {
    // FastLED/fbuild#1025: keep every cross-build branch explicit until
    // fbuild adopts a soldr release with automatic PyO3 policy.
    let root = repo_root();
    let workspace_manifest = fs::read_to_string(root.join("Cargo.toml")).unwrap();
    let crate_manifest = fs::read_to_string(root.join("crates/fbuild-python/Cargo.toml")).unwrap();
    let workflow =
        fs::read_to_string(root.join(".github/workflows/template_native_build.yml")).unwrap();

    assert!(
        workspace_manifest.contains("pyo3 = { version = \"0.29\", features = [\"abi3-py310\"] }")
    );
    assert!(crate_manifest.contains("pyo3-build-config = \"0.29\""));
    assert!(
        crate_manifest.contains(
            "pyo3-async-runtimes = { version = \"0.29\", features = [\"tokio-runtime\"] }"
        )
    );

    for removed in [
        "PYO3_CROSS_LIB_DIR",
        "PYO3_CROSS_PYTHON_VERSION",
        "PYO3_CROSS_PYTHON_IMPLEMENTATION",
        "python3.lib",
        "www.nuget.org",
    ] {
        assert!(
            !workflow.contains(removed),
            "retired target-Python workaround returned: {removed}"
        );
    }

    // Every cross build must suppress the host-interpreter lookup, and the
    // blessed path is the only entry point left. The template collapsed four
    // per-target branches into these two commands.
    for command in [
        "PYO3_NO_PYTHON=1 soldr build --profile \"$CARGO_PROFILE_NAME\" \\",
        "soldr build --profile \"$CARGO_PROFILE_NAME\" --target ${{ inputs.target }} \\",
    ] {
        assert!(
            workflow.contains(command),
            "cross-build lost the blessed soldr entry point: {command}"
        );
    }

    // The retired backends are gone with no exceptions. soldr's catalogue
    // sysroot holds the manylinux glibc floor by itself -- the extension it
    // produces for x86_64-unknown-linux-gnu tops out at GLIBC_2.16, below the
    // 2.17 floor and below what the old zigbuild lane produced. There is no
    // remaining reason for any of these to appear.
    //
    // Never reintroduce zigbuild's `.2.17` target suffix here either: soldr
    // has no such target, warns, silently falls back to the host toolchain
    // and exits 0, yielding a GLIBC_2.39 .so tagged manylinux_2_17.
    // See agents/docs/cross-compilation.md.
    // lint-allow: legacy-cross: this list is what the test forbids
    for retired in ["zigbuild", "ziglang", "cargo-xwin", "cargo xwin"] {
        let hits: Vec<&str> = workflow
            .lines()
            .filter(|line| !line.trim_start().starts_with('#'))
            .filter(|line| line.contains(retired))
            .collect();
        assert!(
            hits.is_empty(),
            "retired cross backend {retired} came back: {hits:?}"
        );
    }

    let release_workflow =
        fs::read_to_string(root.join(".github/workflows/release-auto.yml")).unwrap();
    for target in ["x86_64-pc-windows-msvc", "aarch64-pc-windows-msvc"] {
        assert!(
            release_workflow
                .lines()
                .any(|line| line.trim() == format!("- target: {target}")),
            "release matrix lost required Windows MSVC target: {target}"
        );
    }
}

#[test]
fn python_api_and_fixed_ci_interpreters_use_py310() {
    // FastLED/fbuild#1451: the public extension is abi3-py310.  Lock and run
    // repository-owned Python tooling against that API floor; do not make a
    // newer interpreter an accidental resolver requirement.
    let root = repo_root();
    let manifest = fs::read_to_string(root.join("pyproject.toml")).unwrap();
    let lockfile = fs::read_to_string(root.join("uv.lock")).unwrap();
    let install = fs::read_to_string(root.join("install")).unwrap();
    let setup_action = fs::read_to_string(root.join(".github/actions/setup/action.yml")).unwrap();
    let setup_readme = fs::read_to_string(root.join(".github/actions/setup/README.md")).unwrap();

    for (name, contents) in [
        ("pyproject.toml", manifest.as_str()),
        ("uv.lock", lockfile.as_str()),
        ("install", install.as_str()),
    ] {
        assert!(
            contents.contains("requires-python = \">=3.10\""),
            "{name} must retain Python 3.10 as its supported floor"
        );
    }
    assert!(setup_action.contains("default: \"3.10\""));
    assert!(setup_readme.contains("| `python-version` | `3.10` |"));

    for workflow in [
        ".github/workflows/template_native_build.yml",
        ".github/workflows/audit-ignored-tests.yml",
        ".github/workflows/validate-boards.yml",
    ] {
        let contents = fs::read_to_string(root.join(workflow)).unwrap();
        assert!(
            contents.contains("python-version: \"3.10\""),
            "{workflow} must use the Python 3.10 API baseline"
        );
    }
}

#[test]
fn soldr_is_a_global_tool_not_a_python_dependency() {
    let root = repo_root();
    let manifest = fs::read_to_string(root.join("pyproject.toml")).unwrap();
    let lockfile = fs::read_to_string(root.join("uv.lock")).unwrap();

    // #1685 restored the in-tree backend after removing setuptools packaging.
    assert!(manifest.contains("build-backend = \"build_backend\""));
    assert!(manifest.contains("backend-path = [\"ci\"]"));
    assert!(
        !manifest.lines().any(|line| {
            let line = line.trim();
            !line.starts_with('#') && line.contains("soldr")
        }),
        "pyproject.toml must not install or configure a repo-local soldr"
    );
    assert!(
        !lockfile
            .lines()
            .any(|line| line.trim() == "name = \"soldr\""),
        "uv.lock must not install soldr into the project environment"
    );
}

#[test]
fn native_release_workflow_uses_current_cross_toolchains() {
    let root = repo_root();
    let workflow =
        fs::read_to_string(root.join(".github/workflows/template_native_build.yml")).unwrap();
    let workflow_lines = workflow.lines().collect::<Vec<_>>();

    assert_eq!(
        yaml_step_mapping_value(&workflow_lines, "Setup soldr", &["with", "version"]),
        None,
        "the setup-soldr step must not pin soldr: the input's default installs the \
         latest release, which already carries catalogue-v2 Apple SDK assets (>= 0.9.5) \
         and the pkg-config sysroot fix (>= 0.9.12)"
    );
    assert_eq!(
        yaml_mapping_value(
            &workflow_lines,
            &["jobs", "build", "env", "SOLDR_TOOLCHAIN_ORIGIN"]
        ),
        Some("https://zackees.github.io/soldr-toolchain"),
        "Apple SDK prepare and build steps must share a job-scoped catalogue origin"
    );
    for target in [
        "x86_64_unknown_linux_musl",
        "aarch64_unknown_linux_musl",
        "x86_64_apple_darwin",
        "aarch64_apple_darwin",
    ] {
        let target_cflags = format!("CFLAGS_{target}");
        assert_eq!(
            yaml_mapping_value(
                &workflow_lines,
                &["jobs", "build", "env", target_cflags.as_str()]
            ),
            Some("-Wno-error=date-time"),
            "zig cross builds need a job-scoped mimalloc-pprof diagnostic override: {target_cflags}"
        );
    }
    for job_limit in ["CARGO_BUILD_JOBS", "SOLDR_JOBS"] {
        assert_eq!(
            yaml_mapping_value(&workflow_lines, &["jobs", "build", "env", job_limit]),
            Some("1"),
            "native release lanes need a job-scoped hosted-runner memory limit: {job_limit}"
        );
    }
}

/// FastLED/fbuild#2385: the embedded-CPython facade cases must not arm their
/// own `faulthandler` watchdog. One shared ceiling in `run_snippet`
/// (`WATCHDOG_SECS`) keeps a CPU-throttled runner from killing a *passing*
/// case, and a per-case watchdog drifting back to a tighter budget is exactly
/// the flake this closes.
#[test]
fn facade_cases_share_one_watchdog_instead_of_arming_their_own() {
    let dir = repo_root().join("crates/fbuild-python/tests/python_facades");
    for case in ["cases.rs", "extended.rs"] {
        let source = fs::read_to_string(dir.join(case)).unwrap();
        assert!(
            !source.contains("faulthandler"),
            "{case} must not reference faulthandler: run_snippet arms the shared \
             WATCHDOG_SECS watchdog for every case"
        );
    }
    let helper = fs::read_to_string(dir.join("main.rs")).unwrap();
    assert!(
        helper.contains("const WATCHDOG_SECS: u64 = 60;"),
        "the facade watchdog ceiling must stay at 60 s (FastLED/fbuild#2385)"
    );
    assert!(
        helper.contains("faulthandler.dump_traceback_later({WATCHDOG_SECS}, exit=True)"),
        "run_snippet must arm faulthandler with the shared WATCHDOG_SECS"
    );
}
