#!/usr/bin/env python3
# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License version 2.

"""Run the MySQL text of every query against a MySQL server.

Each query declared with `mononoke_queries!` is rendered with placeholder
values of the right type and executed inside a transaction that is rolled
back, against the database of the group its tables belong to. A query the
server rejects (syntax, unknown table, column or index, unsupported feature)
fails the check; warnings such as deprecations are reported.

    check_queries.py [connection options] [--json out.json] GROUP=DATABASE ...

The databases must have the schema applied (see migrate.py). Known rejects are
listed in known_query_failures.txt; the check fails on any other reject, and
on a listed query that is now accepted.

It also fails for a query with a list parameter that could reach the server
with an empty list unnoticed (see empty_lists.py), and for an `INSERT IGNORE`
whose values could not be checked against the column widths (see
insert_ignore.py).
"""

import argparse
import json
import os
import re
import subprocess
import sys

import empty_lists
import insert_ignore
import schema_lib

KNOWN_FAILURES = os.path.join(schema_lib.HERE, "known_query_failures.txt")

INT_TYPES = {
    "RepositoryId", "Timestamp", "BubbleId", "RowId", "Globalrev", "Svnrev", "P4ChangelistId",
    "MultiplexId", "u8", "u16", "u32", "u64", "usize", "i8", "i16", "i32", "i64", "bool",
    "ChunkingMethod", "ExpiryStatus", "BookmarkUpdateLogId", "Generation", "DerivableTypeId",
}  # fmt: skip
HASH20_TYPES = {"HgChangesetId", "HgFileNodeId", "HgManifestId", "GitSha1", "CloudChangesetId", "HgNodeHash"}
HASH32_TYPES = {
    "ChangesetId", "Blake2", "PathHashBytes", "ManifestUnodeId", "FileUnodeId", "RestrictedManifestId",
    "ContentId", "DerivedValue",
}  # fmt: skip
DML_RE = re.compile(r"\s*(SELECT|INSERT|UPDATE|DELETE|REPLACE|WITH)\b", re.I)
BYTES_TYPES = {"Vec<u8>", "&[u8]", "[u8]", "Binary<'_>", "Bytes", "PathBytes"}


def literal(ty, name=""):
    """A SQL literal of the kind the client renders for a Rust value of type `ty`."""
    ty = ty.strip()
    m = re.fullmatch(r"Option<(.*)>", ty)
    if m:
        ty = m.group(1).strip()
    ty = ty.lstrip("&").strip()
    ty = re.sub(r"^'\w+\s+", "", ty)
    base = ty.split("::")[-1]
    if base in INT_TYPES:
        return "1"
    if base in HASH20_TYPES:
        return "0x" + "F1" * 20
    if base in HASH32_TYPES:
        return "0x" + "F2" * 32
    if ty in BYTES_TYPES or base in BYTES_TYPES:
        # Path hashes and similar are 32 bytes or shorter.
        return "0x" + "F3" * (20 if "hg" in name or "node" in name else 32)
    return "'x'"


def render(query):
    """Fill the placeholders of a query's MySQL text. Returns (sql, unknown types)."""
    sql = query["mysql"]
    subst = {"insert_or_ignore": "INSERT IGNORE"}
    union_list = None
    for p in query["params"]:
        kind = p["kind"]
        if kind == "values":
            subst["values"] = "(" + ", ".join(literal(c["type"], c["name"]) for c in p["columns"]) + ")"
        elif kind == "tuple_list":
            row = "(" + ", ".join(literal(c["type"], c["name"]) for c in p["columns"]) + ")"
            subst[p["name"]] = f"({row}, {row})"
        elif kind == "list":
            v = literal(p["type"], p["name"])
            subst[p["name"]] = f"({v}, {v})"
        elif kind == "union_list":
            subst[p["name"]] = literal(p["type"], p["name"])
            union_list = p["name"]
        else:
            subst[p["name"]] = literal(p["type"], p["name"])

    def repl(m):
        if m.group(0) == "{{":
            return "{"
        if m.group(0) == "}}":
            return "}"
        return subst[m.group(1)]

    out = re.sub(r"\{\{|\}\}|\{(\w+)\}", repl, sql)
    if union_list:
        out = f"{out} UNION ALL {out}"
    return out


def referenced_tables(sql, all_tables):
    words = set(re.findall(r"[A-Za-z_][A-Za-z0-9_]*", sql))
    found = set()
    for m in re.finditer(
        r"\b(?:FROM|JOIN|INTO|UPDATE|TABLE)\s+`?([A-Za-z_][A-Za-z0-9_]*)`?", sql, re.I
    ):
        if m.group(1) in all_tables:
            found.add(m.group(1))
    return found, words


def crate_groups(schema_files):
    """{crate directory (relative): {group, ...}} from where the schema files live."""
    out = {}
    for f in schema_files:
        crate = os.path.dirname(os.path.dirname(f.relpath))
        out.setdefault(crate, set()).add(f.database)
    return out


