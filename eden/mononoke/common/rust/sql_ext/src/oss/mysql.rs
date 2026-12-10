/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

//! Connections to a stock MySQL 8 server.
//!
//! The storage config names a database by host, port, database name and two
//! secret references (see `secrets`). Everything else is process-wide and
//! comes from the environment:
//!
//! | Variable | Meaning | Default |
//! |---|---|---|
//! | `MONONOKE_MYSQL_TLS_MODE` | `disabled` (plaintext), `required` (encrypt, do not verify the server), `verify-ca` or `verify-identity` | `verify-identity`; `required` for a loopback host when no CA is given |
//! | `MONONOKE_MYSQL_TLS_CA` | PEM file with the CA certificates to trust instead of the system ones | none |
//! | `MONONOKE_MYSQL_POOL_MAX` | most connections per pool | 50 |
//! | `MONONOKE_MYSQL_POOL_MIN` | idle connections a pool keeps open | 2, or the maximum if smaller |
//! | `MONONOKE_MYSQL_POOL_IDLE_TIMEOUT_MS` | how long further idle connections stay open | 60000 |
//! | `MONONOKE_MYSQL_CONN_MAX_AGE_MS` | connections are replaced at this age; 0 for never | 1800000 |
//! | `MONONOKE_MYSQL_CONNECT_TIMEOUT_MS` | time allowed to get a connection: waiting for a free one when the pool is at its limit, and opening a new one | 10000 |
//! | `MONONOKE_MYSQL_QUERY_TIMEOUT_MS` | server-side limit for a `SELECT`; 0 for none | 10000 |
//! | `MONONOKE_MYSQL_WRITE_TIMEOUT_MS` | how long a statement that changes data may take; 0 for no limit | 60000 |
//! | `MONONOKE_MYSQL_SCHEMA_CHECK` | `compatible`: refuse a database whose schema is behind what this build expects; `strict`: also one that is ahead; `off` | `compatible` |
//!
//! There is one pool per database and mode (read-write or read-only), shared
//! by every store that uses the database.
//!
//! Every session sets its own `sql_mode`, isolation level, time zone and
//! character set, so the server's defaults for those do not matter.
//!
//! The client library opens connections and takes them from the pool on its
//! own, without limits on either. The limits here are therefore put around
//! each statement that runs outside a transaction and around the start of a
//! transaction (`statement`): first a bounded wait for the pool to have a
//! connection to give, then a deadline for connecting and getting an answer.

use std::collections::HashMap;
use std::future::Future;
use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::LazyLock;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::sync::RwLock;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;

use anyhow::Context;
use anyhow::Result;
use anyhow::anyhow;
use anyhow::bail;
use mysql_async::Opts;
use mysql_async::OptsBuilder;
use mysql_async::Pool;
use mysql_async::PoolConstraints;
use mysql_async::PoolOpts;
use mysql_async::SslOpts;
use mysql_async::prelude::Queryable;
use sql::Connection as SqlConnection;
use sql::sql_common::mysql::ConnectionStats;
use sql::sql_common::mysql::OssConnection;

use super::errors::ConnectorError;
use super::errors::MysqlErrorKind;
use super::errors::classify;
use super::errors::is_write;
use super::schema_check::SchemaCheck;
use super::schema_check::SchemaVersions;
use super::secrets::read_secret;
use crate::Connection;
use crate::SqlConnections;

