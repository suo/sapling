#!/usr/bin/env python3
# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License version 2.

"""Apply the Mononoke MySQL schema migrations.

    migrate.py [connection options] status GROUP=DATABASE ...
    migrate.py [connection options] apply [--create-databases] GROUP=DATABASE ...

GROUP is a directory of migrations/ (the metadata database config key whose
tables it holds: production, bookmarks, commit_graph, ...) and DATABASE the
MySQL database that key points to in the storage config. Several groups may
share a database unless they define the same table; `production` and
`bookmarks` do (both have a `bookmarks` table) and need separate databases.

Applied versions are recorded per group in the table `schema_migrations` of
each database. `apply` is safe to re-run and to run concurrently: it holds a
named lock per database, skips what is recorded as applied, and refuses to
continue if an applied migration no longer matches its file.

MySQL commits each DDL statement on its own, so a migration that fails half
way stays recorded as `applying` and is run again from its first statement
next time. Write migrations so that re-running them is harmless.

Needs PyMySQL (`pip install 'pymysql[rsa]'`).
"""

import argparse
import sys

import schema_lib

BOOKKEEPING_TABLE = "schema_migrations"
BOOKKEEPING_DDL = f"""
CREATE TABLE IF NOT EXISTS `{BOOKKEEPING_TABLE}` (
  `schema_group` VARCHAR(64) NOT NULL,
  `version` INT NOT NULL,
  `name` VARCHAR(255) NOT NULL,
  `checksum` CHAR(64) NOT NULL,
  `state` VARCHAR(16) NOT NULL,
  `started_at` DATETIME NOT NULL,
  `applied_at` DATETIME DEFAULT NULL,
  PRIMARY KEY (`schema_group`, `version`)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_bin
"""

EXIT_PENDING = 3


class MigrationError(Exception):
    pass


def quote_ident(name):
    return "`" + name.replace("`", "``") + "`"


def parse_targets(pairs, migrations):
    """['group=database', ...] -> {database: [group, ...]}, validated."""
    by_database = {}
    seen = set()
    for pair in pairs:
        group, sep, database = pair.partition("=")
        if not sep or not group or not database:
            raise MigrationError(f"expected GROUP=DATABASE, got {pair!r}")
        if group not in migrations:
            raise MigrationError(f"unknown group {group!r}; known groups: {', '.join(sorted(migrations))}")
        if group in seen:
            raise MigrationError(f"group {group!r} given twice")
        seen.add(group)
        by_database.setdefault(database, []).append(group)

    for database, groups in by_database.items():
        owner = {BOOKKEEPING_TABLE: "the migration tool"}
        for group in groups:
            for migration in migrations[group]:
                for table in schema_lib.created_tables(migration.statements()):
                    other = owner.setdefault(table, group)
                    if other != group:
                        raise MigrationError(
                            f"groups {other!r} and {group!r} both define table {table!r}: "
                            f"they cannot share database {database!r}"
                        )
    return by_database


def applied_rows(cur, group):
    cur.execute(
        f"SELECT version, name, checksum, state FROM {quote_ident(BOOKKEEPING_TABLE)} "
        "WHERE schema_group = %s ORDER BY version",
        (group,),
    )
    return {row[0]: row[1:] for row in cur.fetchall()}


def plan(cur, group, migrations):
    """Migrations of `group` still to run, after checking the recorded ones."""
    rows = applied_rows(cur, group)
    by_version = {m.version: m for m in migrations}
    unknown = sorted(set(rows) - set(by_version))
    if unknown:
        raise MigrationError(
            f"{group}: the database is at version {max(rows)} but only {len(migrations)} "
            "migration(s) are known here; this tool is older than the schema"
        )
    todo = []
    for m in migrations:
        row = rows.get(m.version)
        if row is None:
            todo.append((m, False))
            continue
        _name, checksum, state = row
        if checksum != m.checksum:
            raise MigrationError(
                f"{group}: migration {m.version} ({m.name}) was applied with different content "
                f"(recorded sha256 {checksum}, file has {m.checksum}); applied migrations must not be edited"
            )
        if state != "applied":
            todo.append((m, True))
    return todo


def table_exists(cur, table):
    cur.execute(
        "SELECT 1 FROM information_schema.tables WHERE table_schema = DATABASE() AND table_name = %s",
        (table,),
    )
    return cur.fetchone() is not None


