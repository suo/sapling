/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

//! Tests that need a MySQL server. They do nothing unless
//! `MONONOKE_TEST_MYSQL_HOST` is set (see `test_db` for the variables).
//! `MONONOKE_MYSQL_TLS_CA` must name the CA that signed the server
//! certificate for the TLS test to check verification, and
//! `MONONOKE_TEST_MYSQL_WRONG_CA` an unrelated CA for it to check rejection.
//! `MONONOKE_TEST_MYSQL_OTHER_NAME` is a name for the server that is not a
//! loopback address, to check that it is then verified by default.
//! Some tests also need an account that may set global variables
//! (`MONONOKE_TEST_MYSQL_ADMIN_USER_SECRET` and
//! `MONONOKE_TEST_MYSQL_ADMIN_PASSWORD_SECRET`); they change the whole
//! server for a moment (read-only, `sql_mode`), so do not run other test
//! binaries beside them.

use std::collections::HashMap;
use std::time::Duration;
use std::time::Instant;

use anyhow::Result;
use anyhow::anyhow;
use fbinit::FacebookInit;
use metadata::Metadata;
use mononoke_macros::mononoke;
use mysql_async::Conn;
use mysql_async::prelude::Queryable;
use sql::Connection as SqlConnection;
use sql_query_telemetry::SqlQueryTelemetry;

use super::ConnectorError;
use super::MysqlErrorKind;
use super::check_schema;
use super::classify;
use super::create_oss_mysql_connections;
use super::is_lock_wait_timeout;
use super::mysql::PoolKey;
use super::mysql::Settings;
use super::mysql::build_opts;
use super::mysql::pool_for;
use super::mysql::settings;
use super::mysql::wrap;
use super::secrets::read_secret;
use super::should_retry;
use super::test_db::create_database;
use super::test_db::database_name;
use super::with_read_committed;
use crate::Connection;
use crate::SqlConnections;
use crate::mononoke_queries;

mononoke_queries! {
    write InsertRows(values: (id: u64, name: String, flag: bool, hash: Option<Vec<u8>>)) {
        none,
        "INSERT INTO t (id, name, flag, hash) VALUES {values}"
    }

    write UpdateName(id: u64, name: String) {
        none,
        "UPDATE t SET name = {name} WHERE id = {id}"
    }

    // On a table of the real schema: the column widths come from it.
    write InsertPhasesIfAbsent(values: (repo_id: i32, cs_id: Vec<u8>, phase: String)) {
        insert_or_ignore,
        "{insert_or_ignore} INTO phases (repo_id, cs_id, phase) VALUES {values}"
    }

    write InsertPhaseIfAbsent(repo_id: i32, cs_id: Vec<u8>, phase: &str) {
        insert_or_ignore,
        "{insert_or_ignore} INTO phases (repo_id, cs_id, phase) VALUES ({repo_id}, {cs_id}, {phase})"
    }

    read SelectPhases() -> (i32, Vec<u8>, String) {
        "SELECT repo_id, cs_id, phase FROM phases ORDER BY repo_id"
    }

    read SelectRows() -> (u64, String, bool, Option<Vec<u8>>) {
        "SELECT id, name, flag, hash FROM t ORDER BY id"
    }

    read SelectNames(>list ids: u64) -> (u64, String) {
        "SELECT id, name FROM t WHERE id IN {ids} ORDER BY id"
    }

    read SelectByIdAndName(>tuple_list pairs: (id: u64, name: String)) -> (u64) {
        "SELECT id FROM t WHERE (id, name) IN {pairs} ORDER BY id"
    }

    read SelectNameOf(>union_list id: u64) -> (u64, Option<String>) {
        "SELECT {id}, MAX(name) FROM t WHERE id = {id}"
    }

    read CountByIds(>list ids: u64) -> (u64) {
        "SELECT COUNT(*) FROM t WHERE id IN {ids}"
    }

    write DeleteByIds(>list ids: u64) {
        none,
        "DELETE FROM t WHERE id IN {ids}"
    }

    read SelectSession() -> (String, String, String, u64, u64) {
        "SELECT @@session.time_zone, @@session.transaction_isolation, @@collation_connection,
                @@session.max_execution_time, @@session.transaction_read_only"
    }

    read SelectSqlMode() -> (String) {
        "SELECT @@session.sql_mode"
    }

    read SelectConnectionId() -> (u64) {
        "SELECT CONNECTION_ID()"
    }
}

/// Held shared by every test, and exclusively by the one that makes the
/// server read-only.
static SERVER_STATE: tokio::sync::RwLock<()> = tokio::sync::RwLock::const_new(());

const TABLE: &str = "CREATE TABLE t (
    id BIGINT NOT NULL,
    name VARCHAR(64) NOT NULL,
    flag TINYINT(1) NOT NULL,
    hash VARBINARY(32) DEFAULT NULL,
    PRIMARY KEY (id)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_bin";

struct Server {
    host: String,
    port: i16,
    user_secret: String,
    password_secret: String,
}

impl Server {
    fn from_env() -> Option<Self> {
        let var = |name: &str| std::env::var(name).ok().filter(|v| !v.is_empty());
        let Some(host) = var("MONONOKE_TEST_MYSQL_HOST") else {
            eprintln!("MONONOKE_TEST_MYSQL_HOST is not set: skipping");
            return None;
        };
        Some(Server {
            host,
            port: var("MONONOKE_TEST_MYSQL_PORT")
                .map_or(3306, |port| port.parse().expect("bad port")),
            user_secret: var("MONONOKE_TEST_MYSQL_USER_SECRET").expect("user secret"),
            password_secret: var("MONONOKE_TEST_MYSQL_PASSWORD_SECRET").expect("password secret"),
        })
    }