const TCP_KEEPALIVE: Duration = Duration::from_secs(60);
/// What the server enforces itself is given this long to arrive as its error.
const DEADLINE_SLACK: Duration = Duration::from_secs(2);
/// Read-only connections are looked for at most this often per pool.
const EVICTION_PAUSE: Duration = Duration::from_secs(5);
/// Room for the optimizer to plan a lookup of as many ids as a statement
/// can carry (the default, 8 MiB, is enough for some 30000): past it MySQL
/// reads every row the rest of the condition leaves instead.
const RANGE_OPTIMIZER_MAX_MEM_SIZE: u64 = 256 << 20;
/// MySQL 8's default mode. Strict, so that a value that does not fit is an
/// error; and without the modes that change how literals are quoted
/// (NO_BACKSLASH_ESCAPES, ANSI_QUOTES), which the query layer relies on.
const SQL_MODE: &str = "ONLY_FULL_GROUP_BY,STRICT_TRANS_TABLES,NO_ZERO_IN_DATE,NO_ZERO_DATE,\
ERROR_FOR_DIVISION_BY_ZERO,NO_ENGINE_SUBSTITUTION";
/// A connection idle for longer is replaced instead of reused: something on
/// the way to the server may have dropped it without telling either end.
const MAX_IDLE: Duration = Duration::from_secs(300);

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) enum TlsMode {
    Disabled,
    /// Encrypt, but accept any server certificate.
    Required,
    /// Also check that the certificate chains to a trusted CA.
    VerifyCa,
    /// Also check that the certificate is for the host being connected to.
    VerifyIdentity,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Settings {
    /// `None` when not configured: see `tls_mode_for`.
    pub tls_mode: Option<TlsMode>,
    pub tls_ca: Option<PathBuf>,
    pub pool_min: usize,
    pub pool_max: usize,
    pub pool_idle_timeout: Duration,
    pub conn_max_age: Option<Duration>,
    pub connect_timeout: Duration,
    pub query_timeout: Option<Duration>,
    pub write_timeout: Option<Duration>,
    pub schema_check: SchemaCheck,
}

impl Settings {
    /// Build the settings from `MONONOKE_MYSQL_*` variables, read with `var`.
    pub(crate) fn from_vars(var: impl Fn(&str) -> Option<String>) -> Result<Self> {
        let var = |name: &str| var(name).filter(|value| !value.is_empty());
        let number = |name: &str, default: u64| -> Result<u64> {
            match var(name) {
                None => Ok(default),
                Some(value) => value
                    .parse()
                    .with_context(|| format!("{name}={value:?} is not a number")),
            }
        };
        let millis = |name: &str, default: u64| number(name, default).map(Duration::from_millis);
        let nonzero = |d: Duration| (!d.is_zero()).then_some(d);

        let tls_ca = var("MONONOKE_MYSQL_TLS_CA").map(PathBuf::from);
        let tls_mode = match var("MONONOKE_MYSQL_TLS_MODE").as_deref() {
            None => None,
            Some("disabled") => Some(TlsMode::Disabled),
            Some("required") => Some(TlsMode::Required),
            Some("verify-ca") => Some(TlsMode::VerifyCa),
            Some("verify-identity") => Some(TlsMode::VerifyIdentity),
            Some(other) => bail!(
                "MONONOKE_MYSQL_TLS_MODE={other:?}: expected disabled, required, verify-ca or verify-identity"
            ),
        };
        let schema_check = match var("MONONOKE_MYSQL_SCHEMA_CHECK").as_deref() {
            None | Some("compatible") => SchemaCheck::Compatible,
            Some("strict") => SchemaCheck::Strict,
            Some("off") => SchemaCheck::Off,
            Some(other) => {
                bail!("MONONOKE_MYSQL_SCHEMA_CHECK={other:?}: expected compatible, strict or off")
            }
        };
        let pool_max = number("MONONOKE_MYSQL_POOL_MAX", 50)? as usize;
        // The default follows a smaller maximum.
        let pool_min = number("MONONOKE_MYSQL_POOL_MIN", pool_max.min(2) as u64)? as usize;
        if pool_max == 0 || pool_min > pool_max {
            bail!(
                "MONONOKE_MYSQL_POOL_MIN ({pool_min}) must not exceed MONONOKE_MYSQL_POOL_MAX ({pool_max}), which must not be 0"
            );
        }
        Ok(Settings {
            tls_mode,
            tls_ca,
            pool_min,
            pool_max,
            pool_idle_timeout: millis("MONONOKE_MYSQL_POOL_IDLE_TIMEOUT_MS", 60_000)?,
            conn_max_age: nonzero(millis("MONONOKE_MYSQL_CONN_MAX_AGE_MS", 1_800_000)?),
            connect_timeout: millis("MONONOKE_MYSQL_CONNECT_TIMEOUT_MS", 10_000)?,
            query_timeout: nonzero(millis("MONONOKE_MYSQL_QUERY_TIMEOUT_MS", 10_000)?),
            write_timeout: nonzero(millis("MONONOKE_MYSQL_WRITE_TIMEOUT_MS", 60_000)?),
            schema_check,
        })
    }

    /// The server is verified unless the mode says otherwise. The one
    /// exception is a loopback host with no CA to check it against, where a
    /// self-signed server certificate is the norm.
    pub(crate) fn tls_mode_for(&self, host: &str) -> TlsMode {
        match self.tls_mode {
            Some(mode) => mode,
            None if self.tls_ca.is_none() && is_loopback(host) => TlsMode::Required,
            None => TlsMode::VerifyIdentity,
        }
    }

    fn ssl_opts(&self, host: &str) -> Option<SslOpts> {
        let trusted = |opts: SslOpts| match &self.tls_ca {
            Some(ca) => opts
                .with_root_certs(vec![ca.clone().into()])
                .with_disable_built_in_roots(true),
            None => opts,
        };
        match self.tls_mode_for(host) {
            TlsMode::Disabled => None,
            TlsMode::Required => Some(SslOpts::default().with_danger_accept_invalid_certs(true)),
            TlsMode::VerifyCa => {
                Some(trusted(SslOpts::default()).with_danger_skip_domain_validation(true))
            }
            TlsMode::VerifyIdentity => Some(trusted(SslOpts::default())),
        }
    }
}

fn is_loopback(host: &str) -> bool {
    let host = host.trim_start_matches('[').trim_end_matches(']');
    match host.parse::<IpAddr>() {
        Ok(ip) => ip.is_loopback(),
        Err(_) => host.eq_ignore_ascii_case("localhost"),
    }
}

pub(crate) fn settings() -> Result<&'static Settings> {
    static SETTINGS: OnceLock<Settings> = OnceLock::new();
    if let Some(settings) = SETTINGS.get() {
        return Ok(settings);
    }
    let settings = Settings::from_vars(|name| std::env::var(name).ok())?;
    Ok(SETTINGS.get_or_init(|| settings))
}

