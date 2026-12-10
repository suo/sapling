/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

//! Values that are too long for their column, in `INSERT IGNORE`.
//!
//! In strict mode MySQL rejects a value that does not fit its column, except
//! in a statement with `IGNORE`: there it stores the value cut short and
//! reports success. SQLite has no column lengths at all. So before an
//! `INSERT IGNORE` goes to a stock MySQL server, `mononoke_queries!` checks
//! its values against what the columns hold (`MANIFEST`, generated from the
//! schema) and fails instead of sending a value that would be cut.
//!
//! The statement has to be written the plain way for this:
//! `{insert_or_ignore} INTO table (columns) VALUES {values}`, or
//! `VALUES ({a}, {b})` with one parameter per column.
//! `tools/mysql_schema/check_queries.py` fails for one that is not.

use std::collections::HashMap;
use std::sync::LazyLock;

use anyhow::Result;
use anyhow::bail;
use mysql_async::Value;
use sql::QueryParameter;

static MANIFEST: &str = include_str!("../../../../../tools/mysql_schema/migrations/MANIFEST");

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum Unit {
    Chars,
    Bytes,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Column {
    name: &'static str,
    /// How much the column holds, if it is a string.
    limit: Option<(usize, Unit)>,
}

/// The columns of each table, in order. Two databases have a table of the
/// same name with other columns, hence the list.
static TABLES: LazyLock<HashMap<&'static str, Vec<Vec<Column>>>> =
    LazyLock::new(|| parse_manifest(MANIFEST));

fn parse_manifest(manifest: &'static str) -> HashMap<&'static str, Vec<Vec<Column>>> {
    let mut by_group_and_table: Vec<((&str, &str), Vec<Column>)> = Vec::new();
    for line in manifest.lines() {
        let words: Vec<&str> = line.split_whitespace().collect();
        let (group, table, name, limit) = match words.as_slice() {
            ["column", group, table, name, "-"] => (*group, *table, *name, None),
            ["column", group, table, name, limit, unit] => {
                let unit = match *unit {
                    "chars" => Unit::Chars,
                    "bytes" => Unit::Bytes,
                    _ => panic!("MANIFEST: bad line {line:?}"),
                };
                let limit = limit.parse().expect("MANIFEST: bad column width");
                (*group, *table, *name, Some((limit, unit)))
            }
            _ => continue,
        };
        let column = Column { name, limit };
        match by_group_and_table.last_mut() {
            Some((key, columns)) if *key == (group, table) => columns.push(column),
            _ => by_group_and_table.push(((group, table), vec![column])),
        }
    }
    let mut tables: HashMap<&str, Vec<Vec<Column>>> = HashMap::new();
    for ((_group, table), columns) in by_group_and_table {
        tables.entry(table).or_default().push(columns);
    }
    tables
}

/// What the values of one `INSERT IGNORE` statement may hold.
#[derive(Debug, Default)]
pub struct ColumnLimits {
    table: String,
    /// For `VALUES {values}`: the column of each field of a row.
    by_position: Vec<Option<Column>>,
    /// For `VALUES ({a}, {b})`: the column of each parameter.
    by_parameter: HashMap<String, Column>,
}

/// `INSERT IGNORE INTO table [(columns)] VALUES rest`, taken apart.
struct IgnoredInsert<'a> {
    table: &'a str,
    columns: Option<Vec<&'a str>>,
    values: &'a str,
}

fn unquote(name: &str) -> &str {
    name.trim().trim_matches('`')
}

fn parse(sql: &str) -> Option<IgnoredInsert<'_>> {
    let sql = sql.trim_start();
    let rest = sql
        .strip_prefix("{insert_or_ignore}")
        .or_else(|| strip_keywords(sql, &["INSERT", "IGNORE"]))?;
    let rest = strip_keywords(rest, &["INTO"])?.trim_start();
    let end = rest.find(|c: char| c.is_whitespace() || c == '(')?;
    let table = unquote(&rest[..end]);
    let rest = rest[end..].trim_start();
    let (columns, rest) = match rest.strip_prefix('(') {
        Some(list) => {
            let (list, rest) = list.split_once(')')?;
            (Some(list.split(',').map(unquote).collect()), rest)
        }
        None => (None, rest),
    };
    let values = strip_keywords(rest, &["VALUES"])?.trim();
    Some(IgnoredInsert {
        table,
        columns,
        values,
    })
}

