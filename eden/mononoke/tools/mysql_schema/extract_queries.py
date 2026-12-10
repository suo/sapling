#!/usr/bin/env python3
# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License version 2.

"""Extract the SQL queries declared with `mononoke_queries!` / `queries!`.

Prints a JSON list with one object per query: the file and line, the query
name and kind, its parameters, and the MySQL and SQLite query text. The MySQL
text is what the server sends to MySQL once `{placeholders}` are filled in.

    extract_queries.py [--root eden/mononoke] [--include-tests] > queries.json
"""

import argparse
import json
import os
import re
import subprocess
import sys

MACRO_RE = re.compile(r"\b(mononoke_queries|queries)\s*!\s*([\{\(\[])")
# `#[cfg(fbcode_build)]` right before an item, comments in between allowed.
FBCODE_ONLY_RE = re.compile(r"#\[cfg\(fbcode_build\)\]\s*(?://[^\n]*\s*)*\Z")
CLOSERS = {"{": "}", "(": ")", "[": "]"}


class Tok:
    __slots__ = ("kind", "val", "pos")

    def __init__(self, kind, val, pos):
        self.kind = kind  # "str", "id", "p"
        self.val = val
        self.pos = pos

    def __repr__(self):
        return f"{self.kind}:{self.val!r}"


def unescape(body):
    """Decode the body of a normal Rust string literal."""
    out = []
    i = 0
    n = len(body)
    while i < n:
        c = body[i]
        if c != "\\":
            out.append(c)
            i += 1
            continue
        i += 1
        c = body[i]
        if c == "\n":
            # Line continuation: skip the newline and leading whitespace.
            i += 1
            while i < n and body[i] in " \t\n\r":
                i += 1
            continue
        simple = {"n": "\n", "t": "\t", "r": "\r", "0": "\0", "\\": "\\", '"': '"', "'": "'"}
        if c in simple:
            out.append(simple[c])
            i += 1
        elif c == "x":
            out.append(chr(int(body[i + 1 : i + 3], 16)))
            i += 3
        elif c == "u":
            end = body.index("}", i)
            out.append(chr(int(body[i + 2 : end], 16)))
            i = end + 1
        else:
            raise ValueError(f"unknown escape \\{c}")
    return "".join(out)


def lex(src, start, end=None):
    """Tokenise Rust source from `start`, skipping comments."""
    i = start
    n = len(src) if end is None else end
    while i < n:
        c = src[i]
        if c.isspace():
            i += 1
        elif src.startswith("//", i):
            j = src.find("\n", i)
            i = n if j < 0 else j
        elif src.startswith("/*", i):
            depth = 1
            i += 2
            while depth and i < n:
                if src.startswith("/*", i):
                    depth += 1
                    i += 2
                elif src.startswith("*/", i):
                    depth -= 1
                    i += 2
                else:
                    i += 1
        elif c == '"':
            j = i + 1
            while src[j] != '"':
                j += 2 if src[j] == "\\" else 1
            yield Tok("str", unescape(src[i + 1 : j]), i)
            i = j + 1
        elif c == "r" and re.match(r'r#*"', src[i:]):
            m = re.match(r'r(#*)"', src[i:])
            close = '"' + m.group(1)
            j = src.index(close, i + len(m.group(0)))
            yield Tok("str", src[i + len(m.group(0)) : j], i)
            i = j + len(close)
        elif c == "r" and re.match(r"r#[A-Za-z_]", src[i:]):
            # Raw identifier: `r#gen` names the placeholder `{gen}`.
            m = re.match(r"r#([A-Za-z0-9_]+)", src[i:])
            yield Tok("id", m.group(1), i)
            i += len(m.group(0))
        elif c == "'":
            m = re.match(r"'(\\.|[^\\'])'", src[i:])
            if m:
                yield Tok("p", m.group(0), i)
                i += len(m.group(0))
            else:
                m = re.match(r"'[A-Za-z_][A-Za-z0-9_]*", src[i:])
                yield Tok("id", m.group(0), i)
                i += len(m.group(0))
        elif c.isalnum() or c == "_":
            m = re.match(r"[A-Za-z0-9_]+", src[i:])
            yield Tok("id", m.group(0), i)
            i += len(m.group(0))
        else:
            yield Tok("p", c, i)
            i += 1


TEST_MOD_RE = re.compile(r"#\[cfg\(test\)\]\s*(?:pub(?:\([^)]*\))?\s+)?mod\s+\w+\s*\{")


def test_module_ranges(src):
    """Byte ranges of inline `#[cfg(test)] mod name { ... }` blocks."""
    ranges = []
    for m in TEST_MOD_RE.finditer(src):
        depth = 0
        end = len(src)
        for tok in lex(src, m.end() - 1):
            if tok.kind == "p" and tok.val == "{":
                depth += 1
            elif tok.kind == "p" and tok.val == "}":
                depth -= 1
                if depth == 0:
                    end = tok.pos
                    break
        ranges.append((m.start(), end))
    return ranges


