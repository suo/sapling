# MySQL schema for Mononoke

Mononoke keeps its metadata in SQL. With SQLite the tables are created when a
database is opened. With MySQL nothing creates them: the schema has to be
applied before the server starts, with the tools in this directory. A server
checks that it was (see "The schema check").

## Where the schema lives

* `<crate>/schemas/mysql-<name>.sql`, beside each `sqlite-<name>.sql`, is the
  MySQL 8 schema for the same tables. Its header says which database the
  tables belong to (`-- database: <group>`) and declares every deliberate
  difference from the SQLite schema (`-- parity: ...`).
* `migrations/<group>/NNNN_<name>.sql` is the ordered set of migrations a
  deployment applies. `0001_initial.sql` is the schema as it first was,
  generated once from the `mysql-*.sql` files; later migrations are written
  by hand. A migration is never edited once it exists.
* `migrations/MANIFEST` is generated from both by `sync_migrations.py`: the
  newest migration of each group, the group of each table, and how much each
  column holds. The server's MySQL connector is built with it.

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
    ./migrate.py --host db.example --user-file /secrets/admin-user --password-file /secrets/admin-password \
        apply --create-databases \
        production=mononoke commit_graph=mononoke bonsai_hg_mapping=mononoke \
        commit_derived_data_mapping=mononoke bookmarks=mononoke_bookmarks

* `apply` records what it applied in the table `schema_migrations` of the
  database, is safe to re-run, and takes a lock so that concurrent runs wait
  for each other. `status` shows what is applied and exits 3 while migrations
  are pending.
* It needs a user that may create and alter tables in the databases, and
  with `--create-databases` create them. The servers need less: `SELECT`,
  `INSERT`, `UPDATE` and `DELETE` on the databases. Use two users.
* The server's certificate and host name are verified against the system
  trust store, or against `--tls-ca`. Only a loopback host without `--tls-ca`
  is not verified. `--tls` overrides this (`required` encrypts without
  verifying, `disabled` is plaintext).
* Nothing is created over something that exists. A table that a migration
  creates must not be there already: `apply` refuses a database that holds a
  group with a table of the same name, or such a table from anywhere else.
* MySQL commits every DDL statement by itself, so progress is recorded after
  every statement. A migration that fails half way stays `applying`, and the
  next `apply` resumes it after the last statement that is recorded; its file
  may be corrected from the failed statement on, not before. If the tool was
  killed between a statement taking effect and that being recorded, the
  statement fails when it is run again: look at the database, then say how
  many statements of the migration have taken effect with
  `migrate.py resolve GROUP=DATABASE VERSION STATEMENTS`.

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
the password, and one trailing newline is ignored. Nothing else is accepted,
and what is rejected is not printed. A file that every user may write is
refused; one that every user may read is logged as a warning. The files are
read whenever a store is constructed. When they have changed, stores
constructed from then on get a new pool, and the old one is closed once no
store uses it; stores that exist keep the pool, and the credentials, they
have. To rotate a password without downtime, keep the old one valid while the
servers restart (`ALTER USER ... IDENTIFIED BY ... RETAIN CURRENT PASSWORD`,
then `DISCARD OLD PASSWORD`).

Connection settings that the storage config cannot express are process-wide
environment variables:

