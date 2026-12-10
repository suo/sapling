#!/usr/bin/env python3
# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License version 2.

"""
Check a JustKnobs file against the knobs the Mononoke source reads.

A server started with `--just-knobs-config-path` panics when it reads a knob
the file does not hold, holds with the other type, or holds with a value that
does not fit the integer type the read asks for. This finds every knob the
Rust source can read and fails if the file would make such a read panic.

A knob read is found in these ways:

* a call of a read function (`justknobs::eval`, `get`, `get_as`) whose name
  argument is a string literal, a constant holding one, or a local bound to
  literals (`let knob = match .. { .. => "a:b", .. }`). The call gives the
  type: `eval` reads a bool, `get` and `get_as` read an int.
* a call of a function that passes one of its own parameters to a read
  function, followed through any number of such functions.
* any other string literal that is a whole knob name (`knobset/path:knob`)
  in non-test code, such as a name kept in a table. It must be in the file;
  its type is checked when the calls it can reach all read one type.

A read whose name cannot be resolved to literals (it comes from config or is
built at run time) fails the check unless its file is listed under
`dynamic_reads` in the `--review` file with the reason it is safe. The same
file holds `constraints`: value ranges that a type check cannot express, such
as a sampling rate that must not be zero.

With `--baseline`, the knob file must also hold every knob of another knob
file (the test fixture) with the same type, so a knob added upstream is not
missed even where this scan has a blind spot.

Test code is skipped: items under `#[cfg(test)]`, test functions, and files or
directories that hold only tests. Code compiled only into Meta-internal
builds (`#[cfg(fbcode_build)]`) is checked too unless `--oss-only` is given.
"""

from __future__ import annotations

import argparse
import json
import os
import re
import sys
from dataclasses import dataclass
from dataclasses import field
from pathlib import Path
from typing import Iterable
from typing import Optional

KNOB_NAME_RE = re.compile(r"^[a-z][a-z0-9_]*(?:/[a-z][a-z0-9_]*)+:[a-z][a-z0-9_:]*[a-z0-9_]$")
# A literal that starts like a knob name but is not a whole one: a name built
# with `format!` or by concatenation.
KNOB_TEMPLATE_RE = re.compile(r"^[a-z][a-z0-9_]*(?:/[a-z][a-z0-9_]*)+:[a-z0-9_:]*\{[a-z0-9_:{}]*$")

# The read functions, and the crates and types they are reached through.
READ_OWNERS = frozenset(
    {"justknobs", "justknobs_stub", "JustKnobsCombinedImpl", "CachedConfigJustKnobs"}
)
READ_FUNCTIONS = {"eval": "bool", "get": "int", "get_as": "int"}

INT_RANGES = {
    "u8": (0, 2**8 - 1),
    "u16": (0, 2**16 - 1),
    "u32": (0, 2**32 - 1),
    "u64": (0, 2**63 - 1),
    "usize": (0, 2**63 - 1),
    "i8": (-(2**7), 2**7 - 1),
    "i16": (-(2**15), 2**15 - 1),
    "i32": (-(2**31), 2**31 - 1),
    "i64": (-(2**63), 2**63 - 1),
    "isize": (-(2**63), 2**63 - 1),
}

# Path components and file names that hold only test code.
TEST_DIRS = frozenset({"tests", "test", "benches", "benchmarks", "__tests__", "fixtures"})
TEST_FILE_RE = re.compile(r"^(tests?|test_.*|.*_tests?|.*_test_utils?)\.rs$")
FBCODE_DIRS = frozenset({"facebook", "fb"})
FBCODE_FILES = frozenset({"facebook.rs", "fb.rs"})

# Attributes that mark the item they precede as test-only, or as compiled
# only into Meta-internal builds.
TEST_ATTR_RE = re.compile(
    r"^(cfg\((test|all\(test\b.*)\)|test|bench|([a-z_]+::)+(test|fbinit_test)(\(.*\))?|rstest(\(.*\))?|quickcheck)$"
)
FBCODE_ATTR_RE = re.compile(r"^cfg\((fbcode_build|all\(fbcode_build\b.*)\)$")

IDENT_START = set("abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ_")
IDENT_CONT = IDENT_START | set("0123456789")


@dataclass(frozen=True)
class Token:
    kind: str  # ident, str, punct, other
    text: str
    line: int


