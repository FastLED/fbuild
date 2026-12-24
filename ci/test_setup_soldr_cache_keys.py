"""Every setup-soldr call that can save a cache must own its cache key.

setup-soldr derives its build/target cache keys from toolchain + lockfile +
`cache-key-suffix`. Two jobs on the same runner OS with the same (or no)
suffix therefore share one immutable GitHub cache entry, and whichever job
finishes first on main owns it. On fbuild the embedded-CPython facade job
(166MB, fbuild-python only) beat the workspace Check job's 479MB save, so
every PR restored the wrong cache at a 28-32% hit rate.
"""

from __future__ import annotations

import re
import unittest
from collections import defaultdict
from pathlib import Path

import tomllib
import yaml

WORKFLOWS = Path(__file__).resolve().parent.parent / ".github" / "workflows"
# The one composite every workflow calls instead of the marketplace action
# (FastLED/fbuild#2412). It owns the fleet cache tier and the pinned revision.
SETUP_WRAPPER = "./.github/actions/setup-soldr"
WRAPPER_ACTION = WORKFLOWS.parent / "actions" / "setup-soldr" / "action.yml"


def wrapper_action():
    """(inputs, steps) of the setup-soldr wrapper composite."""
    doc = yaml.safe_load(WRAPPER_ACTION.read_text(encoding="utf-8")) or {}
    return (doc.get("inputs") or {}), (doc.get("runs") or {}).get("steps") or []


def wrapper_defaults():
    """input name -> default the wrapper forwards when a step omits it."""
    inputs, _ = wrapper_action()
    return {name: spec.get("default") for name, spec in inputs.items()}


def is_setup_soldr_step(step):
    """True for a marketplace call and for the wrapper that fronts it."""
    uses = str(step.get("uses", "")).strip()
    return "/setup-soldr@" in uses or uses == SETUP_WRAPPER


def effective_with(step):
    """The `with:` setup-soldr actually receives: wrapper defaults + the site."""
    merged = (
        wrapper_defaults() if str(step.get("uses", "")).strip() == SETUP_WRAPPER else {}
    )
    merged.update(step.get("with") or {})
    return merged


# Suffixes deliberately shared because every owner compiles the identical
# thing, so whichever saves first saves the same content.
SHARED_BY_DESIGN = {
    # `soldr cargo build -p fbuild-cli -p fbuild-daemon` (debug): the shared
    # fbuild_bin job and template_build.yml's standalone fallback.
    "fbuild-rust-debug",
    # acceptance-205.yml: every esp32 include-farm parity cell builds the same
    # `esp32_include_farm_parity` test binary and differs only in test_fn
    # (FastLED/fbuild#1623).
    "acceptance-205-esp32_include_farm_parity",
}


def matrix_cells(job):
    """Every concrete matrix combination of `job` (one empty cell if none)."""
    matrix = (job.get("strategy") or {}).get("matrix")
    if not isinstance(matrix, dict):
        return [{}]
    axes = {
        k: v
        for k, v in matrix.items()
        if k not in ("include", "exclude") and isinstance(v, list)
    }
    cells = [{}]
    for key, values in axes.items():
        cells = [{**cell, key: value} for cell in cells for value in values]
    includes = matrix.get("include") or []
    if includes and not axes:
        cells = [dict(entry) for entry in includes]
    elif includes:
        cells += [dict(entry) for entry in includes]
    return cells


def substitute(value, cell):
    text = str(value)
    for key, cell_value in cell.items():
        for spelling in (f"${{{{ matrix.{key} }}}}", f"${{{{matrix.{key}}}}}"):
            text = text.replace(spelling, str(cell_value))
    return text


def saves(with_):
    # yaml.safe_load turns `save-cache: false` into the boolean False.
    value = with_.get("save-cache", "auto")
    return value is not False and str(value).strip().lower() != "false"


def setup_soldr_calls():
    """(workflow, job, runner, suffix) per saving step and matrix cell."""
    for path in sorted(WORKFLOWS.glob("*.yml")):
        doc = yaml.safe_load(path.read_text(encoding="utf-8")) or {}
        for job_id, job in (doc.get("jobs") or {}).items():
            for step in job.get("steps") or []:
                if not is_setup_soldr_step(step):
                    continue
                with_ = effective_with(step)
                if not saves(with_):
                    continue
                suffix = with_.get("cache-key-suffix")
                for cell in matrix_cells(job):
                    yield (
                        path.name,
                        job_id,
                        substitute(job.get("runs-on"), cell),
                        substitute(suffix, cell) if suffix else None,
                    )


