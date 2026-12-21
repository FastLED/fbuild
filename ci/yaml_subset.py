"""A standard-library YAML subset loader for this repository's CI documents.

FastLED/fbuild#2413 AC1(b): the lightweight ``forge-quick`` runner tier is a
256 MiB-per-job budget with no room for a Node action, so a gate that moves
there cannot run ``astral-sh/setup-uv`` and therefore cannot install PyYAML.
Every workflow gate that only *reads* a workflow's shape is stuck on the lease
queue for that reason.

This module reads the subset these documents actually use -- block mappings and
sequences, flow sequences/mappings, quoted and plain scalars, and literal or
folded block scalars -- with ``yaml.safe_load``'s value mapping for those
constructs (YAML 1.1 scalars: ``on``/``yes``/``no`` resolve to booleans, as
PyYAML resolves them).

It is deliberately *not* a YAML implementation: any construct outside the
subset raises ``YamlSubsetError`` instead of guessing. ``ci/test_yaml_subset.py``
proves the equivalence on every committed workflow by loading each file both
ways and comparing the structures, so the subset cannot silently drift from
what the hosted lanes (which keep real PyYAML) see.
"""

from __future__ import annotations

import re
from typing import Any, Final


class YamlSubsetError(ValueError):
    """The document uses YAML outside the supported subset."""


_TRUE_VALUES: Final[frozenset[str]] = frozenset(
    {"true", "True", "TRUE", "yes", "Yes", "YES", "on", "On", "ON"}
)
_FALSE_VALUES: Final[frozenset[str]] = frozenset(
    {"false", "False", "FALSE", "no", "No", "NO", "off", "Off", "OFF"}
)
_NULL_VALUES: Final[frozenset[str]] = frozenset({"", "null", "Null", "NULL", "~"})
_INT_RE: Final[re.Pattern[str]] = re.compile(r"[-+]?(0|[1-9][0-9]*)\Z")
_FLOAT_RE: Final[re.Pattern[str]] = re.compile(
    r"[-+]?([0-9]+\.[0-9]*|\.[0-9]+)([eE][-+]?[0-9]+)?\Z"
)
_INFINITY_VALUES: Final[dict[str, float]] = {
    ".inf": float("inf"),
    ".Inf": float("inf"),
    ".INF": float("inf"),
    "-.inf": float("-inf"),
    "-.Inf": float("-inf"),
    "-.INF": float("-inf"),
    ".nan": float("nan"),
    ".NaN": float("nan"),
    ".NAN": float("nan"),
}


def _indent_of(line: str) -> int:
    return len(line) - len(line.lstrip(" "))


def _ignorable(line: str) -> bool:
    stripped = line.strip()
    return not stripped or stripped.startswith("#")


def _is_seq_entry(body: str) -> bool:
    return body == "-" or body.startswith("- ")


def _strip_comment(text: str) -> str:
    """Cut a trailing ``#`` comment, as PyYAML cuts one from a plain scalar.

    A quoted scalar is parsed first and the tail handed here, so quotes never
    need tracking -- and an unquoted `` #`` really does start a comment even
    between quote characters (PyYAML ends ``run: echo "a # b"`` at ``echo "a``).
    """
    for i, ch in enumerate(text):
        if ch == "#" and (i == 0 or text[i - 1] in " \t"):
            return text[:i]
    return text


_ESCAPES: Final[dict[str, str]] = {
    "0": "\0",
    "a": "\a",
    "b": "\b",
    "t": "\t",
    "\t": "\t",
    "n": "\n",
    "v": "\v",
    "f": "\f",
    "r": "\r",
    "e": "\x1b",
    " ": " ",
    '"': '"',
    "/": "/",
    "\\": "\\",
    "N": "\x85",
    "_": "\xa0",
    "L": "\u2028",
    "P": "\u2029",
}