def tokenize(src: str) -> list[Token]:
    """Rust tokens, without comments. String literals keep their content."""
    tokens: list[Token] = []
    i = 0
    n = len(src)
    line = 1
    while i < n:
        c = src[i]
        if c == "\n":
            line += 1
            i += 1
        elif c in " \t\r":
            i += 1
        elif src.startswith("//", i):
            end = src.find("\n", i)
            i = n if end == -1 else end
        elif src.startswith("/*", i):
            depth = 1
            i += 2
            while i < n and depth:
                if src.startswith("/*", i):
                    depth += 1
                    i += 2
                elif src.startswith("*/", i):
                    depth -= 1
                    i += 2
                else:
                    if src[i] == "\n":
                        line += 1
                    i += 1
        elif c == '"':
            start_line = line
            j = i + 1
            out = []
            while j < n and src[j] != '"':
                if src[j] == "\\" and j + 1 < n:
                    if src[j + 1] == "\n":
                        # Line continuation: the newline and the next line's
                        # leading whitespace are dropped.
                        j += 1
                        while j < n and src[j] in " \t\r\n":
                            if src[j] == "\n":
                                line += 1
                            j += 1
                        continue
                    out.append(src[j : j + 2])
                    j += 2
                    continue
                if src[j] == "\n":
                    line += 1
                out.append(src[j])
                j += 1
            tokens.append(Token("str", "".join(out), start_line))
            i = j + 1
        elif c in "rb" and _raw_string_at(src, i) is not None:
            hashes, body_start = _raw_string_at(src, i)
            closer = '"' + "#" * hashes
            end = src.find(closer, body_start)
            end = n if end == -1 else end
            body = src[body_start:end]
            tokens.append(Token("str", body, line))
            line += body.count("\n")
            i = end + len(closer)
        elif c == "b" and i + 1 < n and src[i + 1] in "\"'" and (i == 0 or src[i - 1] not in IDENT_CONT):
            # A byte string or byte char: lex the quoted part next.
            i += 1
        elif c == "'":
            # A char literal or a lifetime.
            if i + 2 < n and src[i + 1] == "\\":
                end = src.find("'", i + 3)
                i = n if end == -1 else end + 1
            elif i + 2 < n and src[i + 2] == "'":
                i += 3
            else:
                j = i + 1
                while j < n and src[j] in IDENT_CONT:
                    j += 1
                i = j
        elif c in IDENT_START:
            j = i + 1
            while j < n and src[j] in IDENT_CONT:
                j += 1
            tokens.append(Token("ident", src[i:j], line))
            i = j
        elif src.startswith("::", i):
            tokens.append(Token("punct", "::", line))
            i += 2
        elif src.startswith("->", i) or src.startswith("=>", i):
            tokens.append(Token("other", src[i : i + 2], line))
            i += 2
        elif c in "(){}[]<>,;=#!&:.":
            tokens.append(Token("punct", c, line))
            i += 1
        else:
            tokens.append(Token("other", c, line))
            i += 1
    return tokens


def _raw_string_at(src: str, i: int) -> Optional[tuple[int, int]]:
    """(hash count, body start) when a raw string literal starts at `i`."""
    if i > 0 and src[i - 1] in IDENT_CONT:
        return None
    j = i
    if src.startswith("br", j):
        j += 2
    elif src[j] == "r":
        j += 1
    else:
        return None
    hashes = 0
    while j < len(src) and src[j] == "#":
        hashes += 1
        j += 1
    if j < len(src) and src[j] == '"':
        return hashes, j + 1
    return None


OPEN = {"(": ")", "[": "]", "{": "}"}
CLOSE = {")", "]", "}"}


def matching(tokens: list[Token], start: int) -> int:
    """Index of the bracket closing the one at `start` (or the last token)."""
    depth = 0
    for i in range(start, len(tokens)):
        if tokens[i].kind != "punct":
            continue
        text = tokens[i].text
        if text in OPEN:
            depth += 1
        elif text in CLOSE:
            depth -= 1
            if depth == 0:
                return i
    return len(tokens) - 1


def split_args(tokens: list[Token], start: int, end: int) -> list[tuple[int, int]]:
    """Token ranges of the comma-separated items in tokens[start:end]."""
    items = []
    depth = 0
    angle = 0
    item_start = start
    for k in range(start, end):
        tok = tokens[k]
        if tok.kind != "punct":
            continue
        if tok.text in OPEN:
            depth += 1
        elif tok.text in CLOSE:
            depth -= 1
        elif tok.text == "<":
            angle += 1
        elif tok.text == ">":
            angle = max(0, angle - 1)
        elif tok.text == "," and depth == 0 and angle == 0:
            items.append((item_start, k))
            item_start = k + 1
    if item_start < end:
        items.append((item_start, end))
    return items


def call_args(tokens: list[Token], open_paren: int) -> list[tuple[int, int]]:
    """Token ranges of a call's arguments. Unlike parameters, arguments are
    expressions, where `<` and `>` are comparisons, not brackets."""
    close = matching(tokens, open_paren)
    items = []
    depth = 0
    item_start = open_paren + 1
    for k in range(open_paren + 1, close):
        tok = tokens[k]
        if tok.kind != "punct":
            continue
        if tok.text in OPEN:
            depth += 1
        elif tok.text in CLOSE:
            depth -= 1
        elif tok.text == "," and depth == 0:
            items.append((item_start, k))
            item_start = k + 1
    if item_start < close:
        items.append((item_start, close))
    return items


