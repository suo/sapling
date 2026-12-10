#!/usr/bin/env python3
# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License version 2.

"""Check that the MySQL schema matches the SQLite schema.

Creates every SQLite schema in an in-memory SQLite database and every MySQL
schema in scratch databases on a MySQL server, then fails if:

  * a SQLite schema has no mysql-*.sql counterpart, or the other way round;
  * a table or column exists on one side only, or columns are in a different
    order (some queries insert by position);
  * a primary key or unique key exists on one side only;
  * a SQLite index is not covered by a MySQL index with the same leading columns;
  * a column is nullable, has a default, or is of a different kind
    (integer / string / time) on one side only;
  * a table has rows after creation (seed data) that differ;
  * applying the migrations of a database does not give the schema of its
    mysql-*.sql files.

Deliberate differences are declared in the header of the mysql-*.sql file with
`-- parity:` annotations (see schema_lib.SchemaFile).

    check_parity.py [connection options] [--scratch-prefix mononoke_parity_]

The MySQL user must be allowed to create and drop the scratch databases.
"""

import argparse
import os
import re
import sqlite3
import sys

import extract_queries
import schema_lib


def type_kind(decl):
    decl = (decl or "").upper()
    if "INT" in decl or "BIT" in decl or "BOOL" in decl:
        return "integer"
    if "DATE" in decl or "TIME" in decl:
        return "time"
    if any(k in decl for k in ("CHAR", "CHAT", "TEXT", "CLOB", "BLOB", "BINARY")):
        return "string"
    return f"unknown({decl})"


class Table:
    def __init__(self, name):
        self.name = name
        self.columns = []  # [(name, kind, nullable, has_default)]
        self.primary_key = ()
        self.unique_keys = set()  # {(col, ...)}
        self.indexes = set()  # {(col, ...)} non-unique
        self.rows = []

    def column_names(self):
        return [c[0] for c in self.columns]


def sqlite_creation_query(rust_path):
    """The inline `CREATION_QUERY` string of a Rust file."""
    with open(rust_path, encoding="utf-8") as f:
        src = f.read()
    m = re.search(r"const\s+CREATION_QUERY\s*:\s*&'static\s+str\s*=\s*", src)
    if not m:
        raise ValueError(f"{rust_path}: no CREATION_QUERY")
    tok = next(extract_queries.lex(src, m.end()))
    if tok.kind != "str":
        raise ValueError(f"{rust_path}: CREATION_QUERY is not a string literal")
    return tok.val


def inline_creation_queries(root):
    """Rust files (outside tests) whose CREATION_QUERY is a string literal."""
    found = []
    for dirpath, dirnames, filenames in os.walk(root):
        dirnames[:] = sorted(d for d in dirnames if d not in schema_lib.SKIP_DIRS)
        for name in filenames:
            if not name.endswith(".rs"):
                continue
            path = os.path.join(dirpath, name)
            if extract_queries.is_test_path(os.path.relpath(path, root)):
                continue
            with open(path, encoding="utf-8") as f:
                src = f.read()
            if re.search(r"const\s+CREATION_QUERY\s*:\s*&'static\s+str\s*=\s*r?#*\"", src):
                found.append(path)
    return found


def load_sqlite(sql):
    conn = sqlite3.connect(":memory:")
    conn.executescript(sql)
    tables = {}
    names = [
        r[0]
        for r in conn.execute(
            "SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%' ORDER BY name"
        )
    ]
    for name in names:
        t = Table(name)
        pk = {}
        for _cid, col, decl, notnull, dflt, pk_pos in conn.execute(f"PRAGMA table_info(`{name}`)"):
            has_default = dflt is not None and dflt.upper() != "NULL"
            t.columns.append((col, type_kind(decl), not notnull, has_default))
            if pk_pos:
                pk[pk_pos] = col
        t.primary_key = tuple(pk[i] for i in sorted(pk))
        for _seq, index, unique, origin, _partial in conn.execute(f"PRAGMA index_list(`{name}`)"):
            cols = tuple(r[2] for r in conn.execute(f"PRAGMA index_info(`{index}`)"))
            if origin == "pk":
                continue
            (t.unique_keys if unique else t.indexes).add(cols)
        t.rows = sorted(tuple(map(to_text, r)) for r in conn.execute(f"SELECT * FROM `{name}`"))
        tables[name] = t
    conn.close()
    return tables


def to_text(value):
    if isinstance(value, (bytes, bytearray)):
        return bytes(value).decode("utf-8", "backslashreplace")
    return None if value is None else str(value)


