#!/usr/bin/env python3
# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License version 2.

"""Keep what is generated from the mysql-*.sql files and the migrations.

    sync_migrations.py           write what is missing or out of date
    sync_migrations.py --check   fail if that would change anything

* `migrations/<group>/0001_initial.sql` for a group that has no migration
  yet: its schema files, concatenated. An existing migration is never
  rewritten; a schema change is a new, hand-written migration, and
  check_parity.py verifies that the migrations give the schema of the
  mysql-*.sql files.
* `migrations/MANIFEST`: the newest migration of each group and the group of
  each table. The server's MySQL connector is built with it and refuses a
  database that is behind.
"""

import argparse
import os
import sys

import schema_lib


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--check", action="store_true")
    args = ap.parse_args()

    files = schema_lib.load_schema_files()
    by_group = {}
    for f in files:
        by_group.setdefault(f.database, []).append(f)
    existing = schema_lib.load_migrations() if os.path.isdir(schema_lib.MIGRATIONS_DIR) else {}

    stale = []

    def write(path, text):
        stale.append(path)
        if not args.check:
            os.makedirs(os.path.dirname(path), exist_ok=True)
            with open(path, "w", encoding="utf-8") as f:
                f.write(text)
            print(f"wrote {os.path.relpath(path, schema_lib.MONONOKE_ROOT)}")

    for group, group_files in sorted(by_group.items()):
        if group not in existing:
            path = os.path.join(schema_lib.MIGRATIONS_DIR, group, "0001_initial.sql")
            write(path, schema_lib.initial_migration_text(group, group_files))
    for group in sorted(set(existing) - set(by_group)):
        print(f"migrations/{group}: no mysql-*.sql file declares `-- database: {group}`", file=sys.stderr)
        stale.append(group)

    migrations = schema_lib.load_migrations() if not args.check else existing
    if set(migrations) == set(by_group):
        manifest = schema_lib.manifest_text(files, migrations)
        path = os.path.join(schema_lib.MIGRATIONS_DIR, schema_lib.MANIFEST_NAME)
        current = None
        if os.path.exists(path):
            with open(path, encoding="utf-8") as f:
                current = f.read()
        if current != manifest:
            write(path, manifest)

    if args.check and stale:
        for path in stale:
            print(f"out of date: {path}", file=sys.stderr)
        print("run sync_migrations.py", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