/// What identifies a pool: a database, how to log in, and the session mode.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct PoolKey {
    pub host: String,
    pub port: u16,
    pub database: String,
    pub user_secret: String,
    pub password_secret: String,
    pub readonly: bool,
    pub read_committed: bool,
}

impl PoolKey {
    pub(crate) fn new(
        host: String,
        port: i16,
        database: String,
        user_secret: String,
        password_secret: String,
        readonly: bool,
    ) -> Result<Self> {
        let port = u16::try_from(port)
            .ok()
            .filter(|port| *port != 0)
            .ok_or_else(|| anyhow!("invalid MySQL port {port} for {host}"))?;
        if host.is_empty() || database.is_empty() {
            bail!("a MySQL database needs a host and a database name");
        }
        Ok(PoolKey {
            host,
            port,
            database,
            user_secret,
            password_secret,
            readonly,
            read_committed: false,
        })
    }

    pub(crate) fn describe(&self) -> String {
        format!("MySQL database `{}` at {}:{}", self.database, self.host, self.port)
    }

    /// The shard name of the pool's connections: one pool, one label.
    fn label(&self) -> String {
        let mut label = format!("{}@{}:{}", self.database, self.host, self.port);
        if self.readonly {
            label.push_str(",ro");
        }
        if self.read_committed {
            label.push_str(",rc");
        }
        label
    }
}

/// What the limits around a statement need to know of its pool.
pub(crate) struct PoolHandle {
    pub key: PoolKey,
    /// What the pool was created with.
    pub settings: Settings,
    pool: Pool,
    evicting: AtomicBool,
    pub schema: tokio::sync::OnceCell<SchemaVersions>,
}

impl PoolHandle {
    pub(crate) fn pool(&self) -> &Pool {
        &self.pool
    }

    /// Wait until the pool can give out a connection: it has an idle one,
    /// or room for a new one.
    async fn wait_for_connection(&self, limit: Duration) -> Result<()> {
        let metrics = self.pool.metrics();
        let exhausted = || {
            metrics.connections_in_pool.load(Ordering::Relaxed) == 0
                && metrics.connection_count.load(Ordering::Relaxed) >= self.settings.pool_max
        };
        if !exhausted() {
            return Ok(());
        }
        let start = Instant::now();
        let mut pause = Duration::from_millis(2);
        while exhausted() {
            if start.elapsed() >= limit {
                return Err(ConnectorError::PoolExhausted {
                    database: self.key.describe(),
                    max: self.settings.pool_max,
                    waited: limit,
                }
                .into());
            }
            tokio::time::sleep(pause).await;
            pause = (pause * 2).min(Duration::from_millis(50));
        }
        Ok(())
    }

    /// Close the pool's idle connections to a server that has become
    /// read-only, as a primary does when another takes over: new
    /// connections then reach the new primary. In the background, and not
    /// more often than every `EVICTION_PAUSE`.
    fn evict_read_only_connections(self: &Arc<Self>) {
        if self.evicting.swap(true, Ordering::AcqRel) {
            return;
        }
        let this = self.clone();
        tokio::spawn(async move {
            let closed = this.close_read_only_connections().await;
            if closed > 0 {
                tracing::warn!(
                    "closed {} connection(s) to {}: the server they reach is read-only",
                    closed,
                    this.key.describe()
                );
            }
            tokio::time::sleep(EVICTION_PAUSE).await;
            this.evicting.store(false, Ordering::Release);
        });
    }

