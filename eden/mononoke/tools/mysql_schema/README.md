# MySQL schema for Mononoke

Mononoke keeps its metadata in SQL. With SQLite the tables are created when a
database is opened. With MySQL nothing creates them: the schema has to be
applied before the server starts, with the tools in this directory.

## Where the schema lives

* `<crate>/schemas/mysql-<name>.sql`, beside each `sqlite-<name>.sql`, is the
  MySQL 8 schema for the same tables. Its header says which database the
  tables belong to (`-- database: <group>`) and declares every deliberate
  difference from the SQLite schema (`-- parity: ...`).
* `migrations/<group>/NNNN_<name>.sql` is the ordered set of migrations a
  deployment applies. `0001_initial.sql` is generated from the `mysql-*.sql`
  files by `sync_migrations.py`.

## Databases

A group is a key of the metadata database config (`production`, `bookmarks`,
`commit_graph`, `bonsai_hg_mapping`, `commit_derived_data_mapping`), or one of
the databases configured outside it (`ephemeral_blobstore`,
`ephemeral_commits`, `blobstore_wal`, `sqlblob`). Each group needs a MySQL
database, and the storage config must point the key at it.

Groups may share a database, with one exception: `production` (commit cloud)
and `bookmarks` both define a table named `bookmarks`, so they need two
databases. The smallest layout is therefore two databases on one server:

    production, commit_graph, bonsai_hg_mapping, commit_derived_data_mapping -> mononoke
    bookmarks                                                              -> mononoke_bookmarks

## Applying migrations

    pip install 'pymysql[rsa]'
    ./migrate.py --host db.example --user-file /secrets/user --password-file /secrets/password \
        --tls-ca /secrets/server-ca.pem \
        apply --create-databases \
        production=mononoke commit_graph=mononoke bonsai_hg_mapping=mononoke \
        commit_derived_data_mapping=mononoke bookmarks=mononoke_bookmarks

`apply` records each applied migration in the table `schema_migrations` of the
database, is safe to re-run, and takes a lock so that concurrent runs wait for
each other. `status` shows what is applied and exits 3 while migrations are
pending. `--create-databases` needs the `CREATE` privilege on the server;
without it the databases must already exist.

## Pointing Mononoke at the databases

In the storage config, use the `oss_remote` metadata variant. Every key takes
a host, a port, a database and two secret references:

    [main.metadata.oss_remote]
    primary = { host = "db.example", port = 3306, database = "mononoke", user_secret = "file:///secrets/user", password_secret = "file:///secrets/password" }
    filenodes = { host = "db.example", port = 3306, database = "mononoke", user_secret = "file:///secrets/user", password_secret = "file:///secrets/password" }
    mutation = { ... as primary ... }
    sparse_profiles = { ... as primary ... }
    derived_data_mapping = { ... as primary ... }
    bookmarks = { host = "db.example", port = 3306, database = "mononoke_bookmarks", user_secret = "file:///secrets/user", password_secret = "file:///secrets/password" }

`production`, `commit_graph` and `bonsai_hg_mapping` default to `primary`.

A secret reference is `file:///absolute/path`: the file holds the user name or
the password, and one trailing newline is ignored. Nothing else is accepted.
The files are read when a process first uses a database (and again whenever a
store is constructed later); connections already pooled keep the credentials
they were opened with. To rotate a password without downtime, keep the old one
valid while the servers restart (`ALTER USER ... IDENTIFIED BY ... RETAIN
CURRENT PASSWORD`, then `DISCARD OLD PASSWORD`).

Connection settings that the storage config cannot express are process-wide
environment variables:

| Variable | Meaning | Default |
|---|---|---|
| `MONONOKE_MYSQL_TLS_MODE` | `disabled` (plaintext), `required` (encrypt without verifying the server), `verify-ca`, `verify-identity` | `verify-identity`; `required` for a loopback host when no CA is given |
| `MONONOKE_MYSQL_TLS_CA` | PEM file with the CA certificates to trust instead of the system ones | none |
| `MONONOKE_MYSQL_POOL_MAX` | most connections per pool | 50 |
| `MONONOKE_MYSQL_POOL_MIN` | idle connections a pool keeps open | 2 |
| `MONONOKE_MYSQL_POOL_IDLE_TIMEOUT_MS` | how long further idle connections stay open | 60000 |
| `MONONOKE_MYSQL_CONN_MAX_AGE_MS` | connections are replaced at this age; 0 for never | 1800000 |
| `MONONOKE_MYSQL_CONNECT_TIMEOUT_MS` | time allowed for the first connection to a database | 10000 |
| `MONONOKE_MYSQL_QUERY_TIMEOUT_MS` | server-side limit for a `SELECT`; 0 for none | 10000 |