    fn key(&self, database: &str, readonly: bool) -> PoolKey {
        PoolKey::new(
            self.host.clone(),
            self.port,
            database.to_string(),
            self.user_secret.clone(),
            self.password_secret.clone(),
            readonly,
        )
        .unwrap()
    }

    /// A fresh database holding table `t`.
    fn database(&self, label: &str) -> Result<String> {
        let key = self.key(&database_name(label), false);
        create_database(&key, vec![TABLE.to_string()])?;
        Ok(key.database)
    }

    /// Connections from a pool with its own limits, where the process-wide
    /// ones do not suit a test.
    fn connect_with(&self, database: &str, vars: &[(&str, &str)]) -> Result<SqlConnections> {
        let vars: HashMap<String, String> = vars
            .iter()
            .map(|(name, value)| (name.to_string(), value.to_string()))
            .chain(std::env::var("MONONOKE_MYSQL_TLS_CA").map(|ca| ("MONONOKE_MYSQL_TLS_CA".to_string(), ca)))
            .collect();
        let settings = Settings::from_vars(|name| vars.get(name).cloned())?;
        let key = self.key(database, false);
        let (connection, _created) = pool_for(&settings, &key)?;
        Ok(SqlConnections::new_single(wrap(connection, &key)))
    }

    /// A connection that may change the server's global settings, if the
    /// environment names such an account.
    async fn admin(&self) -> Result<Option<Conn>> {
        let (Ok(user), Ok(password)) = (
            std::env::var("MONONOKE_TEST_MYSQL_ADMIN_USER_SECRET"),
            std::env::var("MONONOKE_TEST_MYSQL_ADMIN_PASSWORD_SECRET"),
        ) else {
            eprintln!("MONONOKE_TEST_MYSQL_ADMIN_*_SECRET are not set: skipping");
            return Ok(None);
        };
        let opts = build_opts(
            settings()?,
            &self.key("mysql", false),
            &read_secret("admin user", &user)?,
            &read_secret("admin password", &password)?,
            None,
        )?;
        Ok(Some(Conn::new(opts).await?))
    }

    async fn connect(&self, database: &str, readonly: bool) -> Result<SqlConnections> {
        create_oss_mysql_connections(
            self.host.clone(),
            self.port,
            database.to_string(),
            self.user_secret.clone(),
            self.password_secret.clone(),
            readonly,
        )
        .await
    }
}

fn telemetry(fb: FacebookInit) -> SqlQueryTelemetry {
    SqlQueryTelemetry::new(fb, Metadata::default(), None)
}

async fn raw_conn(connection: &Connection) -> Result<Conn> {
    match &connection.inner {
        SqlConnection::OssMysql(oss) => Ok(oss.pool.get_conn().await?),
        _ => Err(anyhow!("not a MySQL connection")),
    }
}

#[mononoke::fbinit_test]
async fn queries_round_trip(fb: FacebookInit) -> Result<()> {
    let Some(server) = Server::from_env() else {
        return Ok(());
    };
    let _shared = SERVER_STATE.read().await;
    let database = server.database("round_trip")?;
    let connections = server.connect(&database, false).await?;
    let conn = &connections.write_connection;
    assert!(conn.shard_name().starts_with(&format!("{database}@")));

    let hash = vec![0xff_u8; 32];
    let res = InsertRows::query(
        conn,
        telemetry(fb),
        &[
            (&1, &"one".to_string(), &true, &Some(hash.clone())),
            (&2, &"it's \\ \"two\"".to_string(), &false, &None),
        ],
    )
    .await?;
    assert_eq!(res.affected_rows(), 2);

    let rows = SelectRows::query(&connections.read_connection, telemetry(fb)).await?;
    assert_eq!(
        rows,
        vec![
            (1, "one".to_string(), true, Some(hash)),
            (2, "it's \\ \"two\"".to_string(), false, None),
        ]
    );
    let rows = SelectNames::query(&connections.read_master_connection, telemetry(fb), &[2, 3]).await?;
    assert_eq!(rows, vec![(2, "it's \\ \"two\"".to_string())]);
    let rows = SelectByIdAndName::query(
        conn,
        telemetry(fb),
        &[(1, "one".to_string()), (2, "one".to_string())],
    )
    .await?;
    assert_eq!(rows, vec![(1,)]);
    let rows = SelectNameOf::query(conn, telemetry(fb), &[1, 7]).await?;
    assert_eq!(rows, vec![(1, Some("one".to_string())), (7, None)]);

    // MySQL counts changed rows: an update to the same value changes none.
    let res = UpdateName::query(conn, telemetry(fb), &1, &"one".to_string()).await?;
    assert_eq!(res.affected_rows(), 0);

    // A rolled back transaction leaves no trace, a committed one does.
    let txn = conn.start_transaction(telemetry(fb)).await?;
    let (txn, res) = UpdateName::query_with_transaction(txn, &1, &"uno".to_string()).await?;
    assert_eq!(res.affected_rows(), 1);
    txn.rollback().await?;
    let txn = conn.start_transaction(telemetry(fb)).await?;
    let (txn, _) = UpdateName::query_with_transaction(txn, &2, &"dos".to_string()).await?;
    let (txn, rows) = SelectNames::query_with_transaction(txn, &[1, 2]).await?;
    assert_eq!(rows, vec![(1, "one".to_string()), (2, "dos".to_string())]);
    txn.commit().await?;
    let rows = SelectNames::query(conn, telemetry(fb), &[1, 2]).await?;
    assert_eq!(rows, vec![(1, "one".to_string()), (2, "dos".to_string())]);
    Ok(())
}

