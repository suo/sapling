#!/usr/bin/env python3
# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License version 2.

"""Run SQL against Mononoke's MySQL databases and print rows as `sqlite3` does.

    run_sql.py [connection options] DATABASE [DATABASE ...] [--sql SQL]

For tests that inspect or seed the metadata with the `sqlite3` shell: the SQL
comes from --sql or from standard input, and rows are printed with columns
separated by `|`. A statement runs in the first of the databases that has the
tables and columns it names, since the metadata is split over more than one;
give the database of the `bookmarks` config key first, because another
database has an unrelated table called `bookmarks`. Exit status 3, with no
message, means that none of them has the tables of the first statement and
nothing was run.

The SQLite spellings the tests use most are translated (`INSERT OR REPLACE`,
`INSERT OR IGNORE`, `CAST(x AS TEXT)`, `CAST(x AS BLOB)`, `GLOB 'a*'`, a plain
`ON CONFLICT (...) DO UPDATE SET`, skipping ids through `sqlite_sequence`), and
`||` concatenates. `CREATE TABLE` and `CREATE INDEX` statements are skipped:
the schema comes from the migrations. Anything else has to be valid MySQL.

Needs PyMySQL (`pip install 'pymysql[rsa]'`).
"""

import argparse
import re
import sys

import schema_lib

# Unknown database, column or table: try the next database. Two databases can
# have different tables of the same name, hence the column.
MISSING = (1049, 1054, 1146)
# Exit status when no database has the tables the first statement names, so
# that a caller can send the SQL elsewhere. Nothing has run in that case.
EXIT_NOT_HERE = 3

DDL = re.compile(r"\s*CREATE\s+(UNIQUE\s+)?(TABLE|INDEX)\b", re.I)
# How a test skips ids of an AUTOINCREMENT column on SQLite.
SKIP_IDS = re.compile(
    r"\s*UPDATE\s+sqlite_sequence\s+SET\s+seq\s*=\s*seq\s*\+\s*(\d+)\s+WHERE\s+name\s*=\s*'(\w+)'\s*$", re.I
)


def like_pattern(match):
    """A GLOB pattern with only `*` and `?` wildcards, as a LIKE pattern."""
    pattern = re.sub(r"([\\%_])", r"\\\1", match.group(1))
    return "LIKE '" + pattern.replace("*", "%").replace("?", "_") + "'"


REWRITES = [
    (re.compile(r"\bINSERT\s+OR\s+REPLACE\b", re.I), "REPLACE"),
    (re.compile(r"\bINSERT\s+OR\s+IGNORE\b", re.I), "INSERT IGNORE"),
    (re.compile(r"\bAS\s+TEXT\s*\)", re.I), "AS CHAR)"),
    (re.compile(r"\bAS\s+BLOB\s*\)", re.I), "AS BINARY)"),
    (re.compile(r"\bON\s+CONFLICT\s*\([^)]*\)\s*DO\s+UPDATE\s+SET\b", re.I), "ON DUPLICATE KEY UPDATE"),
    (re.compile(r"\bGLOB\s+'([^'\[\]]*)'", re.I), like_pattern),
]


def translate(statement):
    for pattern, replacement in REWRITES:
        statement = pattern.sub(replacement, statement)
    return statement


def render(value):
    if value is None:
        return ""
    if isinstance(value, (bytes, bytearray)):
        return bytes(value).decode("utf-8", "replace")
    return str(value)


def skip_ids(conn, databases, count, table):
    """Move the AUTO_INCREMENT counter of `table` forward by `count`."""
    import pymysql

    with conn.cursor() as cur:
        cur.execute(
            "SELECT table_schema, auto_increment FROM information_schema.tables "
            "WHERE table_name = %s AND table_schema IN %s",
            (table, tuple(databases)),
        )
        rows = cur.fetchall()
        if not rows:
            raise pymysql.err.ProgrammingError(1146, f"Table '{table}' doesn't exist")
        for schema, _ in rows:
            # The counter in information_schema can be stale; ask the table.
            cur.execute(f"ANALYZE TABLE `{schema}`.`{table}`")
            cur.fetchall()
            cur.execute(
                "SELECT auto_increment FROM information_schema.tables WHERE table_schema = %s AND table_name = %s",
                (schema, table),
            )
            (current,) = cur.fetchone()
            cur.execute(f"ALTER TABLE `{schema}`.`{table}` AUTO_INCREMENT = {int(current or 1) + count}")


def run(conn, databases, statement, out):
    import pymysql

    error = None
    for database in databases:
        try:
            conn.select_db(database)
            with conn.cursor() as cur:
                cur.execute(statement)
                for row in cur.fetchall():
                    out.write("|".join(render(value) for value in row) + "\n")
            return
        except pymysql.MySQLError as e:
            if e.args and e.args[0] in MISSING:
                error = error or e
                continue
            raise
    raise error


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    schema_lib.add_connection_args(ap)
    ap.add_argument("databases", nargs="+", metavar="DATABASE")
    ap.add_argument("--sql", help="statements to run (default: read standard input)")
    args = ap.parse_args()

    try:
        import pymysql
    except ImportError:
        print("error: PyMySQL is not installed (pip install 'pymysql[rsa]')", file=sys.stderr)
        return 1

    sql = args.sql if args.sql is not None else sys.stdin.read()
    first = True
    try:
        conn = schema_lib.connect(args)
        try:
            with conn.cursor() as cur:
                cur.execute("SET SESSION sql_mode = CONCAT(@@sql_mode, ',PIPES_AS_CONCAT')")
            for statement in schema_lib.split_statements(sql):
                # Tests create tables that SQLite stores would create on
                # open; on MySQL the migrations have.
                if DDL.match(statement):
                    continue
                if m := SKIP_IDS.match(statement):
                    skip_ids(conn, args.databases, int(m.group(1)), m.group(2))
                else:
                    run(conn, args.databases, translate(statement), sys.stdout)
                first = False
        finally:
            conn.close()
    except pymysql.MySQLError as e:
        if first and e.args and e.args[0] in MISSING:
            return EXIT_NOT_HERE
        message = e.args[1] if len(e.args) > 1 else str(e)
        print(f"Error: {message}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