A process has one pool per database, shared by all stores, plus one with
READ COMMITTED sessions for the stores that ask for it (commit graph and hg
mutation writes), and read-only pools instead when it runs with read-only
storage. Size `max_connections` on the server for
`processes x databases x 2 x MONONOKE_MYSQL_POOL_MAX` at worst.

The server needs no special settings: the connector sets the session time
zone, collation and isolation level itself, and the schema fixes the table
collation.

## Running tests against MySQL

Unit tests of the SQL-backed stores, with every store getting a fresh
database (dropped by you afterwards: `mononoke_test_%`):

    ./prepare_test_schemas.py /tmp/mononoke-test-schemas
    export RUSTFLAGS="--cfg mononoke_test_mysql"
    export MONONOKE_TEST_MYSQL_HOST=127.0.0.1
    export MONONOKE_TEST_MYSQL_USER_SECRET=file:///path/to/user
    export MONONOKE_TEST_MYSQL_PASSWORD_SECRET=file:///path/to/password
    export MONONOKE_TEST_MYSQL_SCHEMA_DIR=/tmp/mononoke-test-schemas
    cargo test -p dbbookmarks -p sql_commit_graph_storage ...

The redirection is compiled only into builds made with that `RUSTFLAGS`
setting, so that no environment variable can move the stores of a server
binary. In such a build `MONONOKE_TEST_MYSQL_SCHEMA_DIR` is the switch:
without it the tests use SQLite. Stores whose tests open SQLite themselves
are not redirected.

The host, port and secret variables (not the schema directory) also make the
integration test harness keep the metadata in MySQL: it writes an `oss_remote`
metadata config, and points a deployment that a test creates with Monolode at
the same databases. Two more variables hold command lines, interpreter and
connection options included:

* `MONONOKE_TEST_MYSQL_MIGRATE`: `migrate.py`. Each test then gets its own
  pair of databases, created and migrated when it first renders a config.
* `MONONOKE_TEST_MYSQL_SQL`: `run_sql.py`. Tests look at and seed the metadata
  with `sqlite3 <metadata file> <SQL>`; with this set those calls run against
  the test's MySQL databases instead, except for tables that stay in the
  SQLite file (the ephemeral store, the async request queue).

A fixture that ships a SQLite metadata file does not work this way.

## Changing the schema

1. Edit the `sqlite-*.sql` and `mysql-*.sql` files.
2. Add `migrations/<group>/NNNN_<name>.sql` with the statements that take an
   existing database from the previous version to the new one. MySQL commits
   every DDL statement, so write it to be harmless when run twice.
3. Run the checks below.

## Checks

All of them need a MySQL 8 server; a throwaway one is enough:

    podman run -d --name mononoke-mysql -p 127.0.0.1:3306:3306 \
        -e MYSQL_ROOT_PASSWORD=secret docker.io/library/mysql:8.4

* `sync_migrations.py --check`: `0001_initial.sql` is up to date (no server
  needed).
* `check_parity.py`: creates every schema on SQLite and on MySQL and fails if
  a table, column, primary key or unique key exists on one side only, if a
  SQLite index has no MySQL counterpart, or if the migrations do not produce
  the schema of the `mysql-*.sql` files.
* `check_queries.py`: runs the MySQL text of every query declared with
  `mononoke_queries!` against the schema (inside transactions that are rolled
  back) and fails if the server rejects one that is not listed in
  `known_query_failures.txt`.
  It also fails for a query whose list parameter could reach the server
  empty (`empty_lists.py`): stock MySQL rejects `IN ()`.
* `extract_queries.py`: prints those queries as JSON.