def run_status(conn, database, groups, migrations):
    pending = 0
    with conn.cursor() as cur:
        cur.execute(f"USE {quote_ident(database)}")
        have_table = table_exists(cur, BOOKKEEPING_TABLE)
        for group in groups:
            todo = plan(cur, group, migrations[group]) if have_table else [(m, False) for m in migrations[group]]
            pending += len(todo)
            version = len(migrations[group]) - len(todo)
            detail = "up to date"
            if todo:
                first, interrupted = todo[0]
                detail = f"{len(todo)} pending, next is {first.version} ({first.name})"
                if interrupted:
                    detail += ", which was interrupted"
            print(f"{group} -> {database}: version {version} of {len(migrations[group])}, {detail}")
    return pending


def run_apply(conn, database, groups, migrations, lock_timeout):
    lock = f"mononoke_schema_migrations.{database}"[:64]
    with conn.cursor() as cur:
        cur.execute(f"USE {quote_ident(database)}")
        cur.execute("SELECT GET_LOCK(%s, %s)", (lock, lock_timeout))
        if cur.fetchone()[0] != 1:
            raise MigrationError(f"{database}: another migration run holds the lock (waited {lock_timeout}s)")
        try:
            cur.execute(BOOKKEEPING_DDL)
            for group in groups:
                todo = plan(cur, group, migrations[group])
                for m, _interrupted in todo:
                    cur.execute(
                        f"INSERT INTO {quote_ident(BOOKKEEPING_TABLE)} "
                        "(schema_group, version, name, checksum, state, started_at) "
                        "VALUES (%s, %s, %s, %s, 'applying', UTC_TIMESTAMP()) "
                        "ON DUPLICATE KEY UPDATE state = 'applying', started_at = UTC_TIMESTAMP()",
                        (group, m.version, m.name, m.checksum),
                    )
                    for statement in m.statements():
                        try:
                            cur.execute(statement)
                        except Exception as e:
                            raise MigrationError(
                                f"{group} -> {database}: migration {m.version} ({m.name}) failed: {e}\n"
                                f"statement:\n{statement}"
                            ) from e
                    cur.execute(
                        f"UPDATE {quote_ident(BOOKKEEPING_TABLE)} SET state = 'applied', applied_at = UTC_TIMESTAMP() "
                        "WHERE schema_group = %s AND version = %s",
                        (group, m.version),
                    )
                    print(f"{group} -> {database}: applied {m.version} ({m.name})")
                print(f"{group} -> {database}: at version {len(migrations[group])}")
        finally:
            cur.execute("SELECT RELEASE_LOCK(%s)", (lock,))


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    schema_lib.add_connection_args(ap)
    ap.add_argument("--migrations-dir", default=schema_lib.MIGRATIONS_DIR)
    sub = ap.add_subparsers(dest="command", required=True)
    p = sub.add_parser("status", help=f"show what is applied; exits {EXIT_PENDING} if migrations are pending")
    p.add_argument("targets", nargs="+", metavar="GROUP=DATABASE")
    p = sub.add_parser("apply", help="apply pending migrations")
    p.add_argument("--create-databases", action="store_true", help="create missing databases first")
    p.add_argument("--lock-timeout", type=int, default=60, help="seconds to wait for another run (default 60)")
    p.add_argument("targets", nargs="+", metavar="GROUP=DATABASE")
    args = ap.parse_args()

    try:
        import pymysql
    except ImportError:
        print("error: PyMySQL is not installed (pip install 'pymysql[rsa]')", file=sys.stderr)
        return 1

    try:
        migrations = schema_lib.load_migrations(args.migrations_dir)
        by_database = parse_targets(args.targets, migrations)
        conn = schema_lib.connect(args)
        try:
            pending = 0
            for database, groups in by_database.items():
                if args.command == "status":
                    pending += run_status(conn, database, groups, migrations)
                else:
                    if args.create_databases:
                        with conn.cursor() as cur:
                            cur.execute(
                                f"CREATE DATABASE IF NOT EXISTS {quote_ident(database)} "
                                "CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_bin"
                            )
                    run_apply(conn, database, groups, migrations, args.lock_timeout)
            return EXIT_PENDING if pending else 0
        finally:
            conn.close()
    except (MigrationError, ValueError, pymysql.MySQLError) as e:
        print(f"error: {e}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    sys.exit(main())