class SetupSoldrCacheKeyTests(unittest.TestCase):
    def test_saving_calls_have_a_suffix(self):
        missing = [
            f"{wf}:{job}" for wf, job, _, suffix in setup_soldr_calls() if not suffix
        ]
        self.assertEqual(
            [], missing, "setup-soldr steps that save caches need a cache-key-suffix"
        )

    def test_suffixes_are_unique_per_runner(self):
        owners = defaultdict(list)
        for wf, job, runner, suffix in setup_soldr_calls():
            if suffix and suffix not in SHARED_BY_DESIGN:
                owners[(runner, suffix)].append(f"{wf}:{job}")
        shared = {key: jobs for key, jobs in owners.items() if len(jobs) > 1}
        self.assertEqual(
            {}, shared, "jobs sharing a setup-soldr cache key race to own it"
        )

    def test_matrix_cells_expand_include_entries(self):
        job = {"strategy": {"matrix": {"include": [{"bench": "a"}, {"bench": "b"}]}}}
        self.assertEqual(
            ["x-a", "x-b"],
            [substitute("x-${{ matrix.bench }}", cell) for cell in matrix_cells(job)],
        )

    def test_boolean_false_save_cache_is_restore_only(self):
        self.assertFalse(saves({"save-cache": False}))
        self.assertFalse(saves({"save-cache": "false"}))
        self.assertTrue(saves({}))


S3_BUCKET = "forge-ci-cache"
S3_ENDPOINT = "sfo3.digitaloceanspaces.com"
S3_ENV_KEYS = ("SOLDR_S3_CACHE_ACCESS_KEY", "SOLDR_S3_CACHE_SECRET_KEY")

# setup-soldr call sites that deliberately keep only the runner-local Actions
# cache. Empty today: the DO Spaces tier is a single 50 GiB bucket shared by
# every hosted run, and a job that does not export the credentials falls back
# to actions/cache on its own, so "this lane has no secret" is not a reason to
# exempt it (see FastLED/fbuild#2412: 9 workflows/5.39 GiB sat inside GHA's
# 10 GiB cap while the bucket had room).
REMOTE_TIER_EXEMPT: dict[str, str] = {}


def workflow_docs():
    """(path, parsed document) for every workflow file."""
    return [
        (path, yaml.safe_load(path.read_text(encoding="utf-8")) or {})
        for path in sorted(WORKFLOWS.glob("*.yml"))
    ]


def setup_soldr_sites():
    """(workflow, job id, document, job, step) per setup-soldr call site."""
    for path, doc in workflow_docs():
        for job_id, job in (doc.get("jobs") or {}).items():
            for step in job.get("steps") or []:
                if not is_setup_soldr_step(step):
                    continue
                yield path.name, job_id, doc, job, step


def declared_env(doc, job, step):
    """Merge workflow -> job -> step `env:` the way Actions resolves it."""
    merged: dict[str, object] = {}
    for scope in (doc.get("env") or {}, job.get("env") or {}, step.get("env") or {}):
        merged.update(scope)
    return merged