def attributed_ranges(
    tokens: list[Token], attr_re: re.Pattern
) -> tuple[list[tuple[int, int]], list[str]]:
    """Token ranges of the items an attribute matching `attr_re` precedes, and
    the names of such `mod x;` items, whose code is in another file."""
    ranges: list[tuple[int, int]] = []
    external_mods: list[str] = []
    i = 0
    n = len(tokens)
    while i < n:
        if not (tokens[i].text == "#" and i + 1 < n and tokens[i + 1].text == "["):
            i += 1
            continue
        end = matching(tokens, i + 1)
        attr = "".join(t.text for t in tokens[i + 2 : end])
        if not attr_re.match(attr):
            i = end + 1
            continue
        # Skip the item's other attributes, then the item.
        j = end + 1
        while j + 1 < n and tokens[j].text == "#" and tokens[j + 1].text == "[":
            j = matching(tokens, j + 1) + 1
        depth = 0
        while j < n:
            tok = tokens[j]
            if tok.kind == "punct":
                if tok.text in ("(", "["):
                    depth += 1
                elif tok.text in (")", "]"):
                    depth -= 1
                elif depth == 0 and tok.text == ";":
                    if tokens[j - 1].kind == "ident" and tokens[j - 2].text == "mod":
                        external_mods.append(tokens[j - 1].text)
                    break
                elif depth == 0 and tok.text == "{":
                    j = matching(tokens, j)
                    break
            j += 1
        ranges.append((i, j))
        i = end + 1
    return ranges, external_mods


@dataclass(frozen=True)
class Site:
    path: str
    line: int
    fbcode_only: bool = False

    def __str__(self) -> str:
        return f"{self.path}:{self.line}"


@dataclass(frozen=True)
class Read:
    """How a knob is read: its type and, for `get_as::<T>`, the integer type."""

    knob_type: str
    int_type: Optional[str] = None


@dataclass
class Knob:
    reads: list[tuple[Read, Site]] = field(default_factory=list)
    # Literals whose type the source does not determine.
    untyped: list[Site] = field(default_factory=list)

    def types(self) -> list[str]:
        return sorted({read.knob_type for read, _ in self.reads})

    def sites(self) -> list[Site]:
        return [site for _, site in self.reads] + self.untyped

    def fbcode_only(self) -> bool:
        sites = self.sites()
        return bool(sites) and all(site.fbcode_only for site in sites)


@dataclass
class Function:
    name: str
    params: list[str]
    has_self: bool
    body: tuple[int, int]


@dataclass(frozen=True)
class Wrapper:
    """A function that passes its parameter `index` to a knob read."""

    name: str
    index: int
    has_self: bool
    read: Read
    crate: str


@dataclass
class FileFacts:
    path: str
    crate: str
    tokens: list[Token]
    live: list[bool]
    fbcode: list[bool]
    functions: list[Function] = field(default_factory=list)
    # Constants holding a whole knob name: constant -> (knob, token index).
    consts: dict[str, tuple[str, int]] = field(default_factory=dict)
    used_names: set[str] = field(default_factory=set)
    # Token indexes of knob literals that a resolved read accounts for.
    typed_literals: set[int] = field(default_factory=set)
    dynamic_reads: set[Read] = field(default_factory=set)

    def site(self, index: int) -> Site:
        return Site(self.path, self.tokens[index].line, self.fbcode[index])

    def enclosing(self, index: int) -> Optional[Function]:
        best = None
        for function in self.functions:
            start, end = function.body
            if start <= index <= end and (best is None or start >= best.body[0]):
                best = function
        return best


@dataclass
class Scan:
    knobs: dict[str, Knob] = field(default_factory=dict)
    # Reads whose name is not a literal, a constant or a bound local.
    dynamic: list[tuple[Site, str]] = field(default_factory=list)
    templates: list[tuple[Site, str]] = field(default_factory=list)
    files: int = 0

    def knob(self, name: str) -> Knob:
        return self.knobs.setdefault(name, Knob())


def is_test_path(rel: Path) -> bool:
    return any(part in TEST_DIRS for part in rel.parts[:-1]) or bool(
        TEST_FILE_RE.match(rel.name)
    )


def is_fbcode_path(rel: Path) -> bool:
    return any(part in FBCODE_DIRS for part in rel.parts[:-1]) or rel.name in FBCODE_FILES


def crate_of(path: Path, root: Path) -> str:
    """The directory of the nearest Cargo.toml: constants resolve within it
    before they resolve by name across the tree."""
    for parent in path.parents:
        if (parent / "Cargo.toml").exists() or parent == root:
            return str(parent)
    return str(root)


