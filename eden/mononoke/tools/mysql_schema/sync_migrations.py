#!/usr/bin/env python3
# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License version 2.

"""Create the first migration of each database from the mysql-*.sql files.

    sync_migrations.py           write migrations/<database>/0001_initial.sql
    sync_migrations.py --check   fail if that would change anything

A database whose schema has moved past its first migration is left alone:
its later changes are hand-written migrations, and check_parity.py verifies
that applying them gives the schema in the mysql-*.sql files.
"""

import argparse
import os
import sys

import schema_lib


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--check", action="store_true")
    args = ap.parse_args()

    by_group = {}
    for f in schema_lib.load_schema_files():
        by_group.setdefault(f.database, []).append(f)
    existing = schema_lib.load_migrations() if os.path.isdir(schema_lib.MIGRATIONS_DIR) else {}

    stale = []
    for group, files in sorted(by_group.items()):
        migrations = existing.get(group, [])
        if len(migrations) > 1:
            continue
        text = schema_lib.initial_migration_text(group, files)
        path = os.path.join(schema_lib.MIGRATIONS_DIR, group, "0001_initial.sql")
        if migrations and migrations[0].text == text:
            continue
        stale.append(path)
        if not args.check:
            os.makedirs(os.path.dirname(path), exist_ok=True)
            with open(path, "w", encoding="utf-8") as f:
                f.write(text)
            print(f"wrote {os.path.relpath(path, schema_lib.MONONOKE_ROOT)}")
    for group in sorted(set(existing) - set(by_group)):
        print(f"migrations/{group}: no mysql-*.sql file declares `-- database: {group}`", file=sys.stderr)
        stale.append(group)
    if args.check and stale:
        for path in stale:
            print(f"out of date: {path}", file=sys.stderr)
        print("run sync_migrations.py (only before the migration has been applied anywhere)", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
