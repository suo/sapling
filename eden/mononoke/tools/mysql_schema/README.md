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
* `extract_queries.py`: prints those queries as JSON.