def parse_functions(tokens: list[Token]) -> list[Function]:
    functions = []
    n = len(tokens)
    for i, tok in enumerate(tokens):
        if not (tok.kind == "ident" and tok.text == "fn" and i + 1 < n):
            continue
        if tokens[i + 1].kind != "ident":
            continue
        j = i + 2
        if j < n and tokens[j].text == "<":
            depth = 0
            while j < n:
                if tokens[j].text == "<":
                    depth += 1
                elif tokens[j].text == ">":
                    depth -= 1
                    if depth == 0:
                        break
                j += 1
            j += 1
        if j >= n or tokens[j].text != "(":
            continue
        close = matching(tokens, j)
        params = []
        has_self = False
        for start, end in split_args(tokens, j + 1, close):
            names = [t.text for t in tokens[start:end] if t.kind == "ident"]
            head = [t.text for t in tokens[start:end] if t.text not in ("&", "mut")]
            if head and head[0] == "self":
                has_self = True
            elif names:
                params.append(names[1] if names[0] == "mut" and len(names) > 1 else names[0])
        k = close + 1
        while k < n and tokens[k].text not in ("{", ";"):
            k += 1
        if k < n and tokens[k].text == "{":
            functions.append(
                Function(tokens[i + 1].text, params, has_self, (k, matching(tokens, k)))
            )
    return functions


def read_file(path: Path, root: Path, include_tests: bool) -> tuple[FileFacts, list[str], list[str]]:
    tokens = tokenize(path.read_text(errors="replace"))
    n = len(tokens)
    live = [True] * n
    test_mods: list[str] = []
    if not include_tests:
        ranges, test_mods = attributed_ranges(tokens, TEST_ATTR_RE)
        for start, end in ranges:
            for i in range(start, min(end + 1, n)):
                live[i] = False
    fbcode = [is_fbcode_path(path.relative_to(root))] * n
    ranges, fbcode_mods = attributed_ranges(tokens, FBCODE_ATTR_RE)
    for start, end in ranges:
        for i in range(start, min(end + 1, n)):
            fbcode[i] = True
    facts = FileFacts(str(path.relative_to(root)), crate_of(path, root), tokens, live, fbcode)
    facts.functions = parse_functions(tokens)

    in_use = False
    for i, tok in enumerate(tokens):
        if tok.kind == "ident" and tok.text == "use":
            in_use = True
        elif tok.text == ";":
            in_use = False
        elif in_use and tok.kind == "ident":
            facts.used_names.add(tok.text)
        # `const NAME: &str = "knobset:knob";` (also `static`, `&'static str`).
        if (
            live[i]
            and tok.kind == "ident"
            and tok.text in ("const", "static")
            and i + 1 < n
            and tokens[i + 1].kind == "ident"
        ):
            j = i + 2
            while j < n and tokens[j].text not in ("=", ";"):
                j += 1
            if (
                j + 2 < n
                and tokens[j].text == "="
                and tokens[j + 1].kind == "str"
                and tokens[j + 2].text == ";"
                and KNOB_NAME_RE.match(tokens[j + 1].text)
            ):
                facts.consts[tokens[i + 1].text] = (tokens[j + 1].text, j + 1)
    return facts, test_mods, fbcode_mods


def rust_files(root: Path, include_tests: bool) -> Iterable[Path]:
    for dirpath, dirnames, filenames in os.walk(root):
        dirnames[:] = sorted(d for d in dirnames if d not in ("target", ".git"))
        for name in sorted(filenames):
            if not name.endswith(".rs"):
                continue
            path = Path(dirpath) / name
            if include_tests or not is_test_path(path.relative_to(root)):
                yield path


def load_files(roots: list[Path], include_tests: bool, oss_only: bool) -> list[FileFacts]:
    files: list[FileFacts] = []
    for root in roots:
        skipped: set[Path] = set()
        fbcode_paths: set[Path] = set()
        pending = []
        for path in rust_files(root, include_tests):
            facts, test_mods, fbcode_mods = read_file(path, root, include_tests)
            pending.append((path, facts))
            for mods, paths in ((test_mods, skipped), (fbcode_mods, fbcode_paths)):
                for mod in mods:
                    paths.add(path.parent / f"{mod}.rs")
                    paths.add(path.parent / mod)
                    # `foo.rs` declares modules that live in `foo/`.
                    paths.add(path.parent / path.stem / f"{mod}.rs")
                    paths.add(path.parent / path.stem / mod)
        for path, facts in pending:
            ancestors = {path, *path.parents}
            if ancestors & skipped:
                continue
            if ancestors & fbcode_paths:
                facts.fbcode = [True] * len(facts.tokens)
            if oss_only:
                facts.live = [a and not b for a, b in zip(facts.live, facts.fbcode)]
            files.append(facts)
    return files


