# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License version 2.

"""Shared helpers for the MySQL schema tools in this directory."""

import hashlib
import os
import re
import ssl

HERE = os.path.dirname(os.path.abspath(__file__))
MONONOKE_ROOT = os.path.normpath(os.path.join(HERE, "..", ".."))
MIGRATIONS_DIR = os.path.join(HERE, "migrations")

SKIP_DIRS = {".git", "target", "node_modules", "__pycache__"}

LICENSE_HEADER = """/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

"""


def split_statements(sql):
    """Split a SQL script into statements, dropping comments.

    Understands `--` and `/* */` comments and quoted strings, which is all the
    schema files use.
    """
    statements = []
    cur = []
    i = 0
    n = len(sql)
    while i < n:
        c = sql[i]
        if sql.startswith("--", i):
            j = sql.find("\n", i)
            i = n if j < 0 else j
        elif sql.startswith("/*", i):
            j = sql.find("*/", i + 2)
            if j < 0:
                raise ValueError("unterminated /* comment")
            i = j + 2
        elif c in "'\"`":
            j = i + 1
            while True:
                if j >= n:
                    raise ValueError(f"unterminated {c} quote")
                if sql[j] == "\\" and c != "`":
                    j += 2
                elif sql[j] == c:
                    if j + 1 < n and sql[j + 1] == c:
                        j += 2
                    else:
                        break
                else:
                    j += 1
            cur.append(sql[i : j + 1])
            i = j + 1
        elif c == ";":
            stmt = "".join(cur).strip()
            if stmt:
                statements.append(stmt)
            cur = []
            i += 1
        else:
            cur.append(c)
            i += 1
    stmt = "".join(cur).strip()
    if stmt:
        statements.append(stmt)
    # Drop the trailing blanks and empty lines left behind by removed comments.
    return [re.sub(r"[ \t]*\n(\s*\n)*", "\n", s) for s in statements]


class SchemaFile:
    """A `mysql-*.sql` file and the annotations in its header comments.

    -- database: <group>          metadata database the tables belong to
    -- sqlite-schema: <path>      Rust file whose CREATION_QUERY holds the SQLite
                                  schema, when there is no sqlite-*.sql beside it
    -- parity: rename table <sqlite name> <mysql name>
    -- parity: rename column <sqlite table>.<sqlite column> <mysql column>
    -- parity: primary-key <table>    a UNIQUE key in SQLite is the primary key here
    -- parity: type <table>.<column>  integer in SQLite, a datetime here (or similar)
    """

    def __init__(self, path):
        self.path = path
        with open(path, encoding="utf-8") as f:
            self.text = f.read()
        self.database = None
        self.sqlite_schema = None
        self.table_renames = {}
        self.column_renames = {}
        self.pk_promotions = set()
        self.type_changes = set()
        for line in self.text.splitlines():
            m = re.match(r"--\s*(database|sqlite-schema|parity):\s*(.*\S)\s*$", line)
            if not m:
                continue
            key, value = m.groups()
            if key == "database":
                self.database = value
            elif key == "sqlite-schema":
                self.sqlite_schema = os.path.normpath(os.path.join(os.path.dirname(path), value))
            else:
                words = value.split()
                if words[:2] == ["rename", "table"] and len(words) == 4:
                    self.table_renames[words[2]] = words[3]
                elif words[:2] == ["rename", "column"] and len(words) == 4:
                    table, column = words[2].split(".")
                    self.column_renames[(table, column)] = words[3]
                elif words[0] == "primary-key" and len(words) == 2:
                    self.pk_promotions.add(words[1])
                elif words[0] == "type" and len(words) == 2:
                    self.type_changes.add(tuple(words[1].split(".")))
                else:
                    raise ValueError(f"{path}: unknown annotation: {line}")
        if self.database is None:
            raise ValueError(f"{path}: missing `-- database:` annotation")

    @property
    def relpath(self):
        return os.path.relpath(self.path, MONONOKE_ROOT)

    @property
    def sqlite_path(self):
        """The SQLite schema file this one mirrors, if it is a .sql file."""
        d, name = os.path.split(self.path)
        path = os.path.join(d, name.replace("mysql-", "sqlite-", 1))
        return path if os.path.exists(path) else None

    def statements(self):
        return split_statements(self.text)


def find_schema_files(root=MONONOKE_ROOT, prefix="mysql-"):
    """All `<prefix>*.sql` files under `schemas/` or `schema/` directories."""
    found = []
    for dirpath, dirnames, filenames in os.walk(root):
        dirnames[:] = sorted(d for d in dirnames if d not in SKIP_DIRS)
        if os.path.basename(dirpath) not in ("schemas", "schema"):
            continue
        for name in sorted(filenames):
            if name.startswith(prefix) and name.endswith(".sql"):
                found.append(os.path.join(dirpath, name))
    return found