class SetupSoldrRemoteTierTests(unittest.TestCase):
    """Every setup-soldr call site uses the shared DO Spaces cache tier.

    RED-proven before the migration: 9 workflows (dylint, template_native_build,
    acceptance-205, bench-205 x2, benchmark-build-comparison,
    artifact-serving-bench, esp32s3-size-parity, qemu-linux-runtime,
    check-macos) called setup-soldr with no `s3-bucket`, so every hosted run
    stored its Rust cache inside GitHub Actions' 10 GiB cap instead of the
    50 GiB bucket (FastLED/fbuild#2408/#2412).
    """

    def test_every_call_site_uses_the_shared_spaces_bucket(self):
        offenders = []
        for wf, job_id, doc, job, step in setup_soldr_sites():
            if f"{wf}:{job_id}" in REMOTE_TIER_EXEMPT:
                continue
            with_ = effective_with(step)
            bucket = str(with_.get("s3-bucket", "")).strip()
            endpoint = str(with_.get("s3-endpoint", "")).strip()
            if bucket != S3_BUCKET or endpoint != S3_ENDPOINT:
                offenders.append(
                    f"{wf}:{job_id} (s3-bucket={bucket!r}, s3-endpoint={endpoint!r})"
                )
        self.assertEqual(
            [],
            offenders,
            "setup-soldr call sites must use the shared 50 GiB Spaces bucket",
        )

    def test_bucket_call_sites_export_the_credentials(self):
        """`s3-bucket` alone is inert: setup-soldr stays off without the keys."""
        offenders = []
        for wf, job_id, doc, job, step in setup_soldr_sites():
            with_ = effective_with(step)
            if str(with_.get("s3-bucket", "")).strip() != S3_BUCKET:
                continue
            env = declared_env(doc, job, step)
            missing = [key for key in S3_ENV_KEYS if not str(env.get(key, "")).strip()]
            if missing:
                offenders.append(f"{wf}:{job_id} (missing {', '.join(missing)})")
        self.assertEqual(
            [],
            offenders,
            "an s3-bucket call site needs the SOLDR_S3_CACHE_* secrets in its env",
        )

    def test_deprecated_target_cache_input_is_gone(self):
        """`target-cache` is DEPRECATED AND INERT in setup-soldr v0."""
        offenders = [
            f"{wf}:{job_id}"
            for wf, job_id, _, _, step in setup_soldr_sites()
            if "target-cache" in effective_with(step)
        ]
        self.assertEqual(
            [],
            offenders,
            "setup-soldr removed its target cache; `target-cache` sets nothing",
        )


JOB_STATUS_INPUT = "job-status"
# Actions accepts the expression with or without its inner space; both mean
# the same thing, and a test must not fail on a formatting preference.
JOB_STATUS_EXPRESSIONS = {"${{ job.status }}", "${{job.status}}"}


def states_job_status(with_):
    """True when the call site publishes the job's final status to setup-soldr."""
    return str(with_.get(JOB_STATUS_INPUT, "")).strip() in JOB_STATUS_EXPRESSIONS


def saving_sites():
    """(workflow, job, document, job, step) for every step that may save."""
    return [site for site in setup_soldr_sites() if saves(effective_with(site[4]))]


class SetupSoldrJobStatusTests(unittest.TestCase):
    """A call site that can save must publish the job's final status.

    setup-soldr decides at its POST step whether to publish build outputs, and
    the post step re-evaluates the calling step's ``with:`` inputs. An
    action-level default cannot read the ``job`` context, so the workflow
    itself has to pass ``job-status: ${{ job.status }}``. Without it every job
    that reaches the post step saves -- including a job that just FAILED or was
    CANCELLED, whose half-built entry the next green run then restores
    (FastLED/fbuild#2412).

    RED-proven before the migration: 18 of the 21 saving call sites omitted it.
    """

    def test_every_saving_call_site_states_the_job_status(self):
        offenders = [
            f"{wf}:{job_id}"
            for wf, job_id, _, _, step in saving_sites()
            if not states_job_status(effective_with(step))
        ]
        self.assertEqual(
            [],
            offenders,
            "a setup-soldr step that can save must pass "
            "`job-status: ${{ job.status }}`",
        )

    def test_declared_job_status_is_the_job_expression(self):
        """A literal (`always()`, `success`) would publish a failed job too."""
        offenders = []
        for wf, job_id, _, _, step in setup_soldr_sites():
            with_ = step.get("with") or {}
            if JOB_STATUS_INPUT in with_ and not states_job_status(with_):
                offenders.append(f"{wf}:{job_id} ({with_[JOB_STATUS_INPUT]!r})")
        self.assertEqual(
            [],
            offenders,
            "job-status must read the workflow's own `job.status` context",
        )

    def test_the_predicate_reads_the_expression_not_the_presence(self):
        self.assertTrue(states_job_status({"job-status": "${{ job.status }}"}))
        self.assertTrue(states_job_status({"job-status": "${{job.status}}"}))
        self.assertFalse(states_job_status({"job-status": "always()"}))
        self.assertFalse(states_job_status({"job-status": "failure"}))
        self.assertFalse(states_job_status({}))


ZCCACHE_DURABILITY_INPUT = "ZCCACHE_DURABILITY"
# GitHub-hosted runner labels are literal: a `${{ }}` expression means the job
# may be routed to a persistent (Dell / leased) node instead.
HOSTED_LABEL_PREFIXES = ("ubuntu-", "windows-", "macos-")


def is_hosted_label(runs_on):
    """True when the job is pinned to a concrete GitHub-hosted runner label."""
    label = str(runs_on).strip()
    return "${{" not in label and label.startswith(HOSTED_LABEL_PREFIXES)