#[mononoke::fbinit_test]
async fn empty_lists(fb: FacebookInit) -> Result<()> {
    let Some(server) = Server::from_env() else {
        return Ok(());
    };
    let _shared = SERVER_STATE.read().await;
    let database = server.database("empty_lists")?;
    let connections = server.connect(&database, false).await?;
    let conn = &connections.write_connection;
    InsertRows::query(conn, telemetry(fb), &[(&1, &"one".to_string(), &true, &None)]).await?;

    // The server would reject `IN ()`; these never reach it.
    assert_eq!(SelectNames::query(conn, telemetry(fb), &[]).await?, vec![]);
    let res = DeleteByIds::query(conn, telemetry(fb), &[]).await?;
    assert_eq!((res.affected_rows(), res.last_insert_id()), (0, None));

    let txn = conn.start_transaction(telemetry(fb)).await?;
    let (txn, rows) = SelectNames::query_with_transaction(txn, &[]).await?;
    assert_eq!(rows, vec![]);
    let (txn, res) = DeleteByIds::query_with_transaction(txn, &[]).await?;
    assert_eq!(res.affected_rows(), 0);
    // The transaction is still good for statements that do reach the server.
    let (txn, rows) = SelectNames::query_with_transaction(txn, &[1]).await?;
    assert_eq!(rows.len(), 1);
    let (txn, res) = DeleteByIds::query_with_transaction(txn, &[1]).await?;
    assert_eq!(res.affected_rows(), 1);
    txn.commit().await?;
    assert_eq!(SelectRows::query(conn, telemetry(fb)).await?, vec![]);

    // An aggregate has a row to return for an empty list, so it is not
    // answered here: its callers have to keep empty lists away from it.
    assert_eq!(CountByIds::query(conn, telemetry(fb), &[1]).await?, vec![(0,)]);
    let err = CountByIds::query(conn, telemetry(fb), &[]).await.unwrap_err();
    assert!(format!("{err:#}").contains("1064"), "{err:#}");
    Ok(())
}

#[mononoke::fbinit_test]
async fn session_settings_and_modes(fb: FacebookInit) -> Result<()> {
    let Some(server) = Server::from_env() else {
        return Ok(());
    };
    let _shared = SERVER_STATE.read().await;
    let database = server.database("modes")?;
    let query_timeout = settings()?.query_timeout.map_or(0, |t| t.as_millis() as u64);

    let connections = server.connect(&database, false).await?;
    let conn = connections.write_connection.clone();
    let session = SelectSession::query(&conn, telemetry(fb)).await?;
    assert_eq!(
        session,
        vec![(
            "+00:00".to_string(),
            "REPEATABLE-READ".to_string(),
            "utf8mb4_0900_bin".to_string(),
            query_timeout,
            0
        )]
    );

    // The same database with READ COMMITTED sessions; asking twice gives the same pool.
    let read_committed = with_read_committed(conn.clone());
    let session = SelectSession::query(&read_committed, telemetry(fb)).await?;
    assert_eq!(session[0].1, "READ-COMMITTED");
    assert_eq!(read_committed.shard_name(), format!("{},rc", conn.shard_name()));
    let session = SelectSession::query(&with_read_committed(read_committed), telemetry(fb)).await?;
    assert_eq!(session[0].1, "READ-COMMITTED");
    let session = SelectSession::query(&conn, telemetry(fb)).await?;
    assert_eq!(session[0].1, "REPEATABLE-READ");

    // Read-only: reads work, the server rejects writes, and nothing retries them.
    InsertRows::query(&conn, telemetry(fb), &[(&1, &"one".to_string(), &true, &None)]).await?;
    let readonly = server.connect(&database, true).await?;
    let session = SelectSession::query(&readonly.write_connection, telemetry(fb)).await?;
    assert_eq!(session[0].4, 1);
    assert_eq!(
        SelectRows::query(&readonly.read_connection, telemetry(fb)).await?.len(),
        1
    );
    let err = UpdateName::query(&readonly.write_connection, telemetry(fb), &1, &"x".to_string())
        .await
        .unwrap_err();
    assert!(format!("{err:#}").contains("READ ONLY"), "{err:#}");
    assert_eq!(classify(&err), Some(MysqlErrorKind::Other));
    assert!(!should_retry(&err));
    Ok(())
}