    async fn close_read_only_connections(&self) -> usize {
        let start = Instant::now();
        let mut writable = Vec::new();
        let mut closed = 0;
        // The pool hands out its idle connections before it opens a new
        // one, so a connection younger than this loop means they are done.
        for _ in 0..self.settings.pool_max {
            let conn = tokio::time::timeout(Duration::from_secs(2), self.pool.get_conn()).await;
            let Ok(Ok(mut conn)) = conn else {
                break;
            };
            let state: Option<(i64, Option<i64>)> = conn
                .query_first(
                    "SELECT @@global.read_only OR @@global.super_read_only, \
                     TIMESTAMPDIFF(MICROSECOND, @mononoke_connected_at, NOW(6))",
                )
                .await
                .ok()
                .flatten();
            match state {
                Some((0, age)) => {
                    let age = age.map(|micros| Duration::from_micros(micros.max(0) as u64));
                    let new = age.is_none_or(|age| age <= start.elapsed());
                    writable.push(conn);
                    if new {
                        break;
                    }
                }
                _ => {
                    closed += 1;
                    let _ = conn.disconnect().await;
                }
            }
        }
        closed
    }
}

struct PoolEntry {
    connection: OssConnection,
    // What the pool logs in with, to notice when the secret files change.
    user: String,
    password: String,
}

#[derive(Default)]
struct Registry {
    pools: HashMap<PoolKey, PoolEntry>,
    // Which pool a connection came from, by the address of its stats. The
    // stats are kept alive here so that an address is never reused.
    keys: HashMap<usize, (Arc<ConnectionStats>, Arc<PoolHandle>)>,
    // Pools replaced after their secrets changed, until their last user is
    // gone.
    retired: Vec<OssConnection>,
}

impl Registry {
    /// Close the retired pools that only this registry still refers to.
    fn close_unused_retired_pools(&mut self) {
        let mut still_used = Vec::new();
        for connection in std::mem::take(&mut self.retired) {
            // One reference here, one in `keys`.
            if Arc::strong_count(&connection.stats) > 2 {
                still_used.push(connection);
                continue;
            }
            self.keys.remove(&(Arc::as_ptr(&connection.stats) as usize));
            if let Ok(runtime) = tokio::runtime::Handle::try_current() {
                runtime.spawn(async move {
                    let _ = connection.pool.disconnect().await;
                });
            }
        }
        self.retired = still_used;
    }
}

static REGISTRY: LazyLock<Mutex<Registry>> = LazyLock::new(Default::default);
/// The pools by the shard name of their connections, which is what the
/// query layer has at hand when it runs a statement.
static HANDLES: LazyLock<RwLock<HashMap<String, Arc<PoolHandle>>>> =
    LazyLock::new(Default::default);
static ANY_POOL: AtomicBool = AtomicBool::new(false);

fn handle_for_shard(shard_name: &str) -> Option<Arc<PoolHandle>> {
    if !ANY_POOL.load(Ordering::Relaxed) {
        return None;
    }
    HANDLES
        .read()
        .expect("lock poisoned")
        .get(shard_name)
        .cloned()
}

pub(crate) fn handle_for(connection: &Connection) -> Option<Arc<PoolHandle>> {
    let SqlConnection::OssMysql(oss) = &connection.inner else {
        return None;
    };
    let registry = REGISTRY.lock().expect("lock poisoned");
    registry
        .keys
        .get(&(Arc::as_ptr(&oss.stats) as usize))
        .map(|(_, handle)| handle.clone())
}

/// Run a statement outside a transaction, or the start of a transaction, on
/// the database with this shard name. For a stock MySQL database this waits
/// for the pool to have a connection for at most the connect timeout, then
/// allows that time again plus the statement's own limit for connecting and
/// the answer. A read-only server's answer also makes the pool drop its
/// connections to that server.
pub async fn statement<T>(shard_name: &str, fut: impl Future<Output = Result<T>>) -> Result<T> {
    let Some(handle) = handle_for_shard(shard_name) else {
        return fut.await;
    };
    let settings = &handle.settings;
    handle.wait_for_connection(settings.connect_timeout).await?;
    let limit = if is_write() {
        settings.write_timeout
    } else {
        settings.query_timeout.map(|limit| limit + DEADLINE_SLACK)
    };
    let result = match limit {
        None => fut.await,
        Some(limit) => {
            let limit = settings.connect_timeout + limit;
            match tokio::time::timeout(limit, fut).await {
                Ok(result) => result,
                Err(_) => Err(ConnectorError::Deadline {
                    database: handle.key.describe(),
                    limit,
                }
                .into()),
            }
        }
    };
    if let Err(err) = &result
        && classify(err) == Some(MysqlErrorKind::ReadOnlyServer)
    {
        handle.evict_read_only_connections();
    }
    result
}