class SetupSoldrDisposableCacheTests(unittest.TestCase):
    """A GitHub-hosted runner's cache is disposable; a persistent node's is not.

    zccache's `ZCCACHE_DURABILITY=none` keeps every checkpoint write (files are
    still rewritten and atomically renamed into place) and drops only the fsync
    fence, for "hosts whose cache is disposable, such as CI runners"
    (forge-ci/zccache durability.rs). Unset/`checkpoint` keep the barriers, so a
    persistent node's cache survives a crash; any other value warns and keeps
    them, which is why the declared value is asserted, not its presence.
    """

    def test_hosted_setup_soldr_jobs_skip_checkpoint_fsync(self):
        offenders = []
        for wf, job_id, _, job, _ in setup_soldr_sites():
            if not is_hosted_label(job.get("runs-on")):
                continue
            declared = str((job.get("env") or {}).get(ZCCACHE_DURABILITY_INPUT, ""))
            if declared.strip() != "none":
                offenders.append(f"{wf}:{job_id} (ZCCACHE_DURABILITY={declared!r})")
        self.assertEqual(
            [],
            offenders,
            "a GitHub-hosted setup-soldr job has a disposable cache and must "
            "export ZCCACHE_DURABILITY=none, or it pays a checkpoint fsync "
            "barrier per cache checkpoint for nothing",
        )

    def test_declared_durability_is_a_known_value(self):
        """An unknown value warns and keeps the barriers -- silence, not speed."""
        offenders = []
        for wf, job_id, _, job, _ in setup_soldr_sites():
            declared = str(
                (job.get("env") or {}).get(ZCCACHE_DURABILITY_INPUT, "")
            ).strip()
            if declared and declared not in {"none", "checkpoint"}:
                offenders.append(f"{wf}:{job_id} ({declared!r})")
        self.assertEqual(
            [], offenders, "ZCCACHE_DURABILITY accepts only `none` or `checkpoint`"
        )


DYLINT_INPUT = "dylint"
DYLINT_CACHE_INPUT = "dylint-cache"


def declares_true(with_, key):
    """True when the call site passes `key` as a truthy YAML boolean/string."""
    value = with_.get(key, False)
    return value is True or str(value).strip().lower() == "true"


class SetupSoldrDylintCacheTests(unittest.TestCase):
    """`dylint-cache: true` next to `dylint: true` buys a slot nothing reads.

    In Dylint mode `dylint-foundation-cache` (default "true") already caches the
    exact nightly, its components/tools and the driver; `dylint-cache` adds a
    SEPARATE cargo-dylint / dylint-link / install-metadata slot whose documented
    consumer is the `dylint-cache-hit` output -- and no workflow reads it
    (`git grep -n dylint-cache-hit .github ci` = 0 hits on `main`). So the input
    only ever pays a save, which is the wrong direction on a repo whose
    complaint is the cache budget (FastLED/fbuild#2412, AC1(b)).
    """

    def test_no_call_site_stacks_dylint_cache_on_dylint(self):
        offenders = [
            f"{wf}:{job_id}"
            for wf, job_id, _, _, step in setup_soldr_sites()
            if declares_true(step.get("with") or {}, DYLINT_INPUT)
            and declares_true(step.get("with") or {}, DYLINT_CACHE_INPUT)
        ]
        self.assertEqual(
            [],
            offenders,
            "`dylint: true` already caches the Dylint tooling; a second "
            "`dylint-cache: true` slot has no reader",
        )

    def test_declares_true_reads_the_value_not_the_presence(self):
        self.assertTrue(declares_true({"dylint": True}, "dylint"))
        self.assertTrue(declares_true({"dylint": "true"}, "dylint"))
        self.assertFalse(declares_true({"dylint": False}, "dylint"))
        self.assertFalse(declares_true({"dylint": "false"}, "dylint"))
        self.assertFalse(declares_true({}, "dylint"))


class SharedCompileKeyTests(unittest.TestCase):
    def test_linux_lanes_deny_warnings_without_rustflags(self):
        # RUSTFLAGS reaches every dependency and is part of its zccache key, so
        # setting it cuts the lane off from the crates other repositories have
        # already compiled on the same Dell host (FastLED/fbuild#2417).
        # Cargo's build.warnings only judges workspace crates.
        lanes = (
            "acceptance-205.yml",
            "bench-205.yml",
            "check-ubuntu.yml",
            "ci-minimal.yml",
            "template_build.yml",
        )
        for name in lanes:
            text = (WORKFLOWS / name).read_text(encoding="utf-8")
            with self.subTest(workflow=name):
                self.assertNotRegex(text, r"(?m)^\s*RUSTFLAGS:")
                self.assertRegex(text, r"(?m)^\s*CARGO_BUILD_WARNINGS: deny$")