def _unescape_double(raw: str, i: int) -> tuple[str, int]:
    """Decode the backslash escape starting at ``raw[i]``."""
    kind = raw[i + 1 : i + 2]
    if kind in _ESCAPES:
        return _ESCAPES[kind], i + 2
    width = {"x": 2, "u": 4, "U": 8}
    if kind in width:
        digits = raw[i + 2 : i + 2 + width[kind]]
        if len(digits) != width[kind]:
            raise YamlSubsetError(f"truncated \\{kind} escape")
        return chr(int(digits, 16)), i + 2 + width[kind]
    raise YamlSubsetError(f"unsupported escape \\{kind}")


def _quoted(rest: str) -> tuple[str, str]:
    """Parse a quoted scalar starting at ``rest[0]``; return value and tail."""
    quote = rest[0]
    out: list[str] = []
    i = 1
    while i < len(rest):
        ch = rest[i]
        if quote == "'":
            if ch == "'":
                if rest[i + 1 : i + 2] == "'":
                    out.append("'")
                    i += 2
                    continue
                return "".join(out), rest[i + 1 :]
            out.append(ch)
            i += 1
            continue
        if ch == "\\":
            value, i = _unescape_double(rest, i)
            out.append(value)
            continue
        if ch == '"':
            return "".join(out), rest[i + 1 :]
        out.append(ch)
        i += 1
    raise YamlSubsetError("unterminated quoted scalar")


def _resolve(text: str) -> Any:
    """Resolve a plain scalar to the Python value PyYAML would give it."""
    if text[:1] in ("&", "*", "!"):
        # Anchors, aliases and tags are outside the subset: refuse them here
        # rather than return the marker as text.
        raise YamlSubsetError(f"YAML node marker outside the subset: {text!r}")
    if text in _INFINITY_VALUES:
        return _INFINITY_VALUES[text]
    if text in _NULL_VALUES:
        return None
    if text in _TRUE_VALUES:
        return True
    if text in _FALSE_VALUES:
        return False
    if _INT_RE.match(text):
        return int(text)
    if _FLOAT_RE.match(text) and not _INT_RE.match(text):
        return float(text)
    return text


class FlowReader:
    """One-line flow collections: ``[a, b]`` and ``{a: b}``."""

    def __init__(self, text: str) -> None:
        self.text = text
        self.pos = 0

    def spaces(self) -> None:
        while self.pos < len(self.text) and self.text[self.pos] in " \t":
            self.pos += 1

    def value(self) -> Any:
        self.spaces()
        if self.pos >= len(self.text):
            raise YamlSubsetError("flow collection ended early")
        ch = self.text[self.pos]
        if ch == "[":
            return self.sequence()
        if ch == "{":
            return self.mapping()
        if ch in "'\"":
            value, tail = _quoted(self.text[self.pos :])
            self.pos = len(self.text) - len(tail)
            return value
        return self.plain()

    def plain(self) -> Any:
        start = self.pos
        while self.pos < len(self.text) and self.text[self.pos] not in ",]}":
            self.pos += 1
        return _resolve(self.text[start : self.pos].strip())

    def sequence(self) -> list[Any]:
        self.pos += 1
        out: list[Any] = []
        self.spaces()
        if self.text[self.pos : self.pos + 1] == "]":
            self.pos += 1
            return out
        while True:
            out.append(self.value())
            self.spaces()
            ch = self.text[self.pos : self.pos + 1]
            if ch == ",":
                self.pos += 1
                self.spaces()
                if self.text[self.pos : self.pos + 1] == "]":
                    self.pos += 1
                    return out
                continue
            if ch == "]":
                self.pos += 1
                return out
            raise YamlSubsetError(f"unexpected {ch!r} in a flow sequence")

    def mapping(self) -> dict[Any, Any]:
        self.pos += 1
        out: dict[Any, Any] = {}
        self.spaces()
        if self.text[self.pos : self.pos + 1] == "}":
            self.pos += 1
            return out
        while True:
            self.spaces()
            if self.text[self.pos : self.pos + 1] in "'\"":
                key, tail = _quoted(self.text[self.pos :])
                self.pos = len(self.text) - len(tail)
            else:
                start = self.pos
                while self.pos < len(self.text) and self.text[self.pos] != ":":
                    self.pos += 1
                key = _resolve(self.text[start : self.pos].strip())
            if self.text[self.pos : self.pos + 1] != ":":
                raise YamlSubsetError("a flow mapping key needs a colon")
            self.pos += 1
            out[key] = self.value()
            self.spaces()
            ch = self.text[self.pos : self.pos + 1]
            if ch == ",":
                self.pos += 1
                self.spaces()
                if self.text[self.pos : self.pos + 1] == "}":
                    self.pos += 1
                    return out
                continue
            if ch == "}":
                self.pos += 1
                return out
            raise YamlSubsetError(f"unexpected {ch!r} in a flow mapping")