/// Let the pool of the database with this shard name react to an error
/// that one of its statements returned: after a read-only server's answer
/// it drops its connections to that server. This is how a statement inside
/// a transaction, which does not go through `statement`, gets there.
pub fn note_query_error(shard_name: &str, err: &anyhow::Error) {
    if classify(err) == Some(MysqlErrorKind::ReadOnlyServer)
        && let Some(handle) = handle_for_shard(shard_name)
    {
        handle.evict_read_only_connections();
    }
}

/// Pause before another attempt at a transaction that lost a race with a
/// concurrent one, so that the contenders do not all meet again. Does
/// nothing for a database that is not a stock MySQL server.
pub async fn backoff_after_contention(connection: &Connection, attempt: usize) {
    use std::hash::BuildHasher;

    if !matches!(connection.inner, SqlConnection::OssMysql(_)) {
        return;
    }
    // Up to 5 ms after the first attempt, doubling to at most 320 ms.
    let ceiling = Duration::from_millis(5) * (1 << attempt.clamp(1, 7).saturating_sub(1));
    let random = std::hash::RandomState::new().hash_one(attempt);
    let pause = ceiling.mul_f64((random % 1000) as f64 / 1000.0);
    tokio::time::sleep(pause).await;
}

/// Statements run on every new connection. Nothing that queries depend on
/// is left to the server's defaults, which an operator can change.
fn init_statements(settings: &Settings, key: &PoolKey) -> Vec<String> {
    let isolation = if key.read_committed {
        "READ-COMMITTED"
    } else {
        "REPEATABLE-READ"
    };
    // Literals compare byte by byte, like the columns do; and datetimes mean
    // the same in every session.
    let mut session = vec![
        format!("SESSION sql_mode = '{SQL_MODE}'"),
        "SESSION time_zone = '+00:00'".to_string(),
        format!("SESSION transaction_isolation = '{isolation}'"),
        format!("SESSION range_optimizer_max_mem_size = {RANGE_OPTIMIZER_MAX_MEM_SIZE}"),
        // Tells connections made before a failover from those made after.
        "@mononoke_connected_at = NOW(6)".to_string(),
    ];
    if let Some(timeout) = settings.query_timeout {
        session.push(format!(
            "SESSION max_execution_time = {}",
            timeout.as_millis()
        ));
    }
    if key.readonly {
        session.push("SESSION transaction_read_only = ON".to_string());
    }
    vec![
        "SET NAMES utf8mb4 COLLATE utf8mb4_0900_bin".to_string(),
        format!("SET {}", session.join(", ")),
    ]
}

pub(crate) fn build_opts(
    settings: &Settings,
    key: &PoolKey,
    user: &str,
    password: &str,
    database: Option<&str>,
) -> Result<Opts> {
    let constraints = PoolConstraints::new(settings.pool_min, settings.pool_max)
        .ok_or_else(|| anyhow!("invalid MySQL pool limits"))?;
    let mut pool_opts = PoolOpts::default()
        .with_constraints(constraints)
        .with_inactive_connection_ttl(settings.pool_idle_timeout)
        // A reset would undo the session settings made on connect.
        .with_reset_connection(false);
    if let Some(max_age) = settings.conn_max_age {
        pool_opts = pool_opts
            .with_abs_conn_ttl(Some(max_age))
            .with_abs_conn_ttl_jitter(Some(max_age / 10));
    }
    let builder = OptsBuilder::default()
        .ip_or_hostname(key.host.clone())
        .tcp_port(key.port)
        .user(Some(user))
        .pass(Some(password))
        .db_name(database)
        .prefer_socket(false)
        .tcp_keepalive(Some(TCP_KEEPALIVE))
        .conn_ttl(MAX_IDLE)
        .init(init_statements(settings, key))
        .ssl_opts(settings.ssl_opts(&key.host))
        .pool_opts(pool_opts);
    Ok(Opts::from(builder))
}

