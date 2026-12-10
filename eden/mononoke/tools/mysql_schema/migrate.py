#!/usr/bin/env python3
# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License version 2.

"""Apply the Mononoke MySQL schema migrations.

    migrate.py [connection options] status GROUP=DATABASE ...
    migrate.py [connection options] apply [--create-databases] GROUP=DATABASE ...
    migrate.py [connection options] resolve GROUP=DATABASE VERSION STATEMENTS

GROUP is a directory of migrations/ (the metadata database config key whose
tables it holds: production, bookmarks, commit_graph, ...) and DATABASE the
MySQL database that key points to in the storage config. Several groups may
share a database unless they define the same table; `production` and
`bookmarks` do (both have a `bookmarks` table) and need separate databases.

Applied versions are recorded per group in the table `schema_migrations` of
each database; the servers read it when they start and refuse a database
that is behind. `apply` is safe to re-run and to run concurrently: it holds a
named lock per database, skips what is recorded as applied, and refuses to
continue if an applied migration no longer matches its file.

Nothing is created over something that exists: a table a migration creates
must not be there already, whether another group's or one this tool knows
nothing about.

MySQL commits each DDL statement on its own, so progress is recorded after
every statement. A migration that fails half way stays in state `applying`
and `apply` resumes it after its last recorded statement; its file may be
corrected from the failed statement on. If the tool was killed after a
statement took effect and before that was recorded, the statement fails when
it is run again: look at the database, then record it with `resolve`, giving
the number of statements of that migration that have taken effect.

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
  `statements_applied` INT NOT NULL DEFAULT 0,
  `applied_checksum` CHAR(64) DEFAULT NULL,
  PRIMARY KEY (`schema_group`, `version`)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_bin
"""
# Columns that tables made by earlier versions of this tool lack.
BOOKKEEPING_UPGRADES = {
    "statements_applied": "ADD COLUMN `statements_applied` INT NOT NULL DEFAULT 0",
    "applied_checksum": "ADD COLUMN `applied_checksum` CHAR(64) DEFAULT NULL",
}

EXIT_PENDING = 3


class MigrationError(Exception):
    pass


def quote_ident(name):
    return "`" + name.replace("`", "``") + "`"


def group_tables(migrations):
    """The tables the migrations of one group create."""
    tables = []
    for migration in migrations:
        tables.extend(schema_lib.created_tables(migration.statements()))
    return tables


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
        check_collisions(database, groups, migrations)
    return by_database


def check_collisions(database, groups, migrations):
    owner = {BOOKKEEPING_TABLE: "the migration tool"}
    for group in groups:
        for table in group_tables(migrations[group]):
            other = owner.setdefault(table, group)
            if other != group:
                raise MigrationError(
                    f"groups {other!r} and {group!r} both define table {table!r}: "
                    f"they cannot share database {database!r}"
                )


def recorded_rows(cur, group):
    """{version: (name, checksum, state, statements applied, their checksum)}"""
    cur.execute(
        "SELECT version, name, checksum, state, statements_applied, applied_checksum "
        f"FROM {quote_ident(BOOKKEEPING_TABLE)} WHERE schema_group = %s ORDER BY version",
        (group,),
    )
    return {row[0]: row[1:] for row in cur.fetchall()}


def recorded_groups(cur):
    cur.execute(f"SELECT DISTINCT schema_group FROM {quote_ident(BOOKKEEPING_TABLE)}")
    return [row[0] for row in cur.fetchall()]


def plan(cur, group, migrations):
    """[(migration, statements already applied)] still to run for `group`,
    after checking what is recorded."""
    rows = recorded_rows(cur, group)
    by_version = {m.version: m for m in migrations}
    if set(rows) - set(by_version):
        raise MigrationError(
            f"{group}: the database is at version {max(rows)} but only {len(migrations)} "
            "migration(s) are known here; this tool is older than the schema"
        )
    todo = []
    for m in migrations:
        row = rows.get(m.version)
        if row is None:
            todo.append((m, 0))
            continue
        _name, checksum, state, done, done_checksum = row
        if state == "applied":
            if checksum != m.checksum:
                raise MigrationError(
                    f"{group}: migration {m.version} ({m.name}) was applied with different content "
                    f"(recorded sha256 {checksum}, file has {m.checksum}); applied migrations must not be edited"
                )
            if todo:
                raise MigrationError(
                    f"{group}: migration {m.version} is recorded as applied but {todo[0][0].version} is not"
                )
            continue
        # Interrupted. The file may have been corrected, but not in the
        # statements that have taken effect.
        statements = m.statements()
        if done > len(statements) or (done and schema_lib.prefix_checksum(statements[:done]) != done_checksum):
            raise MigrationError(
                f"{group}: migration {m.version} ({m.name}) stopped after {done} statement(s), and the file "
                "no longer starts with those statements. Restore them, or bring the database in line by hand "
                "and record how far it is with `resolve`"
            )
        todo.append((m, done))
    return todo