class Resolver:
    def __init__(self, files: list[FileFacts]):
        self.files = files
        self.result = Scan(files=len(files))
        self.by_crate: dict[tuple[str, str], str] = {}
        self.by_name: dict[str, set[str]] = {}
        self.typed_consts: set[str] = set()
        self.wrappers: dict[tuple[str, int, bool, Read], Wrapper] = {}
        self.pending: list[Wrapper] = []
        for facts in files:
            for const, (value, _) in facts.consts.items():
                self.by_crate[(facts.crate, const)] = value
                self.by_name.setdefault(const, set()).add(value)

    def const_value(self, facts: FileFacts, const: str) -> Optional[str]:
        if const in facts.consts:
            return facts.consts[const][0]
        if (facts.crate, const) in self.by_crate:
            return self.by_crate[(facts.crate, const)]
        values = self.by_name.get(const, set())
        return next(iter(values)) if len(values) == 1 else None

    def names_in(self, facts: FileFacts, start: int, end: int) -> Optional[list[str]]:
        """The knobs an expression can evaluate to, when every string in it is
        a knob name and it mentions at least one knob."""
        names = []
        literal_indexes = []
        tokens = facts.tokens
        for k in range(start, end):
            tok = tokens[k]
            if tok.kind == "str":
                if not KNOB_NAME_RE.match(tok.text):
                    return None
                names.append(tok.text)
                literal_indexes.append(k)
            elif tok.kind == "ident" and tok.text.isupper():
                value = self.const_value(facts, tok.text)
                if value is not None:
                    names.append(value)
        if not names:
            return None
        facts.typed_literals.update(literal_indexes)
        return names

    def resolve(self, facts: FileFacts, start: int, end: int, read: Read) -> Optional[list[str]]:
        """The knobs the name argument tokens[start:end] of a read can be."""
        tokens = facts.tokens
        arg = tokens[start:end]
        if len(arg) == 1 and arg[0].kind == "str":
            if KNOB_NAME_RE.match(arg[0].text):
                facts.typed_literals.add(start)
                return [arg[0].text]
            return None
        is_path = bool(arg) and all(
            t.kind == "ident" if i % 2 == 0 else t.text == "::" for i, t in enumerate(arg)
        )
        if not is_path:
            return self.names_in(facts, start, end)
        value = self.const_value(facts, arg[-1].text)
        if value is not None:
            return [value]
        if len(arg) != 1:
            return None
        local = arg[0].text
        function = facts.enclosing(start)
        if function is None:
            return None
        # `let local = <expression naming knobs>;` before the read.
        for k in range(start - 1, function.body[0], -1):
            if tokens[k].text != "let":
                continue
            j = k + 1
            if tokens[j].text == "mut":
                j += 1
            if tokens[j].text != local:
                continue
            while j < start and tokens[j].text not in ("=", ";"):
                j += 1
            if tokens[j].text != "=":
                return None
            stop = j + 1
            depth = 0
            while stop < start:
                text = tokens[stop].text
                if tokens[stop].kind == "punct":
                    if text in OPEN:
                        depth += 1
                    elif text in CLOSE:
                        depth -= 1
                    elif text == ";" and depth == 0:
                        break
                stop += 1
            return self.names_in(facts, j + 1, stop)
        if local in function.params:
            if function.name in READ_FUNCTIONS:
                # The facade's own forwarding functions: their callers are
                # read calls already.
                return []
            wrapper = Wrapper(
                function.name, function.params.index(local), function.has_self, read, facts.crate
            )
            key = (wrapper.name, wrapper.index, wrapper.has_self, read)
            if key not in self.wrappers:
                self.wrappers[key] = wrapper
                self.pending.append(wrapper)
            return []
        return None

    def record(self, facts: FileFacts, index: int, start: int, end: int, read: Read, what: str, report_dynamic: bool = True) -> None:
        names = self.resolve(facts, start, end, read)
        site = facts.site(index)
        if names is None:
            facts.dynamic_reads.add(read)
            if report_dynamic:
                arg = " ".join(t.text for t in facts.tokens[start:end])
                self.result.dynamic.append((site, f"{what}({arg}, ...)"))
            return
        for name in names:
            self.result.knob(name).reads.append((read, site))
        arg = facts.tokens[start:end]
        if len(arg) == 1 and arg[0].kind == "ident":
            self.typed_consts.add(arg[0].text)
        for tok in arg:
            if tok.kind == "ident" and tok.text.isupper():
                self.typed_consts.add(tok.text)

    def scan_read_calls(self) -> None:
        for facts in self.files:
            tokens = facts.tokens
            n = len(tokens)
            for i, tok in enumerate(tokens):
                if not (
                    facts.live[i]
                    and tok.kind == "ident"
                    and tok.text in READ_OWNERS
                    and i + 3 < n
                    and tokens[i + 1].text == "::"
                    and tokens[i + 2].text in READ_FUNCTIONS
                ):
                    continue
                function = tokens[i + 2].text
                int_type = None
                j = i + 3
                if tokens[j].text == "::" and j + 1 < n and tokens[j + 1].text == "<":
                    close = j + 1
                    depth = 0
                    while close < n:
                        if tokens[close].text == "<":
                            depth += 1
                        elif tokens[close].text == ">":
                            depth -= 1
                            if depth == 0:
                                break
                        close += 1
                    if close == j + 3:
                        int_type = tokens[j + 2].text
                    j = close + 1
                if j >= n or tokens[j].text != "(":
                    continue
                args = call_args(tokens, j)
                if not args:
                    continue
                read = Read(READ_FUNCTIONS[function], int_type)
                self.record(facts, i, args[0][0], args[0][1], read, f"{tok.text}::{function}")

    def scan_wrapper_calls(self) -> None:
        while self.pending:
            wrapper = self.pending.pop()
            for facts in self.files:
                tokens = facts.tokens
                n = len(tokens)
                for i, tok in enumerate(tokens):
                    if not (
                        facts.live[i]
                        and tok.kind == "ident"
                        and tok.text == wrapper.name
                        and i + 1 < n
                        and tokens[i + 1].text == "("
                        and i > 0
                        and tokens[i - 1].text != "fn"
                    ):
                        continue
                    before = tokens[i - 1].text
                    index = wrapper.index
                    if wrapper.has_self:
                        if before == "::":
                            index += 1
                        elif before != ".":
                            continue
                    elif before == ".":
                        continue
                    args = call_args(tokens, i + 1)
                    if index >= len(args):
                        continue
                    # Elsewhere, an unresolved argument is more likely a call
                    # of another function with this name.
                    ours = facts.crate == wrapper.crate or (
                        not wrapper.has_self
                        and (before == "::" or wrapper.name in facts.used_names)
                    )
                    self.record(
                        facts, i, args[index][0], args[index][1], wrapper.read, wrapper.name, ours
                    )

    def scan_literals(self) -> None:
        # A knob name that no resolved read accounts for takes the type of
        # its file's unresolved reads, when they all agree.
        for facts in self.files:
            guess = next(iter(facts.dynamic_reads)) if len(facts.dynamic_reads) == 1 else None
            const_indexes = {
                index: const for const, (_, index) in facts.consts.items()
            }
            for i, tok in enumerate(facts.tokens):
                if tok.kind != "str" or not facts.live[i]:
                    continue
                site = facts.site(i)
                if KNOB_TEMPLATE_RE.match(tok.text):
                    self.result.templates.append((site, tok.text))
                if not KNOB_NAME_RE.match(tok.text) or i in facts.typed_literals:
                    continue
                knob = self.result.knob(tok.text)
                if i in const_indexes and const_indexes[i] in self.typed_consts:
                    continue
                if guess is not None:
                    knob.reads.append((Read(guess.knob_type), site))
                else:
                    knob.untyped.append(site)