/// The pool for `key`, creating it if needed. The second value says whether
/// it was created now.
///
/// The secret files are read on every call. A pool logs in with what they
/// held when it was created, so when they change a new pool replaces the old
/// one for later callers; stores that already hold the old pool keep it.
pub(crate) fn pool_for(settings: &Settings, key: &PoolKey) -> Result<(OssConnection, bool)> {
    let user = read_secret("user", &key.user_secret)?;
    let password = read_secret("password", &key.password_secret)?;

    let mut registry = REGISTRY.lock().expect("lock poisoned");
    registry.close_unused_retired_pools();
    if let Some(entry) = registry.pools.get(key)
        && entry.user == user
        && entry.password == password
    {
        return Ok((entry.connection.clone(), false));
    }
    let opts = build_opts(settings, key, &user, &password, Some(&key.database))?;
    let stats = Arc::new(ConnectionStats::new(key.database.clone()));
    let pool = Pool::new(opts);
    let handle = Arc::new(PoolHandle {
        key: key.clone(),
        settings: settings.clone(),
        pool: pool.clone(),
        evicting: AtomicBool::new(false),
        schema: tokio::sync::OnceCell::new(),
    });
    let connection = OssConnection::new(pool, stats.clone());
    registry
        .keys
        .insert(Arc::as_ptr(&stats) as usize, (stats, handle.clone()));
    HANDLES
        .write()
        .expect("lock poisoned")
        .insert(key.label(), handle.clone());
    ANY_POOL.store(true, Ordering::Relaxed);
    let replaced = registry.pools.insert(
        key.clone(),
        PoolEntry {
            connection: connection.clone(),
            user,
            password,
        },
    );
    if let Some(replaced) = replaced {
        registry.retired.push(replaced.connection);
        registry.close_unused_retired_pools();
    }
    Ok((connection, true))
}

pub(crate) fn wrap(connection: OssConnection, key: &PoolKey) -> Connection {
    Connection {
        inner: SqlConnection::OssMysql(connection),
        shard_name: key.label(),
    }
}

/// Fail early, and with a clear message, when a database cannot be reached.
async fn check_connection(
    settings: &Settings,
    key: &PoolKey,
    connection: &OssConnection,
) -> Result<()> {
    let ping = async {
        let mut conn = connection.pool.get_conn().await?;
        conn.ping().await
    };
    match tokio::time::timeout(settings.connect_timeout, ping).await {
        Ok(Ok(())) => Ok(()),
        Ok(Err(err)) => {
            Err(anyhow::Error::from(err).context(format!("while connecting to {}", key.describe())))
        }
        Err(_) => Err(anyhow!(
            "timed out after {:?} connecting to {}",
            settings.connect_timeout,
            key.describe()
        )),
    }
}

/// Connect to a database on a stock MySQL server.
///
/// `user_secret` and `password_secret` are `file:///path` references. There is
/// one endpoint, so the write, read and read-master connections are the same
/// pool. With `readonly` its sessions are read-only and the server rejects
/// writes.
pub async fn create_oss_mysql_connections(
    host: String,
    port: i16,
    database: String,
    user_secret: String,
    password_secret: String,
    readonly: bool,
) -> Result<SqlConnections> {
    let settings = settings()?;
    let key = PoolKey::new(host, port, database, user_secret, password_secret, readonly)?;
    let (connection, created) =
        pool_for(settings, &key).with_context(|| format!("while setting up {}", key.describe()))?;
    if created {
        check_connection(settings, &key, &connection).await?;
    }
    Ok(SqlConnections::new_single(wrap(connection, &key)))
}

/// The name of the database a stock MySQL connection uses.
pub fn database_name(connection: &Connection) -> Option<String> {
    handle_for(connection).map(|handle| handle.key.database.clone())
}

/// Fail unless the database has the schema that a store with this SQLite
/// schema needs (see `schema_check`). Connections that are not to a stock
/// MySQL server pass.
pub async fn check_schema(connections: &SqlConnections, sqlite_schema: &str) -> Result<()> {
    let Some(handle) = handle_for(&connections.write_connection) else {
        return Ok(());
    };
    super::schema_check::check(handle.settings.schema_check, &handle, sqlite_schema).await
}