fn strip_keywords<'a>(mut sql: &'a str, keywords: &[&str]) -> Option<&'a str> {
    for keyword in keywords {
        sql = sql.trim_start();
        let word = sql.get(..keyword.len())?;
        if !word.eq_ignore_ascii_case(keyword) {
            return None;
        }
        sql = &sql[keyword.len()..];
    }
    Some(sql)
}

/// Whether the statement is an `INSERT IGNORE` at all.
fn is_ignored_insert(sql: &str) -> bool {
    let sql = sql.trim_start();
    sql.starts_with("{insert_or_ignore}") || strip_keywords(sql, &["INSERT", "IGNORE"]).is_some()
}

impl ColumnLimits {
    /// For a statement whose rows are `VALUES {values}`.
    pub fn of_rows(sql: &str) -> Self {
        Self::new(sql, &TABLES).unwrap_or_default()
    }

    /// For a statement with a parameter per column.
    pub fn of_parameters(sql: &str) -> Self {
        Self::new(sql, &TABLES).unwrap_or_default()
    }

    fn new(sql: &str, tables: &HashMap<&'static str, Vec<Vec<Column>>>) -> Option<Self> {
        if !is_ignored_insert(sql) {
            return None;
        }
        let insert = parse(sql)?;
        // The table of that name that has the statement's columns.
        let columns: Vec<Column> = tables.get(insert.table)?.iter().find_map(|table| {
            match &insert.columns {
                None => Some(table.clone()),
                Some(names) => names
                    .iter()
                    .map(|name| table.iter().find(|column| column.name == *name).cloned())
                    .collect(),
            }
        })?;
        let mut limits = ColumnLimits {
            table: insert.table.to_string(),
            ..Default::default()
        };
        if insert.values == "{values}" {
            limits.by_position = columns
                .into_iter()
                .map(|column| column.limit.is_some().then_some(column))
                .collect();
        } else {
            let items = insert.values.strip_prefix('(')?.strip_suffix(')')?;
            for (item, column) in items.split(',').zip(columns) {
                let parameter = item.trim().strip_prefix('{').and_then(|p| p.strip_suffix('}'));
                if let (Some(parameter), Some(_)) = (parameter, column.limit) {
                    limits.by_parameter.insert(parameter.to_string(), column);
                }
            }
        }
        Some(limits)
    }

    /// Whether any value needs a look.
    pub fn any(&self) -> bool {
        self.by_position.iter().any(Option::is_some) || !self.by_parameter.is_empty()
    }

    /// Check a field of a row, by its position in the row.
    pub fn check<T: QueryParameter>(&self, position: usize, value: &T) -> Result<()> {
        match self.by_position.get(position) {
            Some(Some(column)) => check(&self.table, column, value),
            _ => Ok(()),
        }
    }

    /// Check a parameter, by its name.
    pub fn check_parameter<T: QueryParameter>(&self, name: &str, value: &T) -> Result<()> {
        match self.by_parameter.get(name) {
            Some(column) => check(&self.table, column, value),
            None => Ok(()),
        }
    }
}

