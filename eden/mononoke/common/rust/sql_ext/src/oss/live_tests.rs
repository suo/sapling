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
//! The read-only server test also needs an account that may set global
//! variables (`MONONOKE_TEST_MYSQL_ADMIN_USER_SECRET` and
//! `MONONOKE_TEST_MYSQL_ADMIN_PASSWORD_SECRET`); it makes the whole server
//! read-only for a moment, so do not run other test binaries beside it.

use std::collections::HashMap;
use std::time::Duration;

use anyhow::Result;
use anyhow::anyhow;
use fbinit::FacebookInit;
use metadata::Metadata;
use mononoke_macros::mononoke;
use mysql_async::Conn;
use mysql_async::prelude::Queryable;
use sql::Connection as SqlConnection;
use sql_query_telemetry::SqlQueryTelemetry;

use super::MysqlErrorKind;
use super::classify;
use super::create_oss_mysql_connections;
use super::is_lock_wait_timeout;
use super::mysql::PoolKey;
use super::mysql::Settings;
use super::mysql::build_opts;
use super::mysql::pool_for;
use super::mysql::settings;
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
    assert_eq!(conn.shard_name(), database);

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
    assert_eq!(read_committed.shard_name(), database);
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

#[mononoke::fbinit_test]
async fn read_only_server_is_retryable(fb: FacebookInit) -> Result<()> {
    let Some(server) = Server::from_env() else {
        return Ok(());
    };
    let (Ok(admin_user), Ok(admin_password)) = (
        std::env::var("MONONOKE_TEST_MYSQL_ADMIN_USER_SECRET"),
        std::env::var("MONONOKE_TEST_MYSQL_ADMIN_PASSWORD_SECRET"),
    ) else {
        eprintln!("MONONOKE_TEST_MYSQL_ADMIN_*_SECRET are not set: skipping");
        return Ok(());
    };
    let _exclusive = SERVER_STATE.write().await;
    let database = server.database("failover")?;
    let connections = server.connect(&database, false).await?;
    let conn = &connections.write_connection;
    let insert = |id: u64| async move {
        InsertRows::query(conn, telemetry(fb), &[(&id, &"row".to_string(), &true, &None)]).await
    };
    insert(1).await?;

    let mut admin = Conn::new(build_opts(
        settings()?,
        &server.key("mysql", false),
        &read_secret("admin user", &admin_user)?,
        &read_secret("admin password", &admin_password)?,
        None,
    )?)
    .await?;

    // What a demoted primary looks like to connections that are already open.
    admin.query_drop("SET GLOBAL read_only = ON").await?;
    let res = insert(2).await;
    admin.query_drop("SET GLOBAL read_only = OFF").await?;
    let err = res.unwrap_err();
    assert_eq!(classify(&err), Some(MysqlErrorKind::ReadOnlyServer), "{err:#}");
    assert!(should_retry(&err));
    assert_eq!(SelectRows::query(conn, telemetry(fb)).await?.len(), 1);

    insert(2).await?;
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