/// A connection to the same database whose sessions use READ COMMITTED
/// instead of the server default (REPEATABLE READ), for stores whose writes
/// would otherwise deadlock on gap locks.
///
/// Connections that are not to a stock MySQL server are returned unchanged.
pub fn with_read_committed(connection: Connection) -> Connection {
    let SqlConnection::OssMysql(oss) = &connection.inner else {
        return connection;
    };
    let key = {
        let registry = REGISTRY.lock().expect("lock poisoned");
        registry
            .keys
            .get(&(Arc::as_ptr(&oss.stats) as usize))
            .map(|(_, handle)| handle.key.clone())
    };
    let Some(mut key) = key else {
        return connection;
    };
    key.read_committed = true;
    match settings().and_then(|settings| pool_for(settings, &key)) {
        Ok((read_committed, _created)) => wrap(read_committed, &key),
        Err(err) => {
            tracing::warn!(
                "using the default isolation level for {}: {:#}",
                key.describe(),
                err
            );
            connection
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use mononoke_macros::mononoke;

    use super::*;

    fn settings_from(vars: &[(&str, &str)]) -> Result<Settings> {
        let vars: HashMap<String, String> = vars
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        Settings::from_vars(|name| vars.get(name).cloned())
    }

    fn key(readonly: bool, read_committed: bool) -> PoolKey {
        let mut key = PoolKey::new(
            "db.example".to_string(),
            3306,
            "mononoke".to_string(),
            "file:///secrets/user".to_string(),
            "file:///secrets/password".to_string(),
            readonly,
        )
        .unwrap();
        key.read_committed = read_committed;
        key
    }

    #[mononoke::test]
    fn default_settings() {
        let settings = settings_from(&[]).unwrap();
        assert_eq!(settings.tls_mode, None);
        assert_eq!(settings.tls_ca, None);
        assert_eq!((settings.pool_min, settings.pool_max), (2, 50));
        assert_eq!(settings.conn_max_age, Some(Duration::from_secs(1800)));
        assert_eq!(settings.query_timeout, Some(Duration::from_secs(10)));
    }

    #[mononoke::test]
    fn a_ca_turns_on_verification() {
        let settings = settings_from(&[("MONONOKE_MYSQL_TLS_CA", "/certs/ca.pem")]).unwrap();
        for host in ["db.example", "127.0.0.1"] {
            assert_eq!(settings.tls_mode_for(host), TlsMode::VerifyIdentity);
            let ssl = settings.ssl_opts(host).unwrap();
            assert!(!ssl.accept_invalid_certs());
            assert!(!ssl.skip_domain_validation());
            assert_eq!(ssl.root_certs().len(), 1);
        }

        let settings = settings_from(&[
            ("MONONOKE_MYSQL_TLS_CA", "/certs/ca.pem"),
            ("MONONOKE_MYSQL_TLS_MODE", "verify-ca"),
        ])
        .unwrap();
        let ssl = settings.ssl_opts("db.example").unwrap();
        assert!(!ssl.accept_invalid_certs());
        assert!(ssl.skip_domain_validation());
    }

    #[mononoke::test]
    fn the_server_is_verified_by_default() {
        let settings = settings_from(&[]).unwrap();
        // Against the system trust store: there is no CA to add.
        for host in ["db.example", "10.1.2.3", "2001:db8::1", "localhost.example"] {
            assert_eq!(settings.tls_mode_for(host), TlsMode::VerifyIdentity, "{host}");
            let ssl = settings.ssl_opts(host).unwrap();
            assert!(!ssl.accept_invalid_certs(), "{host}");
            assert!(!ssl.skip_domain_validation(), "{host}");
            assert!(ssl.root_certs().is_empty(), "{host}");
        }
        // Still encrypted, never plaintext.
        for host in ["127.0.0.1", "127.8.9.10", "::1", "[::1]", "localhost", "LOCALHOST"] {
            assert_eq!(settings.tls_mode_for(host), TlsMode::Required, "{host}");
            assert!(settings.ssl_opts(host).unwrap().accept_invalid_certs(), "{host}");
        }
    }

    #[mononoke::test]
    fn tls_modes() {
        let ssl = |mode| {
            settings_from(&[("MONONOKE_MYSQL_TLS_MODE", mode)])
                .unwrap()
                .ssl_opts("db.example")
        };
        // Only an explicit choice gives up verification or encryption.
        assert!(ssl("disabled").is_none());
        assert!(ssl("required").unwrap().accept_invalid_certs());
        assert!(!ssl("verify-identity").unwrap().accept_invalid_certs());
        let loopback = settings_from(&[("MONONOKE_MYSQL_TLS_MODE", "verify-identity")]).unwrap();
        assert!(!loopback.ssl_opts("127.0.0.1").unwrap().accept_invalid_certs());
        assert!(settings_from(&[("MONONOKE_MYSQL_TLS_MODE", "preferred")]).is_err());
    }

    #[mononoke::test]
    fn overrides_and_bad_values() {
        let settings = settings_from(&[
            ("MONONOKE_MYSQL_POOL_MIN", "0"),
            ("MONONOKE_MYSQL_POOL_MAX", "7"),
            ("MONONOKE_MYSQL_CONN_MAX_AGE_MS", "0"),
            ("MONONOKE_MYSQL_QUERY_TIMEOUT_MS", "0"),
            ("MONONOKE_MYSQL_CONNECT_TIMEOUT_MS", "250"),
        ])
        .unwrap();
        assert_eq!((settings.pool_min, settings.pool_max), (0, 7));
        assert_eq!(settings.conn_max_age, None);
        assert_eq!(settings.query_timeout, None);
        assert_eq!(settings.connect_timeout, Duration::from_millis(250));
        assert_eq!(settings.write_timeout, Some(Duration::from_secs(60)));
        assert_eq!(settings.schema_check, SchemaCheck::Compatible);
        let strict = settings_from(&[("MONONOKE_MYSQL_SCHEMA_CHECK", "strict")]).unwrap();
        assert_eq!(strict.schema_check, SchemaCheck::Strict);
        assert!(settings_from(&[("MONONOKE_MYSQL_SCHEMA_CHECK", "maybe")]).is_err());

        assert!(settings_from(&[("MONONOKE_MYSQL_POOL_MAX", "many")]).is_err());
        assert!(settings_from(&[("MONONOKE_MYSQL_POOL_MAX", "0")]).is_err());
        assert!(
            settings_from(&[
                ("MONONOKE_MYSQL_POOL_MIN", "9"),
                ("MONONOKE_MYSQL_POOL_MAX", "3")
            ])
            .is_err()
        );
    }

    #[mononoke::test]
    fn session_settings_follow_the_mode() {
        let settings = settings_from(&[]).unwrap();
        let init = init_statements(&settings, &key(false, false));
        assert_eq!(init[0], "SET NAMES utf8mb4 COLLATE utf8mb4_0900_bin");
        // Strict, and with the quoting rules the query layer writes literals for.
        assert!(init[1].starts_with("SET SESSION sql_mode = 'ONLY_FULL_GROUP_BY,STRICT_TRANS_TABLES,"));
        assert!(!init[1].contains("NO_BACKSLASH_ESCAPES") && !init[1].contains("ANSI_QUOTES"));
        assert!(init[1].contains("SESSION time_zone = '+00:00'"));
        assert!(init[1].contains("SESSION transaction_isolation = 'REPEATABLE-READ'"));
        assert!(init[1].contains("SESSION range_optimizer_max_mem_size = 268435456"));
        assert!(init[1].ends_with("SESSION max_execution_time = 10000"));

        let init = init_statements(&settings, &key(true, true));
        assert!(init[1].contains("SESSION transaction_isolation = 'READ-COMMITTED'"));
        assert!(!init[1].contains("REPEATABLE-READ"));
        assert!(init[1].ends_with("SESSION transaction_read_only = ON"));
    }

    #[mononoke::test]
    fn every_pool_has_its_own_label() {
        let labels = [
            key(false, false).label(),
            key(true, false).label(),
            key(false, true).label(),
            key(true, true).label(),
        ];
        assert_eq!(labels[0], "mononoke@db.example:3306");
        assert_eq!(labels[3], "mononoke@db.example:3306,ro,rc");
        let distinct: std::collections::HashSet<_> = labels.iter().collect();
        assert_eq!(distinct.len(), labels.len());
    }

    #[mononoke::test]
    fn opts_carry_the_connection_details() {
        let settings = settings_from(&[("MONONOKE_MYSQL_POOL_MAX", "1")]).unwrap();
        assert_eq!((settings.pool_min, settings.pool_max), (1, 1));
        let settings = settings_from(&[("MONONOKE_MYSQL_POOL_MAX", "5")]).unwrap();
        let key = key(false, false);
        let opts = build_opts(&settings, &key, "mononoke", "pw", Some(&key.database)).unwrap();
        assert_eq!(opts.ip_or_hostname(), "db.example");
        assert_eq!(opts.tcp_port(), 3306);
        assert_eq!(opts.user(), Some("mononoke"));
        assert_eq!(opts.db_name(), Some("mononoke"));
        assert!(!opts.client_found_rows());
        assert!(!opts.pool_opts().reset_connection());
        assert_eq!(opts.conn_ttl(), Some(MAX_IDLE));
        assert_eq!(opts.pool_opts().constraints().max(), 5);
        assert!(opts.ssl_opts().is_some());
    }

    #[mononoke::test]
    fn rejects_bad_endpoints() {
        let new = |host: &str, port: i16, database: &str| {
            PoolKey::new(
                host.to_string(),
                port,
                database.to_string(),
                String::new(),
                String::new(),
                false,
            )
        };
        assert!(new("db.example", 3306, "mononoke").is_ok());
        assert!(new("db.example", 0, "mononoke").is_err());
        assert!(new("db.example", -1, "mononoke").is_err());
        assert!(new("", 3306, "mononoke").is_err());
        assert!(new("db.example", 3306, "").is_err());
    }
}