def table_exists(cur, table):
    cur.execute(
        "SELECT 1 FROM information_schema.tables WHERE table_schema = DATABASE() AND table_name = %s",
        (table,),
    )
    return cur.fetchone() is not None


def ensure_bookkeeping(cur):
    cur.execute(BOOKKEEPING_DDL)
    cur.execute(
        "SELECT column_name FROM information_schema.columns WHERE table_schema = DATABASE() AND table_name = %s",
        (BOOKKEEPING_TABLE,),
    )
    have = {row[0] for row in cur.fetchall()}
    for column, ddl in BOOKKEEPING_UPGRADES.items():
        if column not in have:
            cur.execute(f"ALTER TABLE {quote_ident(BOOKKEEPING_TABLE)} {ddl}")


def has_progress_columns(cur):
    cur.execute(
        "SELECT COUNT(*) FROM information_schema.columns WHERE table_schema = DATABASE() "
        "AND table_name = %s AND column_name IN ('statements_applied', 'applied_checksum')",
        (BOOKKEEPING_TABLE,),
    )
    return cur.fetchone()[0] == 2


def run_status(conn, database, groups, migrations):
    pending = 0
    with conn.cursor() as cur:
        cur.execute(f"USE {quote_ident(database)}")
        have_table = table_exists(cur, BOOKKEEPING_TABLE)
        if have_table and not has_progress_columns(cur):
            print(f"{database}: `{BOOKKEEPING_TABLE}` is from an earlier version of this tool; `apply` upgrades it")
            return 1
        for group in groups:
            todo = plan(cur, group, migrations[group]) if have_table else [(m, 0) for m in migrations[group]]
            pending += len(todo)
            version = len(migrations[group]) - len(todo)
            detail = "up to date"
            if todo:
                first, done = todo[0]
                detail = f"{len(todo)} pending, next is {first.version} ({first.name})"
                if done:
                    detail += f", which stopped after statement {done} of {len(first.statements())}"
            print(f"{group} -> {database}: version {version} of {len(migrations[group])}, {detail}")
    return pending


def check_database(cur, database, groups, migrations):
    """Refuse tables that would collide: with a group applied here earlier,
    or with tables that did not come from this tool."""
    here = recorded_groups(cur)
    unknown = sorted(set(here) - set(migrations))
    if unknown:
        raise MigrationError(
            f"{database}: holds group(s) {', '.join(unknown)} that this tool does not know; it is older than the schema"
        )
    check_collisions(database, sorted(set(here) | set(groups)), migrations)
    for group in groups:
        rows = recorded_rows(cur, group)
        for m in migrations[group]:
            row = rows.get(m.version)
            if row is not None and row[2] == "applied":
                continue
            done = row[3] if row is not None else 0
            for table in schema_lib.created_tables(m.statements()[done:]):
                if table_exists(cur, table):
                    raise MigrationError(
                        f"{group} -> {database}: migration {m.version} ({m.name}) creates table {table!r}, "
                        "which already exists and is not recorded as created by it. "
                        "Use an empty database, or one that holds only groups applied by this tool"
                    )