def load_schema_files(root=MONONOKE_ROOT):
    return [SchemaFile(p) for p in find_schema_files(root)]


def initial_migration_text(group, files):
    """The first migration of a group: its schema files, concatenated."""
    out = [
        LICENSE_HEADER,
        f"-- Initial schema of the `{group}` database.\n"
        "-- Generated by sync_migrations.py from the mysql-*.sql files listed below;\n"
        "-- do not edit.\n",
    ]
    for f in sorted(files, key=lambda f: f.relpath):
        out.append(f"\n-- {f.relpath}\n\n")
        out.append(";\n\n".join(f.statements()) + ";\n")
    return "".join(out)


class Migration:
    def __init__(self, group, path):
        self.group = group
        self.path = path
        name = os.path.basename(path)
        m = re.fullmatch(r"(\d+)_([A-Za-z0-9_]+)\.sql", name)
        if not m:
            raise ValueError(f"{path}: migration files are named <number>_<name>.sql")
        self.version = int(m.group(1))
        self.name = m.group(2)
        with open(path, encoding="utf-8") as f:
            self.text = f.read()
        self.checksum = hashlib.sha256(self.text.encode()).hexdigest()

    def statements(self):
        return split_statements(self.text)


def load_migrations(migrations_dir=MIGRATIONS_DIR):
    """{group: [Migration, ...]} with versions checked to be 1..n."""
    groups = {}
    for group in sorted(os.listdir(migrations_dir)):
        gdir = os.path.join(migrations_dir, group)
        if not os.path.isdir(gdir):
            continue
        migrations = sorted(
            (Migration(group, os.path.join(gdir, n)) for n in os.listdir(gdir) if n.endswith(".sql")),
            key=lambda m: m.version,
        )
        versions = [m.version for m in migrations]
        if versions != list(range(1, len(versions) + 1)):
            raise ValueError(f"{gdir}: migration versions must be 1..n without gaps, found {versions}")
        groups[group] = migrations
    return groups


def created_tables(statements):
    """Names of the tables a list of statements creates."""
    tables = []
    for stmt in statements:
        m = re.match(r"CREATE\s+TABLE\s+(?:IF\s+NOT\s+EXISTS\s+)?[`'\"]?(\w+)[`'\"]?", stmt, re.I)
        if m:
            tables.append(m.group(1))
    return tables


def add_connection_args(ap):
    g = ap.add_argument_group("connection")
    g.add_argument("--host", default=os.environ.get("MYSQL_HOST", "127.0.0.1"))
    g.add_argument("--port", type=int, default=int(os.environ.get("MYSQL_PORT", "3306")))
    g.add_argument("--user", default=os.environ.get("MYSQL_USER"), help="user name (or use --user-file)")
    g.add_argument("--user-file", help="file holding the user name")
    g.add_argument("--password-file", help="file holding the password")
    g.add_argument(
        "--tls",
        choices=["disabled", "required", "verify-ca", "verify-identity"],
        default=None,
        help="required: encrypt without verifying the server; verify-ca: also check the "
        "certificate chain; verify-identity: also check the host name. "
        "Default: verify-identity when --tls-ca is given, else required",
    )
    g.add_argument("--tls-ca", help="PEM file with the CA certificate(s) that signed the server certificate")


def _read_secret(path):
    with open(path, encoding="utf-8") as f:
        return f.read().strip("\r\n")


def connect(args, database=None, autocommit=True):
    import pymysql

    user = _read_secret(args.user_file) if args.user_file else args.user
    if not user:
        raise SystemExit("give --user or --user-file")
    password = _read_secret(args.password_file) if args.password_file else os.environ.get("MYSQL_PASSWORD", "")
    tls = args.tls or ("verify-identity" if args.tls_ca else "required")
    kwargs = {}
    if tls == "disabled":
        kwargs["ssl_disabled"] = True
    else:
        # Without --tls-ca the verifying modes use the system trust store.
        ctx = ssl.create_default_context(cafile=args.tls_ca)
        if tls == "required":
            ctx.check_hostname = False
            ctx.verify_mode = ssl.CERT_NONE
        elif tls == "verify-ca":
            ctx.check_hostname = False
        kwargs["ssl"] = ctx
    return pymysql.connect(
        host=args.host,
        port=args.port,
        user=user,
        password=password,
        database=database,
        charset="utf8mb4",
        autocommit=autocommit,
        **kwargs,
    )