def load_mysql(cur, database, only_tables=None):
    tables = {}
    cur.execute(
        "SELECT table_name FROM information_schema.tables WHERE table_schema = %s ORDER BY table_name",
        (database,),
    )
    for (name,) in cur.fetchall():
        if only_tables is not None and name not in only_tables:
            continue
        t = Table(name)
        cur.execute(
            "SELECT column_name, column_type, is_nullable, column_default, extra "
            "FROM information_schema.columns WHERE table_schema = %s AND table_name = %s "
            "ORDER BY ordinal_position",
            (database, name),
        )
        for col, ctype, nullable, default, extra in cur.fetchall():
            t.columns.append((col, type_kind(ctype), nullable == "YES", default is not None))
        cur.execute(
            "SELECT index_name, non_unique, column_name FROM information_schema.statistics "
            "WHERE table_schema = %s AND table_name = %s ORDER BY index_name, seq_in_index",
            (database, name),
        )
        indexes = {}
        for index, non_unique, col in cur.fetchall():
            indexes.setdefault((index, non_unique), []).append(col)
        for (index, non_unique), cols in indexes.items():
            if index == "PRIMARY":
                t.primary_key = tuple(cols)
            elif non_unique:
                t.indexes.add(tuple(cols))
            else:
                t.unique_keys.add(tuple(cols))
        cur.execute(f"SELECT * FROM `{database}`.`{name}`")
        t.rows = sorted(tuple(map(to_text, r)) for r in cur.fetchall())
        tables[name] = t
    return tables


def show_create(cur, database):
    out = {}
    cur.execute(
        "SELECT table_name FROM information_schema.tables WHERE table_schema = %s ORDER BY table_name",
        (database,),
    )
    for (name,) in cur.fetchall():
        cur.execute(f"SHOW CREATE TABLE `{database}`.`{name}`")
        ddl = re.sub(r" AUTO_INCREMENT=\d+", "", cur.fetchone()[1])
        cur.execute(f"SELECT * FROM `{database}`.`{name}`")
        out[name] = (ddl, sorted(tuple(map(to_text, r)) for r in cur.fetchall()))
    return out


