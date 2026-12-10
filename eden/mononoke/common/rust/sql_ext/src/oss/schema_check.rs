/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

//! Refuse a MySQL database whose schema is not the one this build expects.
//!
//! Nothing creates tables in MySQL as a store is opened; a deployment job
//! applies the migrations of `tools/mysql_schema`. That tool records what it
//! applied in the table `schema_migrations` of each database, and this build
//! carries the newest version of every group of tables (`MANIFEST`, generated
//! from the migrations). A store whose tables are in a group that is missing
//! from its database, behind, or left half applied is not opened: its
//! queries would fail, or work against the wrong keys.

use std::collections::BTreeSet;
use std::collections::HashMap;
use std::sync::LazyLock;

use anyhow::Context;
use anyhow::Result;
use anyhow::bail;
use mysql_async::prelude::Queryable;

use super::mysql::PoolHandle;

static MANIFEST: &str = include_str!("../../../../../tools/mysql_schema/migrations/MANIFEST");

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) enum SchemaCheck {
    /// The database must be at the expected version, or past it: a later
    /// migration has to keep the release before it working.
    Compatible,
    /// The database must be at exactly the expected version.
    Strict,
    Off,
}

/// What a database has: per group, its newest migration and whether all of
/// its migrations finished.
pub(crate) type SchemaVersions = HashMap<String, (u32, bool)>;

struct Expected {
    /// Newest migration of each group.
    versions: HashMap<&'static str, u32>,
    /// Group of each table, by the name the SQLite schema gives it.
    groups: HashMap<&'static str, &'static str>,
}

static EXPECTED: LazyLock<Expected> = LazyLock::new(|| parse_manifest(MANIFEST));

fn parse_manifest(manifest: &'static str) -> Expected {
    let mut expected = Expected {
        versions: HashMap::new(),
        groups: HashMap::new(),
    };
    for line in manifest.lines() {
        let words: Vec<&str> = line.split_whitespace().collect();
        match words.as_slice() {
            ["group", group, version] => {
                let version = version.parse().expect("MANIFEST: bad version");
                expected.versions.insert(group, version);
            }
            ["table", group, _mysql_table, sqlite_table] => {
                expected.groups.insert(sqlite_table, group);
            }
            // Column widths are for `widths`.
            [] | ["column", ..] => {}
            [first, ..] if first.starts_with('#') => {}
            _ => panic!("MANIFEST: bad line {line:?}"),
        }
    }
    expected
}

/// The tables a SQLite schema creates.
fn created_tables(sqlite_schema: &str) -> Vec<&str> {
    let mut tables = Vec::new();
    let mut words = sqlite_schema.split_whitespace().peekable();
    while let Some(word) = words.next() {
        if !word.eq_ignore_ascii_case("CREATE") {
            continue;
        }
        if !words.next().is_some_and(|w| w.eq_ignore_ascii_case("TABLE")) {
            continue;
        }
        if words.peek().is_some_and(|w| w.eq_ignore_ascii_case("IF")) {
            // IF NOT EXISTS
            words.nth(2);
        }
        if let Some(name) = words.next() {
            let name = name.split('(').next().unwrap_or(name);
            tables.push(name.trim_matches(|c| c == '`' || c == '"' || c == '\''));
        }
    }
    tables
}

fn compare(
    mode: SchemaCheck,
    database: &str,
    groups: &BTreeSet<&str>,
    have: &SchemaVersions,
    expected: &Expected,
) -> Result<()> {
    for group in groups {
        let want = expected.versions[group];
        let fix = format!(
            "apply the migrations (tools/mysql_schema/migrate.py apply {group}=<database>), \
             or set MONONOKE_MYSQL_SCHEMA_CHECK=off to run regardless"
        );
        match have.get(*group) {
            None => bail!(
                "{database} does not have the tables of schema group `{group}` \
                 (this server expects version {want}): {fix}"
            ),
            Some((version, false)) => bail!(
                "{database}: a migration of schema group `{group}` stopped half way \
                 (at version {version}, this server expects version {want}): {fix}"
            ),
            Some((version, true)) if *version < want => bail!(
                "{database}: schema group `{group}` is at version {version}, \
                 this server expects version {want}: {fix}"
            ),
            Some((version, true)) if *version > want => match mode {
                SchemaCheck::Strict => bail!(
                    "{database}: schema group `{group}` is at version {version}, \
                     this server expects version {want} and MONONOKE_MYSQL_SCHEMA_CHECK is strict: \
                     deploy a server built for that schema"
                ),
                _ => tracing::warn!(
                    "{}: schema group `{}` is at version {}, newer than the version {} this server was built for",
                    database,
                    group,
                    version,
                    want
                ),
            },
            Some(_) => {}
        }
    }
    Ok(())
}