def scan(roots: list[Path], include_tests: bool = False, oss_only: bool = False) -> Scan:
    resolver = Resolver(load_files(roots, include_tests, oss_only))
    resolver.scan_read_calls()
    resolver.scan_wrapper_calls()
    resolver.scan_literals()
    return resolver.result


def load_knobs(path: Path) -> tuple[dict[str, object], list[str]]:
    """Knob name -> value, and the problems of the file itself."""
    problems: list[str] = []

    def no_duplicates(pairs):
        keys = [k for k, _ in pairs]
        for key in sorted({k for k in keys if keys.count(k) > 1}):
            problems.append(f"{key} appears more than once")
        return dict(pairs)

    data = json.loads(path.read_text(), object_pairs_hook=no_duplicates)
    for key in data:
        if key not in ("bools", "ints"):
            problems.append(f"unknown top-level key {key!r} (expected bools, ints)")
    knobs: dict[str, object] = {}
    for section, python_type in (("bools", bool), ("ints", int)):
        for name, value in data.get(section, {}).items():
            if type(value) is not python_type:
                problems.append(f"{name}: {value!r} in {section!r} is not {python_type.__name__}")
            if not KNOB_NAME_RE.match(name):
                problems.append(f"{name}: not a knob name (knobset/path:knob)")
            if name in knobs:
                problems.append(f"{name}: in both bools and ints")
            knobs[name] = value
    return knobs, problems


def knob_type(value: object) -> str:
    return "bool" if type(value) is bool else "int"


def load_review(path: Optional[Path]) -> tuple[dict[str, str], dict[str, dict]]:
    """Reviewed dynamic reads (file -> reason) and value constraints."""
    if path is None:
        return {}, {}
    data = json.loads(path.read_text())
    return dict(data.get("dynamic_reads", {})), dict(data.get("constraints", {}))


@dataclass
class Report:
    missing: dict[str, Knob] = field(default_factory=dict)
    wrong_type: dict[str, Knob] = field(default_factory=dict)
    out_of_range: dict[str, tuple[str, Knob]] = field(default_factory=dict)
    conflicting: dict[str, Knob] = field(default_factory=dict)
    unreviewed_dynamic: list[tuple[Site, str]] = field(default_factory=list)
    templates: list[tuple[Site, str]] = field(default_factory=list)
    untyped: dict[str, Knob] = field(default_factory=dict)
    unused: list[str] = field(default_factory=list)
    file_problems: list[str] = field(default_factory=list)
    stale_allow: list[str] = field(default_factory=list)
    constraint_failures: list[str] = field(default_factory=list)
    baseline_failures: list[str] = field(default_factory=list)

    def failed(self) -> bool:
        return bool(
            self.missing
            or self.wrong_type
            or self.out_of_range
            or self.constraint_failures
            or self.baseline_failures
            or self.conflicting
            or self.unreviewed_dynamic
            or self.templates
            or self.file_problems
            or self.stale_allow
        )


