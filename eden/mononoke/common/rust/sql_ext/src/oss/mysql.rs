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
//! | `MONONOKE_MYSQL_POOL_MIN` | idle connections a pool keeps open | 2 |
//! | `MONONOKE_MYSQL_POOL_IDLE_TIMEOUT_MS` | how long further idle connections stay open | 60000 |
//! | `MONONOKE_MYSQL_CONN_MAX_AGE_MS` | connections are replaced at this age; 0 for never | 1800000 |
//! | `MONONOKE_MYSQL_CONNECT_TIMEOUT_MS` | time allowed for the first connection to a database | 10000 |
//! | `MONONOKE_MYSQL_QUERY_TIMEOUT_MS` | server-side limit for a `SELECT`; 0 for none | 10000 |
//!
//! There is one pool per database and mode (read-write or read-only), shared
//! by every store that uses the database.

use std::collections::HashMap;
use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::LazyLock;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::time::Duration;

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

use super::secrets::read_secret;
use crate::Connection;
use crate::SqlConnections;

const TCP_KEEPALIVE: Duration = Duration::from_secs(60);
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
        let pool_min = number("MONONOKE_MYSQL_POOL_MIN", 2)? as usize;
        let pool_max = number("MONONOKE_MYSQL_POOL_MAX", 50)? as usize;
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

    fn describe(&self) -> String {
        format!("MySQL database `{}` at {}:{}", self.database, self.host, self.port)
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
    keys: HashMap<usize, (Arc<ConnectionStats>, PoolKey)>,
}

static REGISTRY: LazyLock<Mutex<Registry>> = LazyLock::new(Default::default);

/// Statements run on every new connection.
fn init_statements(settings: &Settings, key: &PoolKey) -> Vec<String> {
    // Literals compare byte by byte, like the columns do; and datetimes mean
    // the same in every session.
    let mut session = vec!["SESSION time_zone = '+00:00'".to_string()];
    if let Some(timeout) = settings.query_timeout {
        session.push(format!(
            "SESSION max_execution_time = {}",
            timeout.as_millis()
        ));
    }
    if key.read_committed {
        session.push("SESSION transaction_isolation = 'READ-COMMITTED'".to_string());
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
    if let Some(entry) = registry.pools.get(key)
        && entry.user == user
        && entry.password == password
    {
        return Ok((entry.connection.clone(), false));
    }
    let opts = build_opts(settings, key, &user, &password, Some(&key.database))?;
    let stats = Arc::new(ConnectionStats::new(key.database.clone()));
    let connection = OssConnection::new(Pool::new(opts), stats.clone());
    registry
        .keys
        .insert(Arc::as_ptr(&stats) as usize, (stats, key.clone()));
    registry.pools.insert(
        key.clone(),
        PoolEntry {
            connection: connection.clone(),
            user,
            password,
        },
    );
    Ok((connection, true))
}

pub(crate) fn wrap(connection: OssConnection, key: &PoolKey) -> Connection {
    Connection {
        inner: SqlConnection::OssMysql(connection),
        shard_name: key.database.clone(),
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
            .map(|(_, key)| key.clone())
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
        assert_eq!(
            init[1],
            "SET SESSION time_zone = '+00:00', SESSION max_execution_time = 10000"
        );

        let init = init_statements(&settings, &key(true, true));
        assert!(init[1].contains("SESSION transaction_isolation = 'READ-COMMITTED'"));
        assert!(init[1].ends_with("SESSION transaction_read_only = ON"));
    }

    #[mononoke::test]
    fn opts_carry_the_connection_details() {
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