async fn read_versions(handle: &PoolHandle) -> Result<SchemaVersions> {
    let mut conn = handle.pool().get_conn().await?;
    let rows: Result<Vec<(String, u32, i64)>, _> = conn
        .query(
            "SELECT schema_group, MAX(version), CAST(SUM(state <> 'applied') AS SIGNED) \
             FROM schema_migrations GROUP BY schema_group",
        )
        .await;
    match rows {
        Ok(rows) => Ok(rows
            .into_iter()
            .map(|(group, version, unfinished)| (group, (version, unfinished == 0)))
            .collect()),
        // ER_NO_SUCH_TABLE: nothing was ever applied here.
        Err(mysql_async::Error::Server(err)) if err.code == 1146 => Ok(HashMap::new()),
        Err(err) => Err(err.into()),
    }
}

/// Check that the database behind `handle` has the schema that a store with
/// this SQLite schema needs.
pub(crate) async fn check(
    mode: SchemaCheck,
    handle: &PoolHandle,
    sqlite_schema: &str,
) -> Result<()> {
    if mode == SchemaCheck::Off {
        return Ok(());
    }
    let groups: BTreeSet<&str> = created_tables(sqlite_schema)
        .into_iter()
        .filter_map(|table| EXPECTED.groups.get(table).copied())
        .collect();
    if groups.is_empty() {
        return Ok(());
    }
    let database = handle.key.describe();
    let have = handle
        .schema
        .get_or_try_init(|| read_versions(handle))
        .await
        .with_context(|| format!("while reading the schema version of {database}"))?;
    compare(mode, &database, &groups, have, &EXPECTED)
}

#[cfg(test)]
mod tests {
    use mononoke_macros::mononoke;

    use super::*;

    const TEST_MANIFEST: &str = "# comment\ngroup bookmarks 2\ngroup production 1\n\
        table bookmarks bookmarks bookmarks\ntable bookmarks bookmarks_update_log bookmarks_update_log\n\
        table production bookmarks workspacebookmarks\ntable production phases phases\n";

    fn check_with(mode: SchemaCheck, tables: &[&str], have: &[(&str, u32, bool)]) -> Result<()> {
        let expected = parse_manifest(TEST_MANIFEST);
        let groups = tables.iter().map(|table| expected.groups[table]).collect();
        let have = have
            .iter()
            .map(|(group, version, done)| (group.to_string(), (*version, *done)))
            .collect();
        compare(mode, "MySQL database `db`", &groups, &have, &expected)
    }

    #[mononoke::test]
    fn the_shipped_manifest_parses() {
        assert!(EXPECTED.versions["bookmarks"] >= 2);
        assert_eq!(EXPECTED.groups["bookmarks_update_log"], "bookmarks");
        // Two tables are called `bookmarks` in MySQL; SQLite tells them apart.
        assert_eq!(EXPECTED.groups["bookmarks"], "bookmarks");
        assert_eq!(EXPECTED.groups["workspacebookmarks"], "production");
        for group in EXPECTED.groups.values() {
            assert!(EXPECTED.versions.contains_key(group), "{group}");
        }
    }

    #[mononoke::test]
    fn finds_the_tables_of_a_sqlite_schema() {
        let schema = "-- c\nCREATE TABLE IF NOT EXISTS `a` (\n  `id` INT\n);\ncreate table b(id INT);\n\
                      CREATE INDEX IF NOT EXISTS `i` ON `a` (`id`);\nCREATE TABLE \"c\" (x);";
        assert_eq!(created_tables(schema), ["a", "b", "c"]);
    }

    #[mononoke::test]
    fn a_database_that_is_behind_is_refused() {
        use SchemaCheck::*;
        let ok = [("bookmarks", 2, true), ("production", 1, true)];
        assert!(check_with(Compatible, &["bookmarks", "phases"], &ok).is_ok());
        assert!(check_with(Strict, &["bookmarks", "phases"], &ok).is_ok());

        let err = check_with(Compatible, &["bookmarks_update_log"], &[("bookmarks", 1, true)])
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("schema group `bookmarks` is at version 1")
                && err.contains("expects version 2"),
            "{err}"
        );

        let err = check_with(Compatible, &["phases"], &[("bookmarks", 2, true)])
            .unwrap_err()
            .to_string();
        assert!(err.contains("does not have the tables of schema group `production`"), "{err}");

        let err = check_with(Compatible, &["bookmarks"], &[("bookmarks", 2, false)])
            .unwrap_err()
            .to_string();
        assert!(err.contains("stopped half way"), "{err}");
        // A store is not held to groups it does not use.
        assert!(check_with(Strict, &["phases"], &[("production", 1, true)]).is_ok());
    }

    #[mononoke::test]
    fn a_database_that_is_ahead_is_refused_only_when_strict() {
        use SchemaCheck::*;
        let ahead = [("bookmarks", 3, true)];
        assert!(check_with(Compatible, &["bookmarks"], &ahead).is_ok());
        let err = check_with(Strict, &["bookmarks"], &ahead).unwrap_err().to_string();
        assert!(err.contains("is at version 3") && err.contains("expects version 2"), "{err}");
    }
}
