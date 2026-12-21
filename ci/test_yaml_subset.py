"""Differential proof for the standard-library YAML subset (ci/yaml_subset.py).

FastLED/fbuild#2413 AC1(b): a workflow gate may only move to the lightweight
``forge-quick`` runner tier if it needs no third-party Python, and PyYAML is
the reason several of them still reserve a leased Dell slot. ``yaml_subset``
is what lets such a gate read a workflow without PyYAML; this test is what
keeps it honest -- every tracked ``*.yml``/``*.yaml`` document is loaded both
ways and the structures must be equal, so the subset cannot silently disagree
with the hosted lanes, which keep real PyYAML.

Run with:

    uv run --with pyyaml --no-project python -m unittest ci.test_yaml_subset
"""

from __future__ import annotations

import subprocess
import unittest
from pathlib import Path
from typing import Any

import yaml

from ci import yaml_subset

ROOT = Path(__file__).resolve().parent.parent


def tracked_documents() -> list[Path]:
    """Every tracked YAML document, in ``git ls-files`` order."""
    out = subprocess.run(
        ["git", "-C", str(ROOT), "ls-files", "*.yml", "*.yaml"],
        capture_output=True,
        text=True,
        check=True,
    )
    return [ROOT / line for line in out.stdout.splitlines() if line]


def both_ways(text: str) -> tuple[Any, Any]:
    """Load ``text`` with PyYAML and with the subset loader."""
    return yaml.safe_load(text), yaml_subset.safe_load(text)


class DocumentEquivalenceTests(unittest.TestCase):
    def test_every_tracked_document_loads_identically(self) -> None:
        documents = tracked_documents()
        # The workflows are the whole point: a regression that stops reading
        # them must fail here rather than pass over an empty list.
        self.assertGreaterEqual(len(documents), 100)
        for path in documents:
            text = path.read_text(encoding="utf-8")
            with self.subTest(document=str(path.relative_to(ROOT))):
                want, got = both_ways(text)
                self.assertEqual(got, want)

    def test_a_workflow_that_pyyaml_reads_the_same_way(self) -> None:
        # The subset must carry PyYAML's YAML 1.1 key quirk: `on:` is a bool
        # key, so a consumer that indexes `"on"` sees the same failure either
        # way rather than a silently different structure.
        want, got = both_ways((ROOT / "ci-attestations.yml").read_text())
        self.assertEqual(got, want)


class ScalarTests(unittest.TestCase):
    CASES = (
        "12",
        "-3",
        "0",
        "1.5",
        "-0.25",
        "1e3",
        "true",
        "False",
        "on",
        "no",
        "~",
        "null",
        "0.13.15",
        "nightly-2026-11-13",
        "${{ github.sha }}",
        "a b  c",
    )

    def test_scalars_resolve_like_pyyaml(self) -> None:
        for scalar in self.CASES:
            text = f"value: {scalar}\n"
            with self.subTest(scalar=scalar):
                want, got = both_ways(text)
                self.assertEqual(got, want)

    def test_quoted_scalars_keep_their_text(self) -> None:
        text = (
            "single: 'it''s here'\ndouble: \"tab\\there \\u00e9\"\nplain: it's here\n"
        )
        want, got = both_ways(text)
        self.assertEqual(got, want)
        self.assertEqual(got["double"], "tab\there \u00e9")

    def test_an_unquoted_hash_starts_a_comment(self) -> None:
        # PyYAML ends a PLAIN scalar at `` #`` even between quote characters,
        # so the subset must be just as literal about it: a shared consumer that
        # hits this case fails identically on both readers instead of one of
        # them silently keeping text the other dropped.
        want, got = both_ways('run: echo "a # b"  # real comment\n')
        self.assertEqual(got, want)
        self.assertEqual(got["run"], 'echo "a')


class BlockScalarTests(unittest.TestCase):
    def test_literal_blocks_keep_their_lines(self) -> None:
        text = "run: |\n  set -e\n  echo hi\nnext: 1\n"
        want, got = both_ways(text)
        self.assertEqual(got, want)
        self.assertEqual(got["run"], "set -e\necho hi\n")

    def test_folded_blocks_fold_single_breaks(self) -> None:
        text = "if: >-\n  a &&\n  (b ||\n  c)\nnext: 1\n"
        want, got = both_ways(text)
        self.assertEqual(got, want)
        self.assertEqual(got["if"], "a && (b || c)")

    def test_a_more_indented_line_survives_folding(self) -> None:
        text = "if: >-\n  select:\n    - a\n  after\nnext: 1\n"
        want, got = both_ways(text)
        self.assertEqual(got, want)

    def test_chomping_indicators(self) -> None:
        for indicator in ("|", "|-", "|+", ">", ">-", ">+"):
            text = f"body: {indicator}\n  one\n  two\n\nnext: 1\n"
            with self.subTest(indicator=indicator):
                want, got = both_ways(text)
                self.assertEqual(got, want)

    def test_a_comment_left_of_the_block_ends_it(self) -> None:
        text = "run: |\n  echo hi\n# a comment at the document level\nnext: 1\n"
        want, got = both_ways(text)
        self.assertEqual(got, want)
        self.assertEqual(got["run"], "echo hi\n")


class FlowAndNestingTests(unittest.TestCase):
    def test_flow_collections_nest(self) -> None:
        text = 'a: [1, "two", {x: 1, y: [2]}, {}\n]\n'  # multi-line flow
        # A multi-line flow collection is outside the subset: it must raise,
        # never silently mis-parse.
        with self.assertRaises(yaml_subset.YamlSubsetError):
            yaml_subset.safe_load(text)

    def test_single_line_flow_collections(self) -> None:
        text = 'branches: [main, "release"]\nempty: {}\nnested: [[1], [2, 3]]\n'
        want, got = both_ways(text)
        self.assertEqual(got, want)

    def test_sequences_at_the_key_indentation(self) -> None:
        text = "steps:\n- one\n- two\nkey:\n  - three\n"
        want, got = both_ways(text)
        self.assertEqual(got, want)


class OutOfSubsetTests(unittest.TestCase):
    """Constructs the subset refuses, so a reader cannot guess silently."""

    def test_anchors_and_aliases_raise(self) -> None:
        for text in ("a: &anchor 1\n", "a: 1\nb: *anchor\n"):
            with self.subTest(text=text):
                with self.assertRaises(yaml_subset.YamlSubsetError):
                    yaml_subset.safe_load(text)

    def test_tags_raise(self) -> None:
        with self.assertRaises(yaml_subset.YamlSubsetError):
            yaml_subset.safe_load("a: !!str 1\n")

    def test_a_multi_line_plain_scalar_raises(self) -> None:
        text = "key: a folded\n  continuation line\n"
        with self.assertRaises(yaml_subset.YamlSubsetError):
            yaml_subset.safe_load(text)

    def test_a_second_document_raises(self) -> None:
        with self.assertRaises(yaml_subset.YamlSubsetError):
            yaml_subset.safe_load("a: 1\n---\nb: 2\n")


if __name__ == "__main__":
    unittest.main()