def run_apply(conn, database, groups, migrations, lock_timeout):
    lock = f"mononoke_schema_migrations.{database}"[:64]
    table = quote_ident(BOOKKEEPING_TABLE)
    with conn.cursor() as cur:
        cur.execute(f"USE {quote_ident(database)}")
        cur.execute("SELECT GET_LOCK(%s, %s)", (lock, lock_timeout))
        if cur.fetchone()[0] != 1:
            raise MigrationError(f"{database}: another migration run holds the lock (waited {lock_timeout}s)")
        try:
            ensure_bookkeeping(cur)
            check_database(cur, database, groups, migrations)
            for group in groups:
                for m, done in plan(cur, group, migrations[group]):
                    statements = m.statements()
                    cur.execute(
                        f"INSERT INTO {table} (schema_group, version, name, checksum, state, started_at) "
                        "VALUES (%s, %s, %s, %s, 'applying', UTC_TIMESTAMP()) "
                        "ON DUPLICATE KEY UPDATE name = VALUES(name), checksum = VALUES(checksum)",
                        (group, m.version, m.name, m.checksum),
                    )
                    for number, statement in enumerate(statements[done:], start=done + 1):
                        try:
                            cur.execute(statement)
                        except Exception as e:
                            recorded = (
                                f"Statements 1 to {number - 1} are recorded as applied"
                                if number > 1
                                else "None of its statements is recorded as applied"
                            )
                            raise MigrationError(
                                f"{group} -> {database}: migration {m.version} ({m.name}) failed at statement "
                                f"{number} of {len(statements)}: {e}\n"
                                f"statement:\n{statement}\n"
                                f"{recorded}. Fix the cause (the file "
                                f"may be changed from statement {number} on) and run `apply` again. If statement "
                                f"{number} did take effect, record it: "
                                f"resolve {group}={database} {m.version} {number}"
                            ) from e
                        cur.execute(
                            f"UPDATE {table} SET statements_applied = %s, applied_checksum = %s "
                            "WHERE schema_group = %s AND version = %s",
                            (number, schema_lib.prefix_checksum(statements[:number]), group, m.version),
                        )
                    mark_applied(cur, group, m)
                    print(f"{group} -> {database}: applied {m.version} ({m.name})")
                print(f"{group} -> {database}: at version {len(migrations[group])}")
        finally:
            cur.execute("SELECT RELEASE_LOCK(%s)", (lock,))


def mark_applied(cur, group, m):
    statements = m.statements()
    cur.execute(
        f"UPDATE {quote_ident(BOOKKEEPING_TABLE)} SET state = 'applied', applied_at = UTC_TIMESTAMP(), "
        "checksum = %s, statements_applied = %s, applied_checksum = %s WHERE schema_group = %s AND version = %s",
        (m.checksum, len(statements), schema_lib.prefix_checksum(statements), group, m.version),
    )


def run_resolve(conn, database, group, migrations, version, count):
    """Record that the first `count` statements of an interrupted migration
    have taken effect."""
    by_version = {m.version: m for m in migrations[group]}
    if version not in by_version:
        raise MigrationError(f"{group}: no migration {version}")
    m = by_version[version]
    statements = m.statements()
    if not 0 <= count <= len(statements):
        raise MigrationError(f"{group}: migration {version} has {len(statements)} statement(s)")
    with conn.cursor() as cur:
        cur.execute(f"USE {quote_ident(database)}")
        if not table_exists(cur, BOOKKEEPING_TABLE):
            raise MigrationError(f"{database}: no migration has been started here")
        ensure_bookkeeping(cur)
        row = recorded_rows(cur, group).get(version)
        if row is None or row[2] != "applying":
            raise MigrationError(f"{group} -> {database}: migration {version} is not an interrupted one")
        cur.execute(
            f"UPDATE {quote_ident(BOOKKEEPING_TABLE)} SET statements_applied = %s, applied_checksum = %s, "
            "name = %s, checksum = %s WHERE schema_group = %s AND version = %s",
            (count, schema_lib.prefix_checksum(statements[:count]), m.name, m.checksum, group, version),
        )
        if count == len(statements):
            mark_applied(cur, group, m)
            print(f"{group} -> {database}: {version} ({m.name}) recorded as applied")
        else:
            print(f"{group} -> {database}: {version} ({m.name}) will resume at statement {count + 1}")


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
    p = sub.add_parser("resolve", help="record how far an interrupted migration got")
    p.add_argument("target", metavar="GROUP=DATABASE")
    p.add_argument("version", type=int, help="the interrupted migration")
    p.add_argument("statements", type=int, help="how many of its statements have taken effect")
    args = ap.parse_args()

    try:
        import pymysql
    except ImportError:
        print("error: PyMySQL is not installed (pip install 'pymysql[rsa]')", file=sys.stderr)
        return 1

    try:
        migrations = schema_lib.load_migrations(args.migrations_dir)
        targets = [args.target] if args.command == "resolve" else args.targets
        by_database = parse_targets(targets, migrations)
        conn = schema_lib.connect(args)
        try:
            pending = 0
            for database, groups in by_database.items():
                if args.command == "status":
                    pending += run_status(conn, database, groups, migrations)
                elif args.command == "resolve":
                    run_resolve(conn, database, groups[0], migrations, args.version, args.statements)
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