def check_constraints(knobs: dict[str, object], constraints: dict[str, dict]) -> list[str]:
    failures = []
    for name, rule in sorted(constraints.items()):
        why = rule.get("why", "")
        if name not in knobs:
            failures.append(f"{name}: has a constraint but is not in the knob file")
            continue
        value = knobs[name]
        if "min" in rule and value < rule["min"]:
            failures.append(f"{name}: {value} is below {rule['min']} ({why})")
        if "max" in rule and value > rule["max"]:
            failures.append(f"{name}: {value} is above {rule['max']} ({why})")
        if "one_of" in rule and value not in rule["one_of"]:
            failures.append(f"{name}: {value} is not one of {rule['one_of']} ({why})")
    return failures


def check_baseline(knobs: dict[str, object], baseline: dict[str, object]) -> list[str]:
    failures = []
    for name, value in sorted(baseline.items()):
        if name not in knobs:
            failures.append(f"{name}: in the baseline ({knob_type(value)}) but not in the knob file")
        elif knob_type(knobs[name]) != knob_type(value):
            failures.append(
                f"{name}: {knob_type(knobs[name])} here but {knob_type(value)} in the baseline"
            )
    return failures


def check(found: Scan, knobs: dict[str, object], allow: dict[str, str]) -> Report:
    report = Report()
    for name, knob in sorted(found.knobs.items()):
        types = knob.types()
        if len(types) > 1:
            report.conflicting[name] = knob
        if name not in knobs:
            report.missing[name] = knob
            continue
        value = knobs[name]
        if not types:
            report.untyped[name] = knob
        elif knob_type(value) not in types:
            report.wrong_type[name] = knob
        elif type(value) is int:
            for read, _ in knob.reads:
                low, high = INT_RANGES.get(read.int_type or "i64", INT_RANGES["i64"])
                if not low <= value <= high:
                    report.out_of_range[name] = (read.int_type or "i64", knob)
    dynamic_files = {site.path for site, _ in found.dynamic} | {
        site.path for site, _ in found.templates
    }
    report.unreviewed_dynamic = [d for d in found.dynamic if d[0].path not in allow]
    report.templates = [t for t in found.templates if t[0].path not in allow]
    report.stale_allow = sorted(set(allow) - dynamic_files)
    report.unused = sorted(set(knobs) - set(found.knobs))
    return report


def sites(entries: list[Site], limit: int = 3) -> str:
    shown = ", ".join(str(s) for s in entries[:limit])
    return shown + (f" (+{len(entries) - limit} more)" if len(entries) > limit else "")


def print_report(report: Report, found: Scan, knobs: dict[str, object], verbose: bool) -> None:
    out = print
    out(
        f"scanned {found.files} files: {len(found.knobs)} knobs read, "
        f"{len(knobs)} in the knob file"
    )
    for problem in report.file_problems:
        out(f"KNOB FILE: {problem}")
    if report.missing:
        out(f"\nMISSING from the knob file ({len(report.missing)}): reading these panics")
        for name, knob in report.missing.items():
            kind = "/".join(knob.types()) or "type unknown"
            note = ", Meta-internal builds only" if knob.fbcode_only() else ""
            out(f"  {name} ({kind}{note})  {sites(knob.sites())}")
    if report.wrong_type:
        out(f"\nWRONG TYPE in the knob file ({len(report.wrong_type)}): reading these panics")
        for name, knob in report.wrong_type.items():
            out(
                f"  {name}: file has {knob_type(knobs[name])}, read as "
                f"{'/'.join(knob.types())}  {sites(knob.sites())}"
            )
    if report.out_of_range:
        out(f"\nOUT OF RANGE for the type it is read as ({len(report.out_of_range)}): reading these panics")
        for name, (int_type, knob) in report.out_of_range.items():
            out(f"  {name}: {knobs[name]} does not fit {int_type}  {sites(knob.sites())}")
    if report.conflicting:
        out(f"\nREAD AS BOTH bool and int ({len(report.conflicting)}): no file satisfies both")
        for name, knob in report.conflicting.items():
            out(f"  {name}  {sites(knob.sites())}")
    if report.unreviewed_dynamic:
        out(
            f"\nUNRESOLVED reads ({len(report.unreviewed_dynamic)}): the name is not a literal, "
            "a constant or a local bound to\nliterals; list the file under dynamic_reads in the "
            "--review file once its names are known to be in the knob file"
        )
        for site, call in report.unreviewed_dynamic:
            out(f"  {site}  {call}")
    if report.templates:
        out(f"\nKNOB NAMES BUILT AT RUN TIME ({len(report.templates)}):")
        for site, text in report.templates:
            out(f'  {site}  "{text}"')
    if report.stale_allow:
        out("\nSTALE dynamic_reads entries (no unresolved read in the file):")
        for path in report.stale_allow:
            out(f"  {path}")
    if report.constraint_failures:
        out(f"\nCONSTRAINTS not met ({len(report.constraint_failures)}):")
        for failure in report.constraint_failures:
            out(f"  {failure}")
    if report.baseline_failures:
        out(f"\nNOT A SUPERSET of the baseline ({len(report.baseline_failures)}):")
        for failure in report.baseline_failures:
            out(f"  {failure}")
    if verbose and report.untyped:
        out(f"\ntype not determined by the source ({len(report.untyped)}): presence checked only")
        for name, knob in report.untyped.items():
            out(f"  {name} (file: {knob_type(knobs[name])})  {sites(knob.sites())}")
    if verbose and report.unused:
        out(f"\nin the knob file but not read by the scanned source ({len(report.unused)}):")
        for name in report.unused:
            out(f"  {name}")
    out("\nFAILED" if report.failed() else "\nOK")