#[mononoke::fbinit_test]
async fn classifies_server_errors(fb: FacebookInit) -> Result<()> {
    let Some(server) = Server::from_env() else {
        return Ok(());
    };
    let _shared = SERVER_STATE.read().await;
    let database = server.database("errors")?;
    let connections = server.connect(&database, false).await?;
    let conn = &connections.write_connection;
    InsertRows::query(
        conn,
        telemetry(fb),
        &[
            (&1, &"one".to_string(), &true, &None),
            (&2, &"two".to_string(), &true, &None),
        ],
    )
    .await?;

    // Duplicate key, through the query macros and their context.
    let err = InsertRows::query(conn, telemetry(fb), &[(&1, &"dup".to_string(), &true, &None)])
        .await
        .unwrap_err();
    assert_eq!(classify(&err), Some(MysqlErrorKind::Other), "{err:#}");
    assert!(!should_retry(&err));

    // Lock wait timeout: `a` holds a row lock that `b` gives up waiting for.
    let mut a = raw_conn(conn).await?;
    let mut b = raw_conn(conn).await?;
    a.query_drop("START TRANSACTION").await?;
    a.query_drop("UPDATE t SET name = 'a' WHERE id = 1").await?;
    b.query_drop("SET SESSION innodb_lock_wait_timeout = 1").await?;
    let err = anyhow::Error::from(
        b.query_drop("UPDATE t SET name = 'b' WHERE id = 1")
            .await
            .unwrap_err(),
    )
    .context("While executing UpdateName query");
    assert_eq!(classify(&err), Some(MysqlErrorKind::LockWaitTimeout), "{err:#}");
    assert!(is_lock_wait_timeout(&err));
    assert!(!should_retry(&err));
    b.query_drop("SET SESSION innodb_lock_wait_timeout = DEFAULT").await?;

    // Deadlock: `a` holds row 1 and wants row 2, `b` holds row 2 and wants row 1.
    b.query_drop("START TRANSACTION").await?;
    b.query_drop("UPDATE t SET name = 'b' WHERE id = 2").await?;
    let waiting = tokio::spawn(async move {
        let res = a.query_drop("UPDATE t SET name = 'a' WHERE id = 2").await;
        (a, res)
    });
    tokio::time::sleep(Duration::from_millis(500)).await;
    let b_res = b.query_drop("UPDATE t SET name = 'b' WHERE id = 1").await;
    let (mut a, a_res) = waiting.await?;
    let err = match (a_res, b_res) {
        (Err(err), Ok(())) | (Ok(()), Err(err)) => anyhow::Error::from(err),
        other => return Err(anyhow!("expected exactly one victim, got {other:?}")),
    };
    assert_eq!(classify(&err), Some(MysqlErrorKind::Deadlock), "{err:#}");
    assert!(should_retry(&err));
    a.query_drop("ROLLBACK").await?;
    b.query_drop("ROLLBACK").await?;

    // A connection the server killed.
    let id: u64 = a
        .query_first("SELECT CONNECTION_ID()")
        .await?
        .ok_or_else(|| anyhow!("no connection id"))?;
    b.query_drop(format!("KILL {id}")).await?;
    let err = anyhow::Error::from(a.query_drop("SELECT 1").await.unwrap_err());
    assert_eq!(classify(&err), Some(MysqlErrorKind::ConnectionLost), "{err:#}");
    assert!(should_retry(&err));

    // The pool replaces the dead connection: queries keep working.
    assert_eq!(SelectRows::query(conn, telemetry(fb)).await?.len(), 2);
    Ok(())
}

#[mononoke::fbinit_test]
async fn survives_killed_connections(fb: FacebookInit) -> Result<()> {
    let Some(server) = Server::from_env() else {
        return Ok(());
    };
    let _shared = SERVER_STATE.read().await;
    let database = server.database("killed")?;
    let connections = server.connect(&database, false).await?;
    let conn = &connections.write_connection;
    InsertRows::query(conn, telemetry(fb), &[(&1, &"one".to_string(), &true, &None)]).await?;

    // Leave some idle connections in the pool, then have the server drop them
    // all, as a restart or a failover would.
    let held = futures::future::try_join_all((0..4).map(|_| raw_conn(conn))).await?;
    drop(held);
    tokio::time::sleep(Duration::from_millis(200)).await;
    let mut killer = raw_conn(conn).await?;
    let ids: Vec<u64> = killer
        .query(format!(
            "SELECT id FROM information_schema.processlist
             WHERE db = '{database}' AND id <> CONNECTION_ID()"
        ))
        .await?;
    assert!(ids.len() >= 3, "expected idle connections, found {ids:?}");
    for id in ids {
        killer.query_drop(format!("KILL {id}")).await?;
    }
    drop(killer);

    for _ in 0..8 {
        assert_eq!(SelectRows::query(conn, telemetry(fb)).await?.len(), 1);
    }
    let rows = futures::future::try_join_all(
        (0..8).map(|_| SelectRows::query(&connections.read_connection, telemetry(fb))),
    )
    .await?;
    assert!(rows.iter().all(|rows| rows.len() == 1));
    UpdateName::query(conn, telemetry(fb), &1, &"uno".to_string()).await?;
    Ok(())
}

