#!/usr/bin/env python3
# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License version 2.

"""Prepare the MySQL schemas that Rust unit tests create their databases from.

A store's tests build it with `with_sqlite_in_memory()`, which only knows the
store's SQLite schema (`CREATION_QUERY`). In a test build made with
`--cfg mononoke_test_mysql`, and with `MONONOKE_TEST_MYSQL_SCHEMA_DIR` set,
that call looks in that directory for a file named after a hash of that
SQLite schema and creates a MySQL database from it. This script
writes those files: one per `CREATION_QUERY` in the tree, holding the
statements of the matching mysql-*.sql files.

    prepare_test_schemas.py OUT_DIR

Then, for example:

    export RUSTFLAGS="--cfg mononoke_test_mysql"
    export MONONOKE_TEST_MYSQL_HOST=127.0.0.1
    export MONONOKE_TEST_MYSQL_USER_SECRET=file:///path/to/user
    export MONONOKE_TEST_MYSQL_PASSWORD_SECRET=file:///path/to/password
    export MONONOKE_TEST_MYSQL_SCHEMA_DIR=OUT_DIR
    cargo test -p bookmarks -p dbbookmarks ...
"""

import argparse
import os
import re
import sys

import extract_queries
import migrate
import schema_lib

STATEMENT_SEPARATOR = "\n-- ;;\n"
CREATION_QUERY_RE = re.compile(r"const\s+CREATION_QUERY\s*:\s*&'static\s+str\s*=")


def fnv1a64(data):
    h = 0xCBF29CE484222325
    for b in data:
        h = ((h ^ b) * 0x100000001B3) & 0xFFFFFFFFFFFFFFFF
    return h


def creation_queries(root):
    """Yield (rust file, [included sqlite files] or None, sqlite text)."""
    for dirpath, dirnames, filenames in os.walk(root):
        dirnames[:] = sorted(d for d in dirnames if d not in schema_lib.SKIP_DIRS)
        for name in sorted(filenames):
            if not name.endswith(".rs"):
                continue
            path = os.path.join(dirpath, name)
            with open(path, encoding="utf-8") as f:
                src = f.read()
            for m in CREATION_QUERY_RE.finditer(src):
                toks = []
                for tok in extract_queries.lex(src, m.end()):
                    if tok.kind == "p" and tok.val == ";":
                        break
                    toks.append(tok)
                if len(toks) == 1 and toks[0].kind == "str":
                    yield path, None, toks[0].val
                    continue
                # include_str!("..") or concat!(include_str!(".."), ...)
                names = [t.val for t in toks]
                if "include_str" not in names:
                    continue  # forwards to another type's constant
                included = [
                    os.path.normpath(os.path.join(dirpath, t.val)) for t in toks if t.kind == "str"
                ]
                text = ""
                for inc in included:
                    with open(inc, encoding="utf-8") as f:
                        text += f.read()
                yield path, included, text


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("out_dir")
    args = ap.parse_args()

    files = schema_lib.load_schema_files()
    migrations = schema_lib.load_migrations()
    by_sqlite = {f.sqlite_path: f for f in files if f.sqlite_path}
    by_rust = {f.sqlite_schema: f for f in files if f.sqlite_schema}

    os.makedirs(args.out_dir, exist_ok=True)
    missing = []
    written = 0
    for rust, included, text in creation_queries(schema_lib.MONONOKE_ROOT):
        rel = os.path.relpath(rust, schema_lib.MONONOKE_ROOT)
        if included is None:
            mysql_files = [by_rust.get(rust)]
        else:
            mysql_files = [by_sqlite.get(inc) for inc in included]
        if None in mysql_files:
            if not extract_queries.is_test_path(rel):
                missing.append(rel)
            continue
        statements = [s for f in mysql_files for s in f.statements()]
        # As the migration tool leaves a database: a server checks this.
        statements.append(migrate.BOOKKEEPING_DDL.strip())
        for group in sorted({f.database for f in mysql_files}):
            for m in migrations[group]:
                statements.append(
                    f"INSERT INTO `{migrate.BOOKKEEPING_TABLE}` "
                    "(schema_group, version, name, checksum, state, started_at, applied_at) VALUES "
                    f"('{group}', {m.version}, '{m.name}', '{m.checksum}', 'applied', UTC_TIMESTAMP(), UTC_TIMESTAMP())"
                )
        name = f"{fnv1a64(text.encode()):016x}.sql"
        with open(os.path.join(args.out_dir, name), "w", encoding="utf-8") as f:
            f.write(f"-- {rel}\n" + STATEMENT_SEPARATOR.join(statements) + "\n")
        written += 1
    print(f"wrote {written} schemas to {args.out_dir}")
    for rel in missing:
        print(f"no MySQL schema for the CREATION_QUERY in {rel}", file=sys.stderr)
    return 1 if missing else 0


if __name__ == "__main__":
    sys.exit(main())