def _parse_flow(text: str) -> Any:
    reader = FlowReader(text)
    value = reader.value()
    tail = text[reader.pos :].strip()
    if tail and not tail.startswith("#"):
        raise YamlSubsetError(f"trailing text after a flow collection: {tail!r}")
    return value


def _split_key(body: str) -> tuple[Any, str] | None:
    """Split ``key: rest`` on the first unquoted colon that ends the key."""
    if body[:1] in "'\"":
        key, tail = _quoted(body)
        if not tail.startswith(":"):
            return None
        return key, tail[1:]
    i = 0
    while i < len(body):
        if body[i] == ":" and (i + 1 == len(body) or body[i + 1] in " \t"):
            return _resolve(body[:i].strip()), body[i + 1 :]
        i += 1
    return None


def _fold(lines: list[str]) -> str:
    """YAML folded (``>``) line folding for a block's content lines."""
    out: list[str] = []
    pending_breaks = 0
    previous_more = False
    for line in lines:
        if line == "":
            pending_breaks += 1
            continue
        more = line[:1] in (" ", "\t")
        if out:
            if pending_breaks:
                out.append("\n" * pending_breaks)
            elif more or previous_more:
                out.append("\n")
            else:
                out.append(" ")
        elif pending_breaks:
            out.append("\n" * pending_breaks)
        out.append(line)
        pending_breaks = 0
        previous_more = more
    return "".join(out)