/// A write that was running when its connection broke may have been
/// applied: it is reported, not sent again.
#[mononoke::fbinit_test]
async fn a_write_is_not_repeated_after_its_connection_broke(fb: FacebookInit) -> Result<()> {
    let Some(server) = Server::from_env() else {
        return Ok(());
    };
    let _shared = SERVER_STATE.read().await;
    let database = server.database("norepeat")?;
    let connections = server.connect(&database, false).await?;
    let conn = &connections.write_connection;
    InsertRows::query(conn, telemetry(fb), &[(&1, &"one".to_string(), &true, &None)]).await?;

    // The write waits for a row that a transaction holds, and the server
    // drops its connection while it waits.
    let txn = conn.start_transaction(telemetry(fb)).await?;
    let (txn, _) = UpdateName::query_with_transaction(txn, &1, &"held".to_string()).await?;
    let killer = async {
        let mut killer = raw_conn(conn).await?;
        for _ in 0..100 {
            let waiting: Vec<u64> = killer
                .query(format!(
                    "SELECT id FROM information_schema.processlist
                     WHERE db = '{database}' AND id <> CONNECTION_ID() AND info LIKE 'UPDATE t SET name = \\'late\\'%'"
                ))
                .await?;
            if let Some(id) = waiting.first() {
                killer.query_drop(format!("KILL {id}")).await?;
                return anyhow::Ok(());
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        Err(anyhow!("the write never reached the server"))
    };
    let start = Instant::now();
    let (res, killed) = futures::future::join(
        UpdateName::query(conn, telemetry(fb), &1, &"late".to_string()),
        killer,
    )
    .await;
    killed?;
    let err = res.unwrap_err();
    assert_eq!(classify(&err), Some(MysqlErrorKind::ConnectionLost), "{err:#}");
    // A retry would have come 10 to 15 seconds later.
    assert!(start.elapsed() < Duration::from_secs(8), "{:?}", start.elapsed());
    txn.rollback().await?;
    let rows = SelectRows::query(conn, telemetry(fb)).await?;
    assert_eq!(rows[0].1, "one");
    Ok(())
}

/// How many of these connections the server still has.
async fn still_connected(admin: &mut Conn, ids: &[u64]) -> Result<usize> {
    let ids: Vec<String> = ids.iter().map(u64::to_string).collect();
    let count: Option<u64> = admin
        .query_first(format!(
            "SELECT COUNT(*) FROM information_schema.processlist WHERE id IN ({})",
            ids.join(", ")
        ))
        .await?;
    Ok(count.unwrap_or(0) as usize)
}

#[mononoke::fbinit_test]
async fn read_only_server_is_retryable(fb: FacebookInit) -> Result<()> {
    let Some(server) = Server::from_env() else {
        return Ok(());
    };
    let Some(mut admin) = server.admin().await? else {
        return Ok(());
    };
    let _exclusive = SERVER_STATE.write().await;
    let database = server.database("failover")?;
    let connections = server.connect_with(&database, &[("MONONOKE_MYSQL_POOL_MAX", "4")])?;
    let conn = &connections.write_connection;
    let insert = |id: u64| async move {
        InsertRows::query(conn, telemetry(fb), &[(&id, &"row".to_string(), &true, &None)]).await
    };
    insert(1).await?;
    // Three connections, idle in the pool by the time the server changes.
    let held = futures::future::try_join_all((0..3).map(|_| raw_conn(conn))).await?;
    let mut before = Vec::new();
    for mut held in held {
        let id: Option<u64> = held.query_first("SELECT CONNECTION_ID()").await?;
        before.push(id.unwrap());
    }
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(still_connected(&mut admin, &before).await?, 3);

    // What a demoted primary looks like to connections that are already open.
    admin.query_drop("SET GLOBAL read_only = ON").await?;
    let res = insert(2).await;
    // The pool drops its connections to the read-only server, so that new
    // ones can reach whatever has taken over.
    let mut left = 3;
    for _ in 0..50 {
        left = still_connected(&mut admin, &before).await?;
        if left == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    admin.query_drop("SET GLOBAL read_only = OFF").await?;
    let err = res.unwrap_err();
    assert_eq!(classify(&err), Some(MysqlErrorKind::ReadOnlyServer), "{err:#}");
    assert!(should_retry(&err));
    assert_eq!(left, 0, "connections to the read-only server were kept");
    assert_eq!(SelectRows::query(conn, telemetry(fb)).await?.len(), 1);

    insert(2).await?;
    let now = SelectConnectionId::query(conn, telemetry(fb)).await?[0].0;
    assert!(!before.contains(&now));
    Ok(())
}

/// The same for a write inside a transaction, which is how bookmarks move.
#[mononoke::fbinit_test]
async fn read_only_server_inside_a_transaction(fb: FacebookInit) -> Result<()> {
    let Some(server) = Server::from_env() else {
        return Ok(());
    };
    let Some(mut admin) = server.admin().await? else {
        return Ok(());
    };
    let _exclusive = SERVER_STATE.write().await;
    let database = server.database("failover_txn")?;
    let connections = server.connect_with(&database, &[("MONONOKE_MYSQL_POOL_MAX", "5")])?;
    let conn = &connections.write_connection;
    InsertRows::query(conn, telemetry(fb), &[(&1, &"one".to_string(), &true, &None)]).await?;
    let held = futures::future::try_join_all((0..3).map(|_| raw_conn(conn))).await?;
    let mut before = Vec::new();
    for mut held in held {
        let id: Option<u64> = held.query_first("SELECT CONNECTION_ID()").await?;
        before.push(id.unwrap());
    }
    tokio::time::sleep(Duration::from_millis(200)).await;

    let txn = conn.start_transaction(telemetry(fb)).await?;
    admin.query_drop("SET GLOBAL read_only = ON").await?;
    let res = UpdateName::query_with_transaction(txn, &1, &"late".to_string()).await;
    let mut left = 3;
    for _ in 0..50 {
        left = still_connected(&mut admin, &before).await?;
        if left == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    admin.query_drop("SET GLOBAL read_only = OFF").await?;
    let err = res.err().unwrap();
    assert_eq!(classify(&err), Some(MysqlErrorKind::ReadOnlyServer), "{err:#}");
    assert_eq!(left, 0, "connections to the read-only server were kept");

    // The next transaction is on a connection made after that.
    let txn = conn.start_transaction(telemetry(fb)).await?;
    let (txn, _) = UpdateName::query_with_transaction(txn, &1, &"uno".to_string()).await?;
    txn.commit().await?;
    assert_eq!(SelectRows::query(conn, telemetry(fb)).await?[0].1, "uno");
    Ok(())
}

/// The session does not take over what an operator set for the server.
#[mononoke::fbinit_test]
async fn sessions_do_not_follow_server_defaults(fb: FacebookInit) -> Result<()> {
    let Some(server) = Server::from_env() else {
        return Ok(());
    };
    let Some(mut admin) = server.admin().await? else {
        return Ok(());
    };
    let _exclusive = SERVER_STATE.write().await;
    let saved: Option<(String, String)> = admin
        .query_first("SELECT @@global.sql_mode, @@global.transaction_isolation")
        .await?;
    let (saved_mode, saved_isolation) = saved.unwrap();
    admin
        .query_drop(
            "SET GLOBAL sql_mode = 'NO_BACKSLASH_ESCAPES,ANSI_QUOTES', \
             GLOBAL transaction_isolation = 'READ-COMMITTED'",
        )
        .await?;

    let check = async {
        // New connections: the database, and so the pool, is new.
        let database = server.database("defaults")?;
        let connections = server.connect(&database, false).await?;
        let conn = &connections.write_connection;
        let mode = SelectSqlMode::query(conn, telemetry(fb)).await?.remove(0).0;
        let session = SelectSession::query(conn, telemetry(fb)).await?.remove(0);
        // A quote and a backslash, the way the query layer writes them.
        let name = "it's \\ \"quoted\"".to_string();
        InsertRows::query(conn, telemetry(fb), &[(&1, &name, &true, &None)]).await?;
        let rows = SelectRows::query(conn, telemetry(fb)).await?;
        // Too long for VARCHAR(255): an error, not a shorter name.
        let long = InsertRows::query(conn, telemetry(fb), &[(&2, &"x".repeat(300), &true, &None)]).await;
        anyhow::Ok((mode, session, name, rows, long))
    }
    .await;
    admin
        .query_drop(format!(
            "SET GLOBAL sql_mode = '{saved_mode}', GLOBAL transaction_isolation = '{saved_isolation}'"
        ))
        .await?;

    let (mode, session, name, rows, long) = check?;
    assert!(mode.contains("STRICT_TRANS_TABLES"), "{mode}");
    assert!(!mode.contains("NO_BACKSLASH_ESCAPES") && !mode.contains("ANSI_QUOTES"), "{mode}");
    assert_eq!(session.1, "REPEATABLE-READ");
    assert_eq!(rows, vec![(1, name, true, None)]);
    let err = long.unwrap_err();
    assert!(format!("{err:#}").contains("1406"), "{err:#}");
    Ok(())
}

/// `INSERT IGNORE` would store a value that is too long cut short and
/// report success.
#[mononoke::fbinit_test]
async fn insert_ignore_does_not_truncate(fb: FacebookInit) -> Result<()> {
    let Some(server) = Server::from_env() else {
        return Ok(());
    };
    let _shared = SERVER_STATE.read().await;
    let key = server.key(&database_name("widths"), false);
    let phases = "CREATE TABLE phases (repo_id INT NOT NULL, cs_id VARBINARY(32) NOT NULL, \
        phase VARCHAR(32) NOT NULL, PRIMARY KEY (repo_id, cs_id))";
    create_database(&key, vec![phases.to_string()])?;
    let connections = server.connect(&key.database, false).await?;
    let conn = &connections.write_connection;
    let id = vec![7_u8; 32];
    let fits = "p".repeat(32);
    let long = "p".repeat(33);

    let res = InsertPhasesIfAbsent::query(conn, telemetry(fb), &[(&1, &id, &fits)]).await?;
    assert_eq!(res.affected_rows(), 1);
    // Ignoring a duplicate is what the statement is for.
    let res = InsertPhasesIfAbsent::query(conn, telemetry(fb), &[(&1, &id, &fits)]).await?;
    assert_eq!(res.affected_rows(), 0);

    let rows = [(&2, &id, &fits), (&3, &id, &long)];
    let err = InsertPhasesIfAbsent::query(conn, telemetry(fb), &rows).await.unwrap_err();
    assert!(
        format!("{err:#}").contains("33 characters does not fit column `phase` of `phases`"),
        "{err:#}"
    );
    let err = InsertPhasesIfAbsent::query(conn, telemetry(fb), &[(&4, &vec![7_u8; 33], &fits)])
        .await
        .unwrap_err();
    assert!(format!("{err:#}").contains("33 bytes does not fit column `cs_id`"), "{err:#}");
    assert!(InsertPhaseIfAbsent::query(conn, telemetry(fb), &5, &id, &long.as_str()).await.is_err());
    InsertPhaseIfAbsent::query(conn, telemetry(fb), &5, &id, &fits.as_str()).await?;

    let txn = conn.start_transaction(telemetry(fb)).await?;
    let err = InsertPhasesIfAbsent::query_with_transaction(txn, &[(&6, &id, &long)])
        .await
        .err()
        .unwrap();
    assert!(format!("{err:#}").contains("does not fit"), "{err:#}");
    let txn = conn.start_transaction(telemetry(fb)).await?;
    assert!(
        InsertPhaseIfAbsent::query_with_transaction(txn, &7, &id, &long.as_str())
            .await
            .is_err()
    );

    // Nothing of the refused statements was stored, whole or cut.
    let repos: Vec<i32> = SelectPhases::query(conn, telemetry(fb))
        .await?
        .into_iter()
        .map(|row| row.0)
        .collect();
    assert_eq!(repos, vec![1, 5]);
    Ok(())
}

fn connector_error(err: &anyhow::Error) -> Option<&ConnectorError> {
    err.chain().find_map(|cause| cause.downcast_ref())
}

/// Nothing waits without limit for a connection or for an answer.
#[mononoke::fbinit_test]
async fn waiting_is_bounded(fb: FacebookInit) -> Result<()> {
    let Some(server) = Server::from_env() else {
        return Ok(());
    };
    let _shared = SERVER_STATE.read().await;
    let database = server.database("limits")?;
    let connections = server.connect_with(
        &database,
        &[
            ("MONONOKE_MYSQL_POOL_MAX", "1"),
            ("MONONOKE_MYSQL_POOL_MIN", "0"),
            ("MONONOKE_MYSQL_CONNECT_TIMEOUT_MS", "400"),
        ],
    )?;
    let conn = &connections.write_connection;
    InsertRows::query(conn, telemetry(fb), &[(&1, &"one".to_string(), &true, &None)]).await?;

    // The pool's only connection is held by an open transaction.
    let txn = conn.start_transaction(telemetry(fb)).await?;
    let start = Instant::now();
    let err = SelectRows::query(conn, telemetry(fb)).await.unwrap_err();
    let waited = start.elapsed();
    assert!(
        matches!(connector_error(&err), Some(ConnectorError::PoolExhausted { max: 1, .. })),
        "{err:?}"
    );
    assert!(!should_retry(&err));
    assert!(waited >= Duration::from_millis(400) && waited < Duration::from_secs(5), "{waited:?}");
    let err = conn.start_transaction(telemetry(fb)).await.err().unwrap();
    assert!(connector_error(&err).is_some(), "{err:?}");
    txn.rollback().await?;
    // Once it is back, others get it.
    assert_eq!(SelectRows::query(conn, telemetry(fb)).await?.len(), 1);

    // A write that the server does not answer in time: it waits for a row
    // another transaction has locked.
    let database = server.database("deadline")?;
    let connections = server.connect_with(
        &database,
        &[
            ("MONONOKE_MYSQL_POOL_MAX", "3"),
            ("MONONOKE_MYSQL_CONNECT_TIMEOUT_MS", "300"),
            ("MONONOKE_MYSQL_WRITE_TIMEOUT_MS", "500"),
        ],
    )?;
    let conn = &connections.write_connection;
    InsertRows::query(conn, telemetry(fb), &[(&1, &"one".to_string(), &true, &None)]).await?;
    let txn = conn.start_transaction(telemetry(fb)).await?;
    let (txn, _) = UpdateName::query_with_transaction(txn, &1, &"locked".to_string()).await?;
    let start = Instant::now();
    let err = UpdateName::query(conn, telemetry(fb), &1, &"late".to_string())
        .await
        .unwrap_err();
    let waited = start.elapsed();
    assert!(
        matches!(connector_error(&err), Some(ConnectorError::Deadline { .. })),
        "{err:?}"
    );
    assert!(!should_retry(&err));
    assert!(waited >= Duration::from_millis(800) && waited < Duration::from_secs(5), "{waited:?}");
    txn.rollback().await?;
    Ok(())
}

/// A store is not opened on a database whose schema is missing or behind.
#[mononoke::fbinit_test]
async fn schema_version_is_checked(_fb: FacebookInit) -> Result<()> {
    let Some(server) = Server::from_env() else {
        return Ok(());
    };
    let _shared = SERVER_STATE.read().await;
    // The store's SQLite schema: its tables say which migrations it needs.
    let store = "CREATE TABLE IF NOT EXISTS `bookmarks_update_log` (`id` INTEGER NOT NULL);";
    let bookkeeping = "CREATE TABLE schema_migrations (schema_group VARCHAR(64) NOT NULL, \
        version INT NOT NULL, state VARCHAR(16) NOT NULL, PRIMARY KEY (schema_group, version))";
    let check_store = |label: &'static str, rows: Option<&'static str>, store: &'static str| {
        let server = &server;
        async move {
            let key = server.key(&database_name(label), false);
            let mut statements = Vec::new();
            if let Some(rows) = rows {
                statements.push(bookkeeping.to_string());
                statements.push(format!("INSERT INTO schema_migrations VALUES {rows}"));
            }
            create_database(&key, statements)?;
            let connections = server.connect(&key.database, false).await?;
            check_schema(&connections, store).await
        }
    };
    let check = |label, rows| check_store(label, rows, store);

    let err = check("schema_none", None).await.unwrap_err().to_string();
    assert!(err.contains("does not have the tables of schema group `bookmarks`"), "{err}");
    let err = check("schema_other", Some("('production', 1, 'applied')")).await.unwrap_err();
    assert!(err.to_string().contains("does not have the tables of schema group `bookmarks`"));
    let err = check("schema_old", Some("('bookmarks', 1, 'applied')")).await.unwrap_err().to_string();
    assert!(
        err.contains("schema group `bookmarks` is at version 1") && err.contains("expects version"),
        "{err}"
    );
    let err = check(
        "schema_half",
        Some("('bookmarks', 1, 'applied'), ('bookmarks', 2, 'applying')"),
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains("stopped half way"), "{err:#}");
    check(
        "schema_ok",
        Some("('bookmarks', 1, 'applied'), ('bookmarks', 2, 'applied'), ('bookmarks', 3, 'applied')"),
    )
    .await?;
    // A store with tables no migration knows is none of this check's business.
    check_store("schema_unknown", None, "CREATE TABLE `scratch` (`id` INTEGER);").await?;
    Ok(())
}

#[mononoke::fbinit_test]
async fn rereads_secrets_for_new_pools(_fb: FacebookInit) -> Result<()> {
    let Some(server) = Server::from_env() else {
        return Ok(());
    };
    let _shared = SERVER_STATE.read().await;
    let database = server.database("secrets")?;
    let dir = tempfile::tempdir()?;
    let user_file = dir.path().join("user");
    let password_file = dir.path().join("password");
    std::fs::write(&user_file, read_secret("user", &server.user_secret)?)?;
    std::fs::write(&password_file, "not the password\n")?;

    let mut key = server.key(&database, false);
    key.user_secret = format!("file://{}", user_file.display());
    key.password_secret = format!("file://{}", password_file.display());
    let settings = settings()?;

    let (stale, created) = pool_for(settings, &key)?;
    assert!(created);
    let err = anyhow::Error::from(stale.pool.get_conn().await.unwrap_err());
    assert!(format!("{err:#}").contains("Access denied"), "{err:#}");
    assert!(!should_retry(&err));

    // The secret changes on disk: the next caller gets a pool that logs in with it.
    std::fs::write(&password_file, read_secret("password", &server.password_secret)?)?;
    let (fresh, created) = pool_for(settings, &key)?;
    assert!(created);
    fresh.pool.get_conn().await?.ping().await?;
    let (_, created) = pool_for(settings, &key)?;
    assert!(!created);

    // The replaced pool is closed once nothing uses it any more.
    let Some(mut admin) = server.admin().await? else {
        return Ok(());
    };
    let id: Option<u64> = fresh.pool.get_conn().await?.query_first("SELECT CONNECTION_ID()").await?;
    let id = id.unwrap();
    assert_eq!(still_connected(&mut admin, &[id]).await?, 1);
    std::fs::write(&user_file, read_secret("admin user", &std::env::var("MONONOKE_TEST_MYSQL_ADMIN_USER_SECRET")?)?)?;
    std::fs::write(
        &password_file,
        read_secret("admin password", &std::env::var("MONONOKE_TEST_MYSQL_ADMIN_PASSWORD_SECRET")?)?,
    )?;
    let (rotated, created) = pool_for(settings, &key)?;
    assert!(created);
    rotated.pool.get_conn().await?.ping().await?;
    // Still held by `fresh`: left alone.
    assert_eq!(still_connected(&mut admin, &[id]).await?, 1);
    drop(fresh);
    pool_for(settings, &key)?;
    let mut left = 1;
    for _ in 0..50 {
        left = still_connected(&mut admin, &[id]).await?;
        if left == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(left, 0, "the replaced pool kept its connection");
    Ok(())
}

#[mononoke::fbinit_test]
async fn tls_modes(_fb: FacebookInit) -> Result<()> {
    let Some(server) = Server::from_env() else {
        return Ok(());
    };
    let _shared = SERVER_STATE.read().await;
    let key = server.key("mysql", false);
    let user = read_secret("user", &server.user_secret)?;
    let password = read_secret("password", &server.password_secret)?;
    let connect = |vars: Vec<(&'static str, String)>| {
        let vars: HashMap<&str, String> = vars.into_iter().collect();
        let settings = Settings::from_vars(|name| vars.get(name).cloned()).unwrap();
        let opts = build_opts(&settings, &key, &user, &password, None).unwrap();
        async move {
            let mut conn = Conn::new(opts).await?;
            let cipher: Option<(String, String)> =
                conn.query_first("SHOW SESSION STATUS LIKE 'Ssl_cipher'").await?;
            Ok::<_, mysql_async::Error>(cipher.map_or(String::new(), |(_, cipher)| cipher))
        }
    };
    let mode = |mode: &str| ("MONONOKE_MYSQL_TLS_MODE", mode.to_string());

    assert!(!connect(vec![mode("required")]).await?.is_empty());
    assert!(connect(vec![mode("disabled")]).await?.is_empty());
    // The server certificate is not signed by a system CA.
    assert!(connect(vec![mode("verify-identity")]).await.is_err());

    // With nothing set, the server is verified unless it is named by a
    // loopback address: the same server by another name is refused.
    if let Ok(other_name) = std::env::var("MONONOKE_TEST_MYSQL_OTHER_NAME") {
        let by_other_name = |vars: Vec<(&'static str, String)>| {
            let vars: HashMap<&str, String> = vars.into_iter().collect();
            let settings = Settings::from_vars(|name| vars.get(name).cloned()).unwrap();
            let mut key = key.clone();
            key.host = other_name.clone();
            let opts = build_opts(&settings, &key, &user, &password, None).unwrap();
            async move { Conn::new(opts).await.map(|_| ()) }
        };
        let err = by_other_name(vec![]).await.unwrap_err();
        assert!(matches!(err, mysql_async::Error::Io(_)), "{err:?}");
        by_other_name(vec![mode("required")]).await?;
        if server.host == "127.0.0.1" {
            assert!(!connect(vec![]).await?.is_empty());
        }
    } else {
        eprintln!("MONONOKE_TEST_MYSQL_OTHER_NAME is not set: not checking the default for other hosts");
    }

    if let Ok(ca) = std::env::var("MONONOKE_MYSQL_TLS_CA") {
        let ca = ("MONONOKE_MYSQL_TLS_CA", ca);
        assert!(!connect(vec![ca.clone()]).await?.is_empty());
        assert!(!connect(vec![ca.clone(), mode("verify-ca")]).await?.is_empty());
    } else {
        eprintln!("MONONOKE_MYSQL_TLS_CA is not set: not checking verification");
    }
    if let Ok(wrong_ca) = std::env::var("MONONOKE_TEST_MYSQL_WRONG_CA") {
        let wrong_ca = ("MONONOKE_MYSQL_TLS_CA", wrong_ca);
        let err = connect(vec![wrong_ca.clone()]).await.unwrap_err();
        assert!(matches!(err, mysql_async::Error::Io(_)), "{err:?}");
        assert_eq!(classify(&anyhow::Error::from(err)), Some(MysqlErrorKind::Other));
        assert!(connect(vec![wrong_ca, mode("verify-ca")]).await.is_err());
    } else {
        eprintln!("MONONOKE_TEST_MYSQL_WRONG_CA is not set: not checking rejection");
    }
    Ok(())
}