| Variable | Meaning | Default |
|---|---|---|
| `MONONOKE_MYSQL_TLS_MODE` | `disabled` (plaintext), `required` (encrypt without verifying the server), `verify-ca`, `verify-identity` | `verify-identity`; `required` for a loopback host when no CA is given |
| `MONONOKE_MYSQL_TLS_CA` | PEM file with the CA certificates to trust instead of the system ones | none |
| `MONONOKE_MYSQL_POOL_MAX` | most connections per pool | 50 |
| `MONONOKE_MYSQL_POOL_MIN` | idle connections a pool keeps open | 2, or the maximum if smaller |
| `MONONOKE_MYSQL_POOL_IDLE_TIMEOUT_MS` | how long further idle connections stay open | 60000 |
| `MONONOKE_MYSQL_CONN_MAX_AGE_MS` | connections are replaced at this age; 0 for never | 1800000 |
| `MONONOKE_MYSQL_CONNECT_TIMEOUT_MS` | time allowed to get a connection: waiting for a free one when the pool is at its limit, and opening a new one | 10000 |
| `MONONOKE_MYSQL_QUERY_TIMEOUT_MS` | server-side limit for a `SELECT`; 0 for none | 10000 |
| `MONONOKE_MYSQL_WRITE_TIMEOUT_MS` | how long a statement that changes data may take; 0 for no limit | 60000 |
| `MONONOKE_MYSQL_SCHEMA_CHECK` | `compatible`, `strict` or `off` (see "The schema check") | `compatible` |

A process has one pool per database, shared by all stores, plus one with
READ COMMITTED sessions for the stores that ask for it (commit graph and hg
mutation writes), and read-only pools instead when it runs with read-only
storage. Size `max_connections` on the server for
`processes x databases x 2 x MONONOKE_MYSQL_POOL_MAX` at worst.

### What the connector does not leave to the server

Every session sets its own `sql_mode` (MySQL 8's default: strict, and with
the quoting rules the query layer writes literals for), isolation level
(REPEATABLE READ, or READ COMMITTED for the pools above), time zone (UTC) and
character set and collation. Changing the server's defaults for these does
not change what Mononoke's sessions do. The schema fixes the collation of the
tables. Sessions also allow the optimizer 256 MiB to plan lookups of long
lists of ids (`range_optimizer_max_mem_size`); with the server's default a
list of more than about 30000 ids is answered by reading the whole
repository's rows.

Two server settings are left alone and must have their defaults:
`auto_increment_increment = 1` (repository ids are allocated as a run of
consecutive values; a session may not change it without a privilege), and a
`max_allowed_packet` large enough for the longest statement (64 MiB by
default: a lookup of about 900,000 commit ids, which are written into the
statement text).

### Limits and retries

* A statement outside a transaction, and the start of a transaction, waits at
  most the connect timeout for the pool to have a connection to give, and
  then at most that long again plus the statement's own limit (the query
  timeout for a read, the write timeout for a write) for connecting and the
  answer. Past that the caller gets an error; for a write it says that the
  statement may or may not have been applied.
* A statement outside a transaction is tried once more, after 10 to 15
  seconds, when it is known not to have taken effect: a deadlock, a read-only
  server, a connection that could not be made. After a connection that broke
  while the statement may have been running, only a read is tried again.
  Statements inside a transaction are not retried; whoever owns the
  transaction decides.
* When a server answers that it is read-only, as a primary does after another
  took over, the pool closes its connections to that server, so that the next
  ones are made to whatever the host name leads to now.
* The client library sets the TCP keepalive idle time (60 seconds) but has no
  way to set the probe interval and count, nor a connect timeout of its own.
  The limits above bound what a caller waits; how long a dead connection
  keeps its place in the pool is up to the kernel
  (`net.ipv4.tcp_keepalive_intvl`, `tcp_keepalive_probes`, `tcp_retries2`),
  which a deployment can lower for the server's network namespace.

### Values that do not fit their column

SQLite has no column lengths; MySQL does. In strict mode a value that is too
long is an error, except in `INSERT IGNORE`, where MySQL stores it cut short
and reports success. The connector therefore checks the values of every
`INSERT IGNORE` against the column widths in `MANIFEST` before sending it,
and fails instead. A bookmark name is at most 512 characters, a path in the
filenodes tables at most 4096 bytes, and so on, as the `mysql-*.sql` files
say.

### The schema check