def compare_file(f, sqlite_tables, mysql_tables, errors, stats):
    def err(msg):
        errors.append(f"{f.relpath}: {msg}")

    expected = {}
    for name, t in sqlite_tables.items():
        expected[f.table_renames.get(name, name)] = (name, t)
    for name in sorted(set(expected) - set(mysql_tables)):
        err(f"table `{name}` (SQLite `{expected[name][0]}`) is missing from the MySQL schema")
    for name in sorted(set(mysql_tables) - set(expected)):
        err(f"table `{name}` is not in the SQLite schema")

    for name in sorted(set(expected) & set(mysql_tables)):
        sname, st = expected[name]
        mt = mysql_tables[name]
        stats["tables"] += 1

        def rename(col, sname=sname):
            return f.column_renames.get((sname, col), col)

        scols = [rename(c) for c in st.column_names()]
        mcols = mt.column_names()
        if scols != mcols:
            for c in [c for c in scols if c not in mcols]:
                err(f"`{name}`.`{c}` is missing from the MySQL schema")
            for c in [c for c in mcols if c not in scols]:
                err(f"`{name}`.`{c}` is not in the SQLite schema")
            if sorted(scols) == sorted(mcols):
                err(f"`{name}`: column order differs: SQLite {scols}, MySQL {mcols}")
        stats["columns"] += len(mcols)

        mpk = mt.primary_key
        spk = tuple(rename(c) for c in st.primary_key)
        sunique = {tuple(rename(c) for c in key) for key in st.unique_keys}
        if name in f.pk_promotions:
            if spk:
                err(f"`{name}`: `parity: primary-key` given but SQLite has a primary key {spk}")
            elif mpk not in sunique:
                err(f"`{name}`: primary key {mpk} is not a UNIQUE key of the SQLite schema")
            else:
                sunique.discard(mpk)
        elif spk != mpk:
            err(f"`{name}`: primary key differs: SQLite {spk or 'none'}, MySQL {mpk or 'none'}")
        # A UNIQUE key repeating the primary key adds nothing.
        sunique.discard(mpk)
        munique = set(mt.unique_keys)
        munique.discard(mpk)
        for key in sorted(sunique - munique):
            err(f"`{name}`: unique key {key} is missing from the MySQL schema")
        for key in sorted(munique - sunique):
            err(f"`{name}`: unique key {key} is not in the SQLite schema")
        stats["keys"] += 1 + len(munique)

        mindexes = [mpk] + list(mt.unique_keys) + list(mt.indexes)
        for key in sorted({tuple(rename(c) for c in key) for key in st.indexes}):
            if not any(idx[: len(key)] == key for idx in mindexes):
                err(f"`{name}`: SQLite index {key} is not covered by a MySQL index")
            stats["indexes"] += 1

        by_name = {c[0]: c for c in mt.columns}
        for col, kind, nullable, has_default in st.columns:
            m = by_name.get(rename(col))
            if m is None:
                continue
            _, mkind, mnullable, mdefault = m
            where = f"`{name}`.`{m[0]}`"
            if kind != mkind and (name, m[0]) not in f.type_changes:
                err(f"{where}: is {kind} in SQLite and {mkind} in MySQL")
            if nullable != mnullable and m[0] not in mpk:
                err(f"{where}: nullable differs (SQLite {nullable}, MySQL {mnullable})")
            if has_default != mdefault:
                err(f"{where}: only one side has a default")
        if st.rows != mt.rows:
            err(f"`{name}`: rows after creation differ: SQLite {st.rows}, MySQL {mt.rows}")


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    schema_lib.add_connection_args(ap)
    ap.add_argument("--scratch-prefix", default="mononoke_parity_")
    ap.add_argument("--keep", action="store_true", help="leave the scratch databases behind")
    args = ap.parse_args()

    errors = []
    stats = {"tables": 0, "columns": 0, "keys": 0, "indexes": 0}
    root = schema_lib.MONONOKE_ROOT
    files = schema_lib.load_schema_files()

    # Every SQLite schema needs a MySQL counterpart.
    covered_sql = {f.sqlite_path for f in files if f.sqlite_path}
    for path in schema_lib.find_schema_files(root, prefix="sqlite-"):
        if path not in covered_sql:
            errors.append(f"{os.path.relpath(path, root)}: no mysql-*.sql beside it")
    covered_rust = {f.sqlite_schema for f in files if f.sqlite_schema}
    for path in inline_creation_queries(root):
        if path not in covered_rust:
            errors.append(f"{os.path.relpath(path, root)}: inline CREATION_QUERY has no MySQL schema")

    by_group = {}
    for f in files:
        by_group.setdefault(f.database, []).append(f)
    migrations = schema_lib.load_migrations()
    for group in sorted(set(by_group) ^ set(migrations)):
        errors.append(f"group `{group}`: needs both mysql-*.sql files and a migrations/{group} directory")

    conn = schema_lib.connect(args)
    scratch = []
    try:
        with conn.cursor() as cur:
            for group, group_files in sorted(by_group.items()):
                db = f"{args.scratch_prefix}{group}"
                mig_db = f"{db}_migrated"
                for name in (db, mig_db):
                    cur.execute(f"DROP DATABASE IF EXISTS `{name}`")
                    cur.execute(f"CREATE DATABASE `{name}` CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_bin")
                    scratch.append(name)

                cur.execute(f"USE `{db}`")
                for f in group_files:
                    for stmt in f.statements():
                        try:
                            cur.execute(stmt)
                        except Exception as e:
                            errors.append(f"{f.relpath}: MySQL rejected a statement: {e}")
                for f in group_files:
                    if f.sqlite_schema:
                        sqlite_sql = sqlite_creation_query(f.sqlite_schema)
                    elif f.sqlite_path:
                        with open(f.sqlite_path, encoding="utf-8") as fh:
                            sqlite_sql = fh.read()
                    else:
                        errors.append(f"{f.relpath}: no SQLite schema to compare with")
                        continue
                    own = set(schema_lib.created_tables(f.statements()))
                    compare_file(f, load_sqlite(sqlite_sql), load_mysql(cur, db, own), errors, stats)

                cur.execute(f"USE `{mig_db}`")
                for m in migrations.get(group, []):
                    for stmt in m.statements():
                        try:
                            cur.execute(stmt)
                        except Exception as e:
                            errors.append(f"migrations/{group}/{os.path.basename(m.path)}: {e}")
                want, got = show_create(cur, db), show_create(cur, mig_db)
                for table in sorted(set(want) | set(got)):
                    if want.get(table) != got.get(table):
                        errors.append(
                            f"group `{group}`: table `{table}` differs between the mysql-*.sql files "
                            f"and the result of migrations/{group}"
                        )
    finally:
        if not args.keep:
            with conn.cursor() as cur:
                for name in scratch:
                    cur.execute(f"DROP DATABASE IF EXISTS `{name}`")
        conn.close()

    print(
        f"{len(files)} schema files in {len(by_group)} databases: compared {stats['tables']} tables, "
        f"{stats['columns']} columns, {stats['keys']} primary/unique keys, {stats['indexes']} SQLite indexes"
    )
    for e in errors:
        print(f"FAIL {e}", file=sys.stderr)
    if errors:
        print(f"{len(errors)} difference(s)", file=sys.stderr)
        return 1
    print("schemas match")
    return 0


if __name__ == "__main__":
    sys.exit(main())