class Parser:
    """Line-oriented reader for the supported subset."""

    def __init__(self, text: str) -> None:
        self.lines = text.splitlines()
        self.pos = 0
        self.count = len(self.lines)

    def skip(self) -> None:
        while self.pos < self.count and _ignorable(self.lines[self.pos]):
            self.pos += 1

    def document(self) -> Any:
        self.skip()
        if self.pos < self.count and self.lines[self.pos].strip() in ("---", "..."):
            self.pos += 1
            self.skip()
        value = self.block(0)
        self.skip()
        if self.pos < self.count:
            raise YamlSubsetError(
                f"line {self.pos + 1}: content outside a single document"
            )
        return value

    def block(self, min_indent: int) -> Any:
        self.skip()
        if self.pos >= self.count:
            return None
        indent = _indent_of(self.lines[self.pos])
        if indent < min_indent:
            return None
        if _is_seq_entry(self.lines[self.pos][indent:]):
            return self.sequence(indent)
        return self.mapping(indent)

    def sequence(self, indent: int) -> list[Any]:
        out: list[Any] = []
        while True:
            self.skip()
            if self.pos >= self.count:
                return out
            line = self.lines[self.pos]
            current = _indent_of(line)
            if current < indent:
                return out
            if current > indent:
                raise YamlSubsetError(f"line {self.pos + 1}: stray indentation")
            body = line[current:]
            if not _is_seq_entry(body):
                return out
            rest = body[1:]
            if rest.strip() == "":
                self.pos += 1
                self.skip()
                if self.pos < self.count and _indent_of(self.lines[self.pos]) > indent:
                    out.append(self.block(indent + 1))
                else:
                    out.append(None)
                continue
            if not rest.startswith(" "):
                raise YamlSubsetError(
                    f"line {self.pos + 1}: a sequence dash needs a space after it"
                )
            inner = rest[1:]
            column = indent + 1 + (len(rest) - len(rest.lstrip(" ")))
            content = inner.lstrip(" ")
            if _split_key(content) is not None:
                self.lines[self.pos] = " " * column + content
                out.append(self.mapping(column))
                continue
            out.append(self.inline_value(content, indent))
            self.pos += 1
        return out

    def mapping(self, indent: int) -> dict[Any, Any]:
        out: dict[Any, Any] = {}
        while True:
            self.skip()
            if self.pos >= self.count:
                return out
            line = self.lines[self.pos]
            current = _indent_of(line)
            if current < indent:
                return out
            if current > indent:
                raise YamlSubsetError(f"line {self.pos + 1}: stray indentation")
            body = line[current:]
            if _is_seq_entry(body):
                raise YamlSubsetError(
                    f"line {self.pos + 1}: a sequence entry inside a mapping"
                )
            split = _split_key(body)
            if split is None:
                raise YamlSubsetError(f"line {self.pos + 1}: expected `key: value`")
            key, rest = split
            rest = rest.strip()
            self.pos += 1
            if rest == "":
                out[key] = self.nested_value(indent)
            else:
                out[key] = self.inline_value(rest, indent)
        return out

    def nested_value(self, indent: int) -> Any:
        self.skip()
        if self.pos >= self.count:
            return None
        line = self.lines[self.pos]
        current = _indent_of(line)
        if current > indent:
            return self.block(indent + 1)
        if current == indent and _is_seq_entry(line[current:]):
            # YAML allows a sequence value to sit at its key's own indentation.
            return self.sequence(indent)
        return None

    def inline_value(self, text: str, parent_indent: int) -> Any:
        if text[:1] in ("|", ">"):
            return self.block_scalar(_strip_comment(text).strip(), parent_indent)
        if text[:1] in ("[", "{"):
            return _parse_flow(text)
        if text[:1] in ("'", '"'):
            value, tail = _quoted(text)
            tail = _strip_comment(tail).strip()
            if tail:
                raise YamlSubsetError(f"text after a quoted scalar: {tail!r}")
            return value
        plain = _strip_comment(text).strip()
        if self.pos < self.count:
            following = self.lines[self.pos]
            if not _ignorable(following) and _indent_of(following) > parent_indent:
                raise YamlSubsetError(
                    f"line {self.pos + 1}: a multi-line plain scalar is outside the"
                    " subset; quote it or use a block scalar"
                )
        return _resolve(plain)

    def block_scalar(self, header: str, parent_indent: int) -> str:
        style, chomp, explicit = _scalar_header(header)
        raw = self._scalar_lines(parent_indent)
        trailing = 0
        while raw and not raw[-1].strip():
            raw.pop()
            trailing += 1
        if not raw:
            return "\n" * trailing if chomp == "+" else ""
        if explicit is None:
            # YAML takes the block indentation from the FIRST non-empty line.
            indent = next(_indent_of(line) for line in raw if line.strip())
        else:
            indent = explicit + parent_indent
        content = [line[indent:] if len(line) > indent else "" for line in raw]
        text = "\n".join(content) if style == "|" else _fold(content)
        return _chomp(text, chomp, trailing)

    def _scalar_lines(self, parent_indent: int) -> list[str]:
        raw: list[str] = []
        while self.pos < self.count:
            line = self.lines[self.pos]
            # A blank line may sit inside the block; any non-blank line at or
            # left of the owning key ends it (a comment included).
            if line.strip() and _indent_of(line) <= parent_indent:
                break
            raw.append(line)
            self.pos += 1
        return raw


def _scalar_header(header: str) -> tuple[str, str, int | None]:
    """Split a block scalar header into style, chomping and explicit indent."""
    style = header[0]
    chomp = ""
    explicit: int | None = None
    for ch in header[1:]:
        if ch in "+-":
            chomp = ch
        elif ch.isdigit():
            explicit = int(ch)
        elif ch not in " \t":
            raise YamlSubsetError(f"unsupported block scalar header {header!r}")
    return style, chomp, explicit


def _chomp(text: str, chomp: str, trailing: int) -> str:
    """Apply the block scalar's chomping indicator to its raw content."""
    if chomp == "-":
        return text.rstrip("\n")
    if chomp == "+":
        return text + "\n" + "\n" * trailing
    if not text:
        return ""
    return text.rstrip("\n") + "\n"


def safe_load(text: str) -> Any:
    """Load a single-document YAML text from the supported subset."""
    return Parser(text).document()