When a store is constructed on a MySQL database, the connector reads
`schema_migrations` and compares it with the `MANIFEST` it was built with,
for the groups that hold the store's tables. The store is not constructed,
and the server does not start, when a group is missing from the database, is
behind the version the build expects, or has a migration that stopped half
way; the error names the group and both versions. A database that is ahead
is accepted with a warning, so that migrations can be applied before the
servers that need them are rolled out; a migration therefore has to keep the
release before it working. `MONONOKE_MYSQL_SCHEMA_CHECK=strict` refuses a
database that is ahead too; `off` skips the check.

### Bookmark update log ids

The ids of `bookmarks_update_log` are allocated per repository, and the
schema makes `(repo_id, id)` unique: of two concurrent bookmark moves that
picked the same id, the second fails when it adds its log row and is tried
again, after a short random pause. The knobs
`scm/mononoke_bookmark_log_migration:bookmark_log_ids_by_name` (and its
`mrls_` twin) switch to ids allocated per bookmark name, which repeat within
a repository. They are off by default and must stay off with this schema;
before turning them on, replace the unique key by a plain index in a new
migration and turn the guard knobs of the same family on.

A database that ran with concurrent writers before that key existed may
hold an id twice. The migration that adds the key then fails with a
duplicate entry and changes nothing; find the rows with
`SELECT repo_id, id, COUNT(*) FROM bookmarks_update_log GROUP BY repo_id, id HAVING COUNT(*) > 1`,
give all but one of each a new id above the largest, and run `apply` again.

### What is not in MySQL

Only the metadata config has the `oss_remote` variant. The ephemeral store
(snapshots, `sl snapshot`) and the async request queue keep their tables in
the local SQLite file of each server, whatever the metadata config says.
With one server that works. With more than one, a snapshot exists only on
the server that took it, and a request queued on one server is not seen by
a worker on another: do not run those features behind a load balancer until
their databases have a remote option too.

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
are not redirected. The same build has a test of bookmark moves from several
processes at once (`dbbookmarks`, `mysql_concurrency`).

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

1. Edit the `sqlite-*.sql` and `mysql-*.sql` files. Derive keys from what the
   queries need (the target of an upsert or `INSERT IGNORE`, a
   compare-and-swap, ids that readers follow), not from the SQLite file
   alone: it is a test fixture and may have fewer. Declare a key that SQLite
   lacks with `-- parity: stricter-key`.
2. Add `migrations/<group>/NNNN_<name>.sql` with the statements that take an
   existing database from the previous version to the new one, without
   `IF EXISTS` or `IF NOT EXISTS`. It must leave the previous release
   working: servers of that release run against it until they are replaced.
3. Run `sync_migrations.py` and the checks below, and rebuild: the servers
   expect the new version from then on.

## Checks

All but the first need a MySQL 8 server; a throwaway one is enough:

    podman run -d --name mononoke-mysql -p 127.0.0.1:3306:3306 \
        -e MYSQL_ROOT_PASSWORD=secret docker.io/library/mysql:8.4

* `sync_migrations.py --check`: every group has migrations and `MANIFEST` is
  up to date.
* `check_parity.py`: creates every schema on SQLite and on MySQL and fails if
  a table, column, primary key or unique key exists on one side only (unless
  declared), if a SQLite index has no MySQL counterpart, if a column is
  shorter, longer or narrower than SQLite declares it, if a character column
  has another collation than `utf8mb4_0900_bin`, if a key covers only a
  prefix of a column, if the columns in `MANIFEST` are not the ones the
  server has, or if the migrations do not produce the schema of the
  `mysql-*.sql` files.
* `check_queries.py`: runs the MySQL text of every query declared with
  `mononoke_queries!` against the schema (inside transactions that are rolled
  back) and fails if the server rejects one (`known_query_failures.txt` is
  for exceptions and is empty). It also fails for a query whose list
  parameter could reach the server empty (`empty_lists.py`: stock MySQL
  rejects `IN ()`), and for an `INSERT IGNORE` whose values could not be
  checked against the column widths (`insert_ignore.py`).
* `extract_queries.py`: prints those queries as JSON.
