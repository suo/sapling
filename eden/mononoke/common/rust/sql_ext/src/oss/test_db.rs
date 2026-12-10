/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

//! Run the unit tests of SQL-backed stores against a real MySQL server.
//!
//! Tests build their stores with `SqlConstruct::with_sqlite_in_memory()`.
//! In a build made with `RUSTFLAGS="--cfg mononoke_test_mysql"`, and with
//! `MONONOKE_TEST_MYSQL_SCHEMA_DIR` set, that call gives each store a fresh
//! MySQL database instead:
//!
//! | Variable | Meaning |
//! |---|---|
//! | `MONONOKE_TEST_MYSQL_SCHEMA_DIR` | output of `tools/mysql_schema/prepare_test_schemas.py`; unset means SQLite |
//! | `MONONOKE_TEST_MYSQL_HOST` | server to use |
//! | `MONONOKE_TEST_MYSQL_PORT` | default 3306 |
//! | `MONONOKE_TEST_MYSQL_USER_SECRET`, `MONONOKE_TEST_MYSQL_PASSWORD_SECRET` | `file:///path` references; the user must be allowed to create databases named `mononoke_test_*` |
//!
//! The schema directory maps the SQLite schema a store declares
//! (`CREATION_QUERY`) to the MySQL statements that create the same tables. A
//! store without an entry there keeps using SQLite. Databases are not dropped
//! when a test ends; drop `mononoke_test_%` after a run.
//!
//! Servers and tools also create in-memory SQLite stores, for scratch data,
//! which is why this exists only behind a build flag that no binary is built
//! with.

use std::path::Path;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use anyhow::Context;
use anyhow::Result;
use anyhow::anyhow;
use mysql_async::Conn;
use mysql_async::prelude::Queryable;

use super::mysql::PoolKey;
use super::mysql::build_opts;
use super::mysql::pool_for;
use super::mysql::settings;
use super::mysql::wrap;
use super::secrets::read_secret;
use crate::SqlConnections;

/// Separates the statements in a prepared schema file.
const STATEMENT_SEPARATOR: &str = "\n-- ;;\n";

/// FNV-1a, to name the prepared schema of a SQLite schema text. The script
/// that prepares the files computes the same.
fn fnv1a64(data: &[u8]) -> u64 {
    data.iter().fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
        (hash ^ u64::from(*byte)).wrapping_mul(0x0000_0100_0000_01b3)
    })
}

pub(crate) fn database_name(label: &str) -> String {
    static COUNTER: AtomicUsize = AtomicUsize::new(0);
    let label: String = label
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect();
    let mut name = format!(
        "mononoke_test_{}_{}_{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed),
        label
    );
    // MySQL limits database names to 64 characters.
    name.truncate(64);
    name
}

fn required_var(name: &str) -> Result<String> {
    std::env::var(name).map_err(|_| anyhow!("{name} must be set when MONONOKE_TEST_MYSQL_HOST is"))
}

/// Create `database` and run `statements` in it, on a thread of its own:
/// callers are synchronous and may be inside a tokio runtime.
pub(crate) fn create_database(key: &PoolKey, statements: Vec<String>) -> Result<()> {
    let settings = settings()?;
    let user = read_secret("user", &key.user_secret)?;
    let password = read_secret("password", &key.password_secret)?;
    let opts = build_opts(settings, key, &user, &password, None)?;
    let database = key.database.clone();
    let work = async move {
        let mut conn = Conn::new(opts).await?;
        conn.query_drop(format!(
            "CREATE DATABASE `{database}` CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_bin"
        ))
        .await?;
        conn.query_drop(format!("USE `{database}`")).await?;
        for statement in statements {
            conn.query_drop(statement).await?;
        }
        conn.disconnect().await
    };
    std::thread::spawn(move || -> Result<()> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        Ok(runtime.block_on(work)?)
    })
    .join()
    .map_err(|_| anyhow!("the thread creating a test database panicked"))?
}

/// Connections to a fresh MySQL database with the tables of the store whose
/// SQLite schema is `sqlite_creation_query`, or `None` to use SQLite.
pub fn test_mysql_connections(
    label: &str,
    sqlite_creation_query: &str,
) -> Result<Option<SqlConnections>> {
    let schema_dir = match std::env::var("MONONOKE_TEST_MYSQL_SCHEMA_DIR") {
        Ok(dir) if !dir.is_empty() => dir,
        _ => return Ok(None),
    };
    let host = required_var("MONONOKE_TEST_MYSQL_HOST")?;
    let schema_file = Path::new(&schema_dir).join(format!(
        "{:016x}.sql",
        fnv1a64(sqlite_creation_query.as_bytes())
    ));
    if !schema_file.exists() {
        eprintln!("mononoke test mysql: no MySQL schema for `{label}`, using SQLite");
        return Ok(None);
    }
    let schema = std::fs::read_to_string(&schema_file)
        .with_context(|| format!("while reading {}", schema_file.display()))?;
    let statements = schema
        .split(STATEMENT_SEPARATOR)
        .map(str::trim)
        .filter(|statement| !statement.is_empty())
        .map(str::to_string)
        .collect();

    let port = match std::env::var("MONONOKE_TEST_MYSQL_PORT") {
        Ok(port) => port
            .parse()
            .with_context(|| format!("MONONOKE_TEST_MYSQL_PORT={port:?} is not a port"))?,
        Err(_) => 3306,
    };
    let key = PoolKey::new(
        host,
        port,
        database_name(label),
        required_var("MONONOKE_TEST_MYSQL_USER_SECRET")?,
        required_var("MONONOKE_TEST_MYSQL_PASSWORD_SECRET")?,
        false,
    )?;
    create_database(&key, statements)
        .with_context(|| format!("while creating test database `{}`", key.database))?;
    eprintln!(
        "mononoke test mysql: `{label}` uses database `{}`",
        key.database
    );
    let (connection, _created) = pool_for(settings()?, &key)?;
    Ok(Some(SqlConnections::new_single(wrap(connection, &key))))
}

#[cfg(test)]
mod tests {
    use mononoke_macros::mononoke;

    use super::*;

    #[mononoke::test]
    fn fnv1a64_matches_reference_values() {
        assert_eq!(fnv1a64(b""), 0xcbf2_9ce4_8422_2325);
        assert_eq!(fnv1a64(b"a"), 0xaf63_dc4c_8601_ec8c);
        assert_eq!(fnv1a64(b"foobar"), 0x8594_4171_f739_67e8);
    }

    #[mononoke::test]
    fn database_names_are_valid_and_distinct() {
        let a = database_name("hg-mutations");
        let b = database_name("hg-mutations");
        assert_ne!(a, b);
        assert!(a.starts_with("mononoke_test_"));
        assert!(a.ends_with("_hg_mutations"));
        assert!(database_name(&"x".repeat(200)).len() <= 64);
    }
}
