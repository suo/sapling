#!/usr/bin/env python3
# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License version 2.

"""Make SQLite databases fail for every other process, for as long as this
one runs: it takes and keeps an exclusive lock on each.

Usage: lock_sqlite.py PATH...

A PATH is a database file, or a directory whose files are all databases. Once
every lock is held, a line "locked N" is printed. The locks are released when
standard input is closed or the process is terminated.
"""

import os
import sqlite3
import sys


def databases(paths):
    for path in paths:
        if os.path.isdir(path):
            for name in sorted(os.listdir(path)):
                if not name.endswith(("-journal", "-wal", "-shm")):
                    yield os.path.join(path, name)
        else:
            yield path


def main():
    paths = list(databases(sys.argv[1:]))
    if not paths:
        sys.exit("no database to lock")
    held = []
    for path in paths:
        connection = sqlite3.connect(path, timeout=60, isolation_level=None)
        # Readers are locked out too, in every journal mode.
        connection.execute("PRAGMA locking_mode = EXCLUSIVE")
        connection.execute("BEGIN EXCLUSIVE")
        held.append(connection)
    print(f"locked {len(held)}", flush=True)
    sys.stdin.read()


if __name__ == "__main__":
    main()