fn check<T: QueryParameter>(table: &str, column: &Column, value: &T) -> Result<()> {
    let Some((limit, unit)) = column.limit else {
        return Ok(());
    };
    let Value::Bytes(bytes) = value.to_sqlite_value() else {
        return Ok(());
    };
    let (length, what) = match unit {
        Unit::Bytes => (bytes.len(), "bytes"),
        Unit::Chars => (
            std::str::from_utf8(&bytes).map_or(bytes.len(), |text| text.chars().count()),
            "characters",
        ),
    };
    if length > limit {
        bail!(
            "a value of {length} {what} does not fit column `{}` of `{table}`, which holds {limit}: \
             not sent, because MySQL would store it cut short",
            column.name
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use mononoke_macros::mononoke;

    use super::*;

    const TEST_MANIFEST: &str = "group g 1\ntable g t t\n\
        column g t id -\ncolumn g t name 4 chars\ncolumn g t hash 3 bytes\n\
        column other t id -\ncolumn other t note 2 chars\n";

    fn limits(sql: &str) -> ColumnLimits {
        ColumnLimits::new(sql, &parse_manifest(TEST_MANIFEST)).unwrap_or_default()
    }

    #[mononoke::test]
    fn the_shipped_manifest_has_the_columns() {
        let bookmarks = &TABLES["bookmarks"];
        // One for the bookmarks of a repository, one for those of a workspace.
        assert_eq!(bookmarks.len(), 2);
        let name = bookmarks
            .iter()
            .flatten()
            .find(|column| column.name == "hg_kind")
            .unwrap();
        assert_eq!(name.limit, Some((32, Unit::Chars)));
        assert!(TABLES["paths"].iter().flatten().any(|c| c.limit == Some((4096, Unit::Bytes))));
    }

    #[mononoke::test]
    fn rows_are_checked_by_position() {
        for sql in [
            "{insert_or_ignore} INTO t (id, name, hash) VALUES {values}",
            "INSERT IGNORE INTO `t` (`id`, `name`, `hash`)\n  VALUES {values}",
            "{insert_or_ignore} INTO t VALUES {values}",
        ] {
            let limits = limits(sql);
            assert!(limits.any(), "{sql}");
            limits.check(0, &7_u64).unwrap();
            limits.check(1, &"four").unwrap();
            // Characters, not bytes.
            limits.check(1, &"f\u{f6}\u{fc}r").unwrap();
            limits.check(2, &vec![1_u8, 2, 3]).unwrap();
            limits.check(1, &None::<String>).unwrap();
            let err = limits.check(1, &"fiver").unwrap_err().to_string();
            assert!(
                err.contains("5 characters") && err.contains("`name` of `t`") && err.contains("holds 4"),
                "{err}"
            );
            let err = limits.check(2, &vec![0_u8; 4]).unwrap_err().to_string();
            assert!(err.contains("4 bytes"), "{err}");
        }
        // The columns pick the table of that name they belong to.
        let limits = limits("{insert_or_ignore} INTO t (note, id) VALUES {values}");
        assert!(limits.check(0, &"abc").is_err());
        limits.check(1, &"abc").unwrap();
    }

    #[mononoke::test]
    fn parameters_are_checked_by_name() {
        let limits = limits("{insert_or_ignore} INTO t (id, name, hash) VALUES ({id}, {label}, UNHEX({hash}))");
        limits.check_parameter("label", &"four").unwrap();
        assert!(limits.check_parameter("label", &"fiver").is_err());
        // Not a bare parameter: not known to be the column's value.
        limits.check_parameter("hash", &"0102030405").unwrap();
        limits.check_parameter("id", &"anything").unwrap();
    }

    #[mononoke::test]
    fn other_statements_are_not_checked() {
        for sql in [
            "INSERT INTO t (id, name, hash) VALUES {values}",
            "REPLACE INTO t (id, name, hash) VALUES {values}",
            "UPDATE t SET name = {name} WHERE id = {id}",
            "{insert_or_ignore} INTO unknown (id, name) VALUES {values}",
            "{insert_or_ignore} INTO t (id, nope) VALUES {values}",
            "{insert_or_ignore} INTO t (id, name) SELECT id, name FROM u",
        ] {
            assert!(!limits(sql).any(), "{sql}");
        }
    }
}