def pick_group(query, sql, tables_by_group, crates):
    all_tables = set().union(*tables_by_group.values())
    tables, _ = referenced_tables(sql, all_tables)
    candidates = [g for g, ts in tables_by_group.items() if tables and tables <= ts]
    path = query["file"]
    own = set()
    best = -1
    for crate, groups in crates.items():
        if path.startswith(crate + "/") and len(crate) > best:
            best = len(crate)
            own = groups
    preferred = [g for g in candidates if g in own]
    if len(preferred) == 1:
        return preferred, tables
    if not tables and len(own) == 1:
        return list(own), tables
    # Two databases define a table of this name: the caller tries each.
    return sorted(candidates), tables


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    schema_lib.add_connection_args(ap)
    ap.add_argument("--json", help="write per-query results to this file")
    ap.add_argument("--queries", help="output of extract_queries.py (default: run it)")
    ap.add_argument("targets", nargs="+", metavar="GROUP=DATABASE")
    args = ap.parse_args()

    import pymysql

    databases = dict(t.split("=", 1) for t in args.targets)
    if args.queries:
        with open(args.queries) as f:
            queries = json.load(f)
    else:
        out = subprocess.run(
            [sys.executable, os.path.join(schema_lib.HERE, "extract_queries.py")],
            check=True,
            capture_output=True,
            text=True,
        ).stdout
        queries = json.loads(out)

    schema_files = schema_lib.load_schema_files()
    tables_by_group = {}
    for f in schema_files:
        tables_by_group.setdefault(f.database, set()).update(schema_lib.created_tables(f.statements()))
    crates = crate_groups(schema_files)

    known = {}
    if os.path.exists(KNOWN_FAILURES):
        with open(KNOWN_FAILURES) as f:
            for line in f:
                line = line.split("#", 1)[0].strip()
                if line:
                    key, _, errno = line.partition(" ")
                    known[key] = int(errno)

    conn = schema_lib.connect(args, autocommit=False)
    results = []
    counts = {"ok": 0, "warning": 0, "rejected": 0, "skipped": 0}
    unexpected = []
    seen_known = set()
    with conn.cursor() as cur:
        for q in queries:
            key = f"{q['file']}:{q['name']}"
            res = {"file": q["file"], "line": q["line"], "name": q["name"], "kind": q["kind"]}
            results.append(res)
            try:
                sql = render(q)
            except KeyError as e:
                res.update(status="skipped", error=f"placeholder {e} has no parameter")
                counts["skipped"] += 1
                unexpected.append(f"{key}: {res['error']}")
                continue
            groups, tables = pick_group(q, sql, tables_by_group, crates)
            res.update(tables=sorted(tables), sql=sql)
            if not DML_RE.match(sql):
                # DDL would commit and could not be rolled back.
                res.update(status="skipped", error="not a SELECT, INSERT, UPDATE, DELETE or REPLACE")
                counts["skipped"] += 1
                unexpected.append(f"{key}: {res['error']}")
                continue
            if not groups:
                res.update(status="skipped", error=f"no database defines all of {sorted(tables)}")
                counts["skipped"] += 1
                unexpected.append(f"{key}: {res['error']}")
                continue
            missing = [g for g in groups if g not in databases]
            if missing:
                res.update(status="skipped", error=f"no database given for group {missing[0]}")
                counts["skipped"] += 1
                continue
            for group in groups:
                res.update(group=group)
                try:
                    cur.execute(f"USE `{databases[group]}`")
                    cur.execute("START TRANSACTION")
                    cur.execute(sql)
                    cur.fetchall()
                    cur.execute("SHOW WARNINGS")
                    warnings = [f"{level} {code}: {msg}" for level, code, msg in cur.fetchall()]
                    res.update(status="warning" if warnings else "ok", warnings=warnings)
                    break
                except pymysql.MySQLError as e:
                    errno = e.args[0] if e.args else 0
                    res.update(status="rejected", errno=errno, error=str(e.args[1] if len(e.args) > 1 else e))
                finally:
                    conn.rollback()
            counts[res["status"]] += 1
            if res["status"] == "rejected":
                if known.get(key) == res["errno"]:
                    seen_known.add(key)
                else:
                    unexpected.append(f"{key}: rejected with {res['errno']}: {res['error']}")
    conn.close()

    for key in sorted(set(known) - seen_known):
        unexpected.append(f"{key}: listed in known_query_failures.txt but not rejected")
    empty_list_summary, empty_list_failures = empty_lists.check(queries)
    unexpected.extend(empty_list_failures)
    insert_ignore_summary, insert_ignore_failures = insert_ignore.check(queries)
    unexpected.extend(insert_ignore_failures)

    if args.json:
        with open(args.json, "w") as f:
            json.dump(results, f, indent=1)
    print(
        f"{len(queries)} queries: {counts['ok']} accepted, {counts['warning']} accepted with warnings, "
        f"{counts['rejected']} rejected ({len(seen_known)} known), {counts['skipped']} skipped"
    )
    print(empty_list_summary)
    print(insert_ignore_summary)
    for line in unexpected:
        print(f"FAIL {line}", file=sys.stderr)
    return 1 if unexpected else 0


if __name__ == "__main__":
    sys.exit(main())