def macro_bodies(src, include_tests):
    """Yield (macro name, body tokens) for every query macro invocation."""
    skip = [] if include_tests else test_module_ranges(src)
    for m in MACRO_RE.finditer(src):
        if any(start <= m.start() < end for start, end in skip):
            continue
        # Skip `macro_rules! queries` definitions and paths like `$crate::queries!`
        # inside macro definitions.
        line_start = src.rfind("\n", 0, m.start()) + 1
        prefix = src[line_start : m.start()]
        if "macro_rules" in prefix or "$" in prefix or prefix.lstrip().startswith("//"):
            continue
        # Not part of the open-source build.
        if FBCODE_ONLY_RE.search(src[:line_start]):
            continue
        opener = m.group(2)
        toks = []
        depth = 0
        for tok in lex(src, m.end() - 1):
            if tok.kind == "p" and tok.val in "{([":
                depth += 1
            elif tok.kind == "p" and tok.val in "})]":
                depth -= 1
                if depth == 0:
                    break
            toks.append(tok)
        yield m.group(1), toks[1:]


def split_group(toks, i):
    """`toks[i]` opens a group; return (inner tokens, index after the closer)."""
    depth = 0
    j = i
    while True:
        t = toks[j]
        if t.kind == "p" and t.val in "{([":
            depth += 1
        elif t.kind == "p" and t.val in "})]":
            depth -= 1
            if depth == 0:
                return toks[i + 1 : j], j + 1
        j += 1


def text(toks):
    out = []
    for t in toks:
        if t.kind == "str":
            out.append(json.dumps(t.val))
        else:
            out.append(t.val)
    s = " ".join(out)
    s = re.sub(r"\s*([<>:,&\(\)\[\]])\s*", r"\1", s)
    s = s.replace(",", ", ").replace(":", ": ").replace(": : ", "::")
    return s.strip()


def split_commas(toks):
    """Split on commas that are not nested in brackets or generics."""
    parts, cur = [], []
    depth = angle = 0
    for t in toks:
        if t.kind == "p":
            if t.val in "{([":
                depth += 1
            elif t.val in "})]":
                depth -= 1
            elif t.val == "<":
                angle += 1
            elif t.val == ">" and angle:
                angle -= 1
            elif t.val == "," and depth == 0 and angle == 0:
                parts.append(cur)
                cur = []
                continue
        cur.append(t)
    if cur:
        parts.append(cur)
    return parts


def parse_named(toks):
    """`name: Type` -> (name, type text)."""
    assert toks[1].kind == "p" and toks[1].val == ":", toks
    return toks[0].val, text(toks[2:])


def parse_params(toks):
    params = []
    # `>list`, `>tuple_list` and `>union_list` parameters are not comma separated.
    segments = []
    cur = []
    angle = 0
    i = 0
    while i < len(toks):
        t = toks[i]
        if t.kind == "p" and t.val == "<":
            angle += 1
        elif t.kind == "p" and t.val == ">":
            if angle:
                angle -= 1
            else:
                segments.append(cur)
                cur = [t]
                i += 1
                continue
        cur.append(t)
        i += 1
    segments.append(cur)

    for seg in segments:
        if not seg:
            continue
        if seg[0].kind == "p" and seg[0].val == ">":
            kind = seg[1].val
            body = seg[2:]
            while body and body[-1].kind == "p" and body[-1].val == ",":
                body = body[:-1]
            name = body[0].val
            if kind == "tuple_list":
                inner, _ = split_group(body, 2)
                cols = [parse_named(p) for p in split_commas(inner)]
                params.append(
                    {"kind": kind, "name": name, "columns": [{"name": n, "type": ty} for n, ty in cols]}
                )
            else:
                params.append({"kind": kind, "name": name, "type": text(body[2:])})
            continue
        for part in split_commas(seg):
            if not part:
                continue
            name = part[0].val
            if name == "values":
                inner, _ = split_group(part, 2)
                cols = [parse_named(p) for p in split_commas(inner)]
                params.append(
                    {"kind": "values", "name": "values", "columns": [{"name": n, "type": ty} for n, ty in cols]}
                )
            else:
                n, ty = parse_named(part)
                params.append({"kind": "scalar", "name": n, "type": ty})
    return params


LOCAL_MACRO_RE = re.compile(r"\bmacro_rules\s*!\s*([A-Za-z0-9_]+)\s*\{")