def main(argv: Optional[list[str]] = None) -> int:
    here = Path(__file__).resolve().parent
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument(
        "--knobs",
        type=Path,
        default=here / "just_knobs.json",
        help="the knob file to check (default: %(default)s)",
    )
    parser.add_argument(
        "--source",
        type=Path,
        action="append",
        help="a source tree to scan; repeat for trees of dependencies that read "
        "knobs (default: the Mononoke source this script sits in)",
    )
    parser.add_argument(
        "--review",
        type=Path,
        default=here / "knob_review.json",
        help="reviewed dynamic reads and value constraints (default: %(default)s)",
    )
    parser.add_argument(
        "--baseline",
        type=Path,
        help="a knob file whose knobs must all be in --knobs with the same type",
    )
    parser.add_argument(
        "--diff",
        action="store_true",
        help="print how --knobs differs from --baseline, and exit",
    )
    parser.add_argument("--include-tests", action="store_true", help="scan test code too")
    parser.add_argument(
        "--oss-only",
        action="store_true",
        help="skip code compiled only into Meta-internal builds",
    )
    parser.add_argument("--json", action="store_true", help="print the result as JSON")
    parser.add_argument("-v", "--verbose", action="store_true")
    args = parser.parse_args(argv)

    knobs, file_problems = load_knobs(args.knobs)
    baseline = load_knobs(args.baseline)[0] if args.baseline else {}
    if args.diff:
        if not args.baseline:
            parser.error("--diff needs --baseline")
        for name in sorted(set(knobs) | set(baseline)):
            if name not in baseline:
                print(f"added    {name} = {json.dumps(knobs[name])}")
            elif name not in knobs:
                print(f"removed  {name} (was {json.dumps(baseline[name])})")
            elif knobs[name] != baseline[name]:
                print(f"changed  {name}: {json.dumps(baseline[name])} -> {json.dumps(knobs[name])}")
        return 0

    roots = args.source or [here.parent.parent]
    found = scan([root.resolve() for root in roots], args.include_tests, args.oss_only)
    allow, constraints = load_review(args.review if args.review.exists() else None)
    report = check(found, knobs, allow)
    report.file_problems = file_problems
    report.constraint_failures = check_constraints(knobs, constraints)
    report.baseline_failures = check_baseline(knobs, baseline)

    if args.json:
        json.dump(
            {
                "ok": not report.failed(),
                "read": {name: knob.types() for name, knob in sorted(found.knobs.items())},
                "missing": {
                    name: {"types": knob.types(), "internal_builds_only": knob.fbcode_only()}
                    for name, knob in report.missing.items()
                },
                "wrong_type": {
                    name: {"file": knob_type(knobs[name]), "read_as": knob.types()}
                    for name, knob in report.wrong_type.items()
                },
                "out_of_range": {
                    name: {"value": knobs[name], "read_as": int_type}
                    for name, (int_type, _) in report.out_of_range.items()
                },
                "conflicting": sorted(report.conflicting),
                "unresolved_reads": [
                    {"site": str(site), "call": call} for site, call in report.unreviewed_dynamic
                ],
                "runtime_names": [
                    {"site": str(site), "literal": text} for site, text in report.templates
                ],
                "type_unverified": sorted(report.untyped),
                "unused": report.unused,
                "file_problems": report.file_problems,
                "constraint_failures": report.constraint_failures,
                "baseline_failures": report.baseline_failures,
            },
            sys.stdout,
            indent=2,
        )
        print()
    else:
        print_report(report, found, knobs, args.verbose)
    return 1 if report.failed() else 0


if __name__ == "__main__":
    sys.exit(main())
