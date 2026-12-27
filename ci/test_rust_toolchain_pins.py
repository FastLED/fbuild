from __future__ import annotations

import unittest

import tomllib

from ci import check_rust_toolchain_pins


class RustToolchainPinTests(unittest.TestCase):
    def test_all_fbuild_owned_pins_match(self) -> None:
        self.assertFalse(check_rust_toolchain_pins.validate())

    def test_selected_release_is_cfg_select_msrv(self) -> None:
        self.assertEqual(check_rust_toolchain_pins.MSRV, "1.98.1")

    def test_root_and_dylint_share_one_nightly(self) -> None:
        """Clippy and Dylint share dependencies on one compiler (forge-ci/soldr#5277)."""
        root = check_rust_toolchain_pins.ROOT
        pins = {
            path.relative_to(root).as_posix(): tomllib.loads(
                path.read_text(encoding="utf-8")
            )["toolchain"]["channel"]
            for path in (
                root / "rust-toolchain.toml",
                *root.glob("dylints/*/rust-toolchain.toml"),
            )
        }

        self.assertGreater(len(pins), 1)
        self.assertEqual(set(pins.values()), {check_rust_toolchain_pins.PIN})

    def test_workspace_crates_may_not_use_unstable_features(self) -> None:
        """A nightly root must not cost us the way back to stable."""
        manifest = tomllib.loads(
            (check_rust_toolchain_pins.ROOT / "Cargo.toml").read_text(encoding="utf-8")
        )

        self.assertEqual(
            manifest["workspace"]["metadata"]["soldr"].get("allow_features"), []
        )

    def test_lint_library_is_its_own_workspace(self) -> None:
        # soldr applies `allow_features` to every crate whose nearest
        # `[workspace]` declares it; Dylint libraries need `rustc_private`.
        root = check_rust_toolchain_pins.ROOT
        for path in sorted(root.glob("dylints/*/Cargo.toml")):
            manifest = tomllib.loads(path.read_text(encoding="utf-8"))
            self.assertIn("workspace", manifest, str(path))

    def test_msrv_field_must_match_the_msrv_not_the_toolchain(self) -> None:
        failures = check_rust_toolchain_pins.validate_discovered_pins(
            "crates/example/Cargo.toml", 'rust-version = "1.99.0"\n'
        )

        self.assertEqual(
            failures, ["noncanonical MSRV 1.99.0 in crates/example/Cargo.toml:1"]
        )

    def test_actual_workflow_field_cannot_hide_drift_behind_comment(self) -> None:
        text = "# keep nightly-2026-11-13 in this comment\n      toolchain: 1.99.0\n"

        failures = check_rust_toolchain_pins.validate_owned_text(
            ".github/workflows/dylint.yml", text
        )

        self.assertTrue(any("field drifted" in failure for failure in failures))

    def test_additional_divergent_field_cannot_hide_behind_canonical_field(
        self,
    ) -> None:
        text = "      toolchain: nightly-2026-11-13\n      toolchain: 1.99.0\n"

        failures = check_rust_toolchain_pins.validate_owned_text(
            ".github/workflows/dylint.yml", text
        )

        self.assertTrue(
            any("noncanonical Rust pin 1.99.0" in failure for failure in failures)
        )

    def test_new_file_pin_is_discovered_without_an_allowlist_entry(self) -> None:
        for selector in ("1.99.0", "1.96", "1.98.1", "stable", "nightly"):
            with self.subTest(selector=selector):
                failures = check_rust_toolchain_pins.validate_discovered_pins(
                    ".github/workflows/new-rust-job.yml",
                    f"      toolchain: {selector}\n",
                )

                self.assertEqual(
                    failures,
                    [
                        f"noncanonical Rust pin {selector} in .github/workflows/new-rust-job.yml:1"
                    ],
                )

    def test_the_one_nightly_is_accepted_everywhere(self) -> None:
        self.assertFalse(
            check_rust_toolchain_pins.validate_discovered_pins(
                "dylints/example/rust-toolchain.toml",
                'channel = "nightly-2026-11-13"\n',
            )
        )
        self.assertFalse(
            check_rust_toolchain_pins.validate_discovered_pins(
                ".github/workflows/new-rust-job.yml",
                "toolchain: nightly-2026-11-13\n",
            )
        )

    def test_stale_dylint_nightly_in_a_readme_is_rejected(self) -> None:
        failures = check_rust_toolchain_pins.validate_discovered_pins(
            "dylints/fbuild_dylints/src/example/README.md",
            "Pinned to `nightly-2026-08-15` and Dylint 6.6.0.\n",
        )

        self.assertEqual(
            failures,
            [
                "stale Dylint nightly nightly-2026-08-15 in "
                "dylints/fbuild_dylints/src/example/README.md:1"
            ],
        )

    def test_current_dylint_nightly_is_accepted(self) -> None:
        self.assertFalse(
            check_rust_toolchain_pins.validate_discovered_pins(
                "dylints/fbuild_dylints/src/example/README.md",
                f"Pinned to `{check_rust_toolchain_pins.PIN}`.\n",
            )
        )

    def test_lint_library_dylint_release_must_track_soldr(self) -> None:
        failures = check_rust_toolchain_pins.validate_discovered_pins(
            "dylints/fbuild_dylints/Cargo.toml",
            'dylint_testing = "=6.2.0"\n',
        )

        self.assertEqual(
            failures,
            [
                "lint library Dylint release 6.2.0 != 6.6.0 in "
                "dylints/fbuild_dylints/Cargo.toml:1"
            ],
        )

    def test_unrelated_toolchain_package_version_is_not_a_rust_pin(self) -> None:
        failures = check_rust_toolchain_pins.validate_discovered_pins(
            "crates/example/src/toolchain.rs",
            'const EMBEDDED_TOOLCHAIN_VERSION: &str = "1.110301.0";\n',
        )

        self.assertEqual(failures, [])

    def test_rust_toolchain_struct_field_is_not_a_workflow_pin(self) -> None:
        failures = check_rust_toolchain_pins.validate_discovered_pins(
            "crates/example/src/platform_source.rs",
            "        toolchain: require_platform_package(&requirements, name),\n",
        )

        self.assertEqual(failures, [])


if __name__ == "__main__":
    unittest.main()