def local_string_macros(src):
    """Find `macro_rules! name { ($arg:literal) => { concat!(...) } }` helpers.

    Returns {name: [piece, ...]} where a piece is a string or None for the
    argument.
    """
    macros = {}
    for m in LOCAL_MACRO_RE.finditer(src):
        toks = []
        depth = 0
        for tok in lex(src, m.end() - 1):
            if tok.kind == "p" and tok.val in "{([":
                depth += 1
            elif tok.kind == "p" and tok.val in "})]":
                depth -= 1
                if depth == 0:
                    break
            toks.append(tok)
        toks = toks[1:]
        try:
            pattern, i = split_group(toks, 0)
            if [t.val for t in pattern[:1]] != ["$"] or pattern[-1].val != "literal":
                continue
            assert toks[i].val == "=" and toks[i + 1].val == ">"
            body, _ = split_group(toks, i + 2)
            assert body[0].val == "concat" and body[1].val == "!"
            inner, _ = split_group(body, 2)
        except (AssertionError, IndexError):
            continue
        pieces = []
        j = 0
        while j < len(inner):
            t = inner[j]
            if t.kind == "str":
                pieces.append(t.val)
            elif t.kind == "p" and t.val == "$":
                pieces.append(None)
                j += 1
            j += 1
        macros[m.group(1)] = pieces
    return macros


def parse_sql_expr(toks, macros):
    """A query expression: string literal(s), `concat!(...)` or a local helper macro."""
    if all(t.kind == "str" for t in toks):
        return "".join(t.val for t in toks), None
    if len(toks) > 3 and toks[1].kind == "p" and toks[1].val == "!":
        inner, _ = split_group(toks, 2)
        strs = [t for t in inner if not (t.kind == "p" and t.val == ",")]
        if all(t.kind == "str" for t in strs):
            arg = "".join(t.val for t in strs)
            if toks[0].val == "concat":
                return arg, None
            if toks[0].val in macros:
                return "".join(arg if p is None else p for p in macros[toks[0].val]), None
    return None, text(toks)


def parse_body(toks, macros):
    """Returns (mysql sql, sqlite sql, unparsed expression)."""
    if toks and toks[0].kind == "id" and toks[0].val == "mysql" and toks[1].val == "(":
        mysql_toks, i = split_group(toks, 1)
        assert toks[i].val == "sqlite", toks[i:]
        sqlite_toks, _ = split_group(toks, i + 1)
        mysql, raw1 = parse_sql_expr(mysql_toks, macros)
        sqlite, raw2 = parse_sql_expr(sqlite_toks, macros)
        return mysql, sqlite, raw1 or raw2
    sql, raw = parse_sql_expr(toks, macros)
    return sql, sql, raw


def parse_entries(toks, src, path, macro, macros):
    i = 0
    n = len(toks)
    while i < n:
        start = toks[i]
        if toks[i].val == "pub":
            i += 1
            if toks[i].kind == "p" and toks[i].val == "(":
                _, i = split_group(toks, i)
        cacheable = False
        if toks[i].val == "cacheable":
            cacheable = True
            i += 1
        kind = toks[i].val
        assert kind in ("read", "write"), (path, toks[i : i + 5])
        name = toks[i + 1].val
        param_toks, i = split_group(toks, i + 2)
        rtypes = None
        if toks[i].kind == "p" and toks[i].val == "-":
            assert toks[i + 1].val == ">"
            rtoks, i = split_group(toks, i + 2)
            rtypes = [text(p) for p in split_commas(rtoks)]
        body, i = split_group(toks, i)
        qtype = None
        if kind == "write":
            qtype = body[0].val
            assert body[1].val == ",", body[:3]
            body = body[2:]
        mysql, sqlite, raw = parse_body(body, macros)
        yield {
            "file": path,
            "line": src.count("\n", 0, start.pos) + 1,
            "macro": macro,
            "name": name,
            "kind": kind,
            "cacheable": cacheable,
            "write_type": qtype,
            "params": parse_params(param_toks),
            "returns": rtypes,
            "mysql": mysql,
            "sqlite": sqlite,
            "variants_differ": mysql != sqlite,
            "unparsed": raw,
        }


def is_test_path(path):
    parts = path.split("/")
    return (
        "test" in parts
        or "tests" in parts
        or parts[-1] in ("tests.rs", "test.rs")
        or parts[-1].endswith("_test.rs")
        or parts[-1].endswith("_tests.rs")
    )


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    here = os.path.dirname(os.path.abspath(__file__))
    ap.add_argument("--root", default=os.path.normpath(os.path.join(here, "..", "..")))
    ap.add_argument("--include-tests", action="store_true", help="also scan test sources")
    args = ap.parse_args()

    files = subprocess.run(
        ["git", "ls-files", "*.rs"], cwd=args.root, check=True, capture_output=True, text=True
    ).stdout.split()
    out = []
    for path in sorted(files):
        if not args.include_tests and is_test_path(path):
            continue
        with open(os.path.join(args.root, path), encoding="utf-8") as f:
            src = f.read()
        if "queries!" not in src:
            continue
        macros = local_string_macros(src)
        for macro, toks in macro_bodies(src, args.include_tests):
            try:
                out.extend(parse_entries(toks, src, path, macro, macros))
            except Exception as e:  # report and continue: a parse gap must be visible
                print(f"{path}: failed to parse a {macro}! block: {e!r}", file=sys.stderr)
                raise
    json.dump(out, sys.stdout, indent=1)
    print()


if __name__ == "__main__":
    main()