if __name__ == "__main__":
    unittest.main()


REPO_ROOT = WORKFLOWS.parent.parent


class SetupSoldrWrapperTests(unittest.TestCase):
    """One central setup-soldr call site (FastLED/fbuild#2412 AC1(a)).

    `ci.toml`'s `[allow] setup-soldr = { only-in = ... }` says the marketplace
    action may only be invoked from the repository's own composite, yet 19
    workflows called it directly, so every default (bucket, endpoint, job
    status, pinned revision) was re-typed per job and drifted (the flag table
    in the #2412 receipt). The wrapper owns the pin; a workflow still overrides
    any input it needs.
    """

    def test_no_workflow_calls_the_marketplace_action(self):
        offenders = sorted(
            f"{path.name}:{step.get('uses')}"
            for path, doc in workflow_docs()
            for job in (doc.get("jobs") or {}).values()
            for step in job.get("steps") or []
            if "forge-ci/setup-soldr" in str(step.get("uses", ""))
        )
        self.assertEqual(
            [],
            offenders,
            "call `./.github/actions/setup-soldr`, never the marketplace action "
            "directly (ci.toml [allow] setup-soldr)",
        )

    def test_every_workflow_step_uses_the_wrapper(self):
        # 22 since platform-boundary-research.yml split its host matrix into
        # two jobs so the Windows leg could leave the PR path (#2413).
        self.assertEqual(22, len(list(setup_soldr_sites())))

    def test_the_wrapper_holds_the_one_action_reference(self):
        _, steps = wrapper_action()
        self.assertEqual(1, len(steps))
        self.assertRegex(
            str(steps[0].get("uses", "")),
            r"^forge-ci/setup-soldr@v\d+$",
            "the wrapper owns the single channel reference (#2123 moved the "
            "exact-SHA pins to @v0); a second reference is per-workflow drift",
        )

    def test_the_wrapper_declares_every_input_a_workflow_sets(self):
        inputs, _ = wrapper_action()
        used = {
            key
            for _, _, _, _, step in setup_soldr_sites()
            for key in (step.get("with") or {})
        }
        self.assertEqual(
            [], sorted(used - set(inputs)), "the wrapper drops these inputs"
        )

    def test_the_wrapper_forwards_every_declared_input(self):
        inputs, steps = wrapper_action()
        forwarded = steps[0].get("with") or {}
        self.assertEqual(sorted(inputs), sorted(forwarded))
        for name in inputs:
            self.assertEqual(f"${{{{ inputs.{name} }}}}", forwarded[name])

    def test_the_wrapper_never_pins_a_dylint_release(self):
        """An empty default follows the release the installed soldr ships.

        setup-soldr#812 derives the Dylint release from the soldr on the
        runner (6.6.0 for soldr 0.9.68 and later, 6.2.0 before) and refuses a
        hardcoded pin the installed soldr cannot materialize. The wrapper used
        to default both to 6.2.0, so the fleet's move to a soldr that ships
        a newer release broke the lane on the first job (#2530).
        """
        defaults = wrapper_defaults()
        for name in ("cargo-dylint-version", "dylint-link-version"):
            self.assertIn(name, defaults, "the wrapper stopped forwarding " + name)
            self.assertEqual(
                "",
                defaults[name],
                name + " must stay empty so it follows the installed soldr",
            )

    def test_no_workflow_pins_a_dylint_release(self):
        """No call site may reintroduce the hardcoded Dylint release."""
        pinned = [
            f"{workflow}:{job_id}"
            for workflow, job_id, _, _, step in setup_soldr_sites()
            for key in ("cargo-dylint-version", "dylint-link-version")
            if key in (step.get("with") or {})
        ]
        self.assertEqual(
            [], pinned, "leave the Dylint release to setup-soldr's soldr lookup"
        )

    def test_the_allowlist_points_at_the_wrapper(self):
        allow = tomllib.loads((REPO_ROOT / "ci.toml").read_text(encoding="utf-8"))[
            "allow"
        ]
        self.assertEqual(".github/actions/setup-soldr", allow["setup-soldr"]["only-in"])
