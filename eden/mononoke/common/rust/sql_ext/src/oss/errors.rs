/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

//! Classification of the errors a stock MySQL server and `mysql_async` return.

use std::future::Future;
use std::io;
use std::time::Duration;

use mysql_async::DriverError;
use mysql_async::Error as MysqlError;
use mysql_async::IoError;

tokio::task_local! {
    /// Set while a statement that changes data runs outside a transaction.
    static WRITE_STATEMENT: bool;
}

/// Run `fut`, a write outside a transaction, so that it is only retried
/// when that cannot apply it twice.
pub fn as_write<F: Future>(fut: F) -> impl Future<Output = F::Output> {
    WRITE_STATEMENT.scope(true, fut)
}

pub(crate) fn is_write() -> bool {
    WRITE_STATEMENT.try_with(|write| *write).unwrap_or(false)
}

/// Failures of the connector itself, before or instead of a server's answer.
#[derive(Debug, thiserror::Error)]
pub enum ConnectorError {
    #[error(
        "no connection to {database} became free within {waited:?}: all {max} of the pool are in use"
    )]
    PoolExhausted {
        database: String,
        max: usize,
        waited: Duration,
    },
    #[error(
        "no answer from {database} within {limit:?} (connecting included); \
         a statement that changes data may or may not have been applied"
    )]
    Deadline { database: String, limit: Duration },
}

/// What went wrong, as far as retrying is concerned.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum MysqlErrorKind {
    /// InnoDB picked this transaction as the victim of a deadlock and rolled
    /// it back.
    Deadlock,
    /// Gave up waiting for a row lock. Only the statement was rolled back; a
    /// surrounding transaction is still open.
    LockWaitTimeout,
    /// The server refuses writes because it is read-only, as a primary is
    /// after it has been demoted in a failover. The statement did not run.
    ReadOnlyServer,
    /// No connection could be made: refused, or the server is out of
    /// connections. The statement was not sent.
    NotConnected,
    /// The connection broke or the server closed it. A statement that was
    /// running may or may not have been applied.
    ConnectionLost,
    /// Anything else, such as a constraint violation or a syntax error.
    Other,
}

/// Classify `err` if a MySQL error is anywhere in its chain.
pub fn classify(err: &anyhow::Error) -> Option<MysqlErrorKind> {
    err.chain()
        .find_map(|cause| cause.downcast_ref::<MysqlError>())
        .map(classify_mysql_error)
}

fn classify_mysql_error(err: &MysqlError) -> MysqlErrorKind {
    match err {
        MysqlError::Server(server) => classify_server_error(server.code),
        // Only connecting gives this one.
        MysqlError::Io(IoError::Io(io)) if io.kind() == io::ErrorKind::ConnectionRefused => {
            MysqlErrorKind::NotConnected
        }
        // TLS failures are configuration problems, not lost connections.
        MysqlError::Io(IoError::Io(_)) => MysqlErrorKind::ConnectionLost,
        MysqlError::Driver(DriverError::ConnectionClosed) => MysqlErrorKind::ConnectionLost,
        _ => MysqlErrorKind::Other,
    }
}

fn classify_server_error(code: u16) -> MysqlErrorKind {
    match code {
        // ER_LOCK_DEADLOCK
        1213 => MysqlErrorKind::Deadlock,
        // ER_LOCK_WAIT_TIMEOUT
        1205 => MysqlErrorKind::LockWaitTimeout,
        // ER_OPTION_PREVENTS_STATEMENT (--read-only, --super-read-only), ER_READ_ONLY_MODE
        1290 | 1836 => MysqlErrorKind::ReadOnlyServer,
        // ER_CON_COUNT_ERROR: sent instead of a handshake.
        1040 => MysqlErrorKind::NotConnected,
        // ER_SERVER_SHUTDOWN, ER_NORMAL_SHUTDOWN, ER_SHUTDOWN_COMPLETE,
        // ER_FORCING_CLOSE, ER_ABORTING_CONNECTION, ER_CONNECTION_KILLED,
        // ER_SESSION_WAS_KILLED, ER_CLIENT_INTERACTION_TIMEOUT
        1053 | 1077 | 1079 | 1080 | 1152 | 1927 | 3169 | 4031 => MysqlErrorKind::ConnectionLost,
        _ => MysqlErrorKind::Other,
    }
}

/// Whether a statement that failed with `err` should be tried again.
///
/// True when it is known not to have taken effect: a deadlock, a read-only
/// server, no connection. After a lost connection only a read is tried
/// again: a write (see `as_write`) may have been applied before the
/// connection broke, and not every write is safe to repeat.
pub fn should_retry(err: &anyhow::Error) -> bool {
    match classify(err) {
        Some(
            MysqlErrorKind::Deadlock
            | MysqlErrorKind::ReadOnlyServer
            | MysqlErrorKind::NotConnected,
        ) => true,
        Some(MysqlErrorKind::ConnectionLost) => !is_write(),
        _ => false,
    }
}

/// Whether `err` says that the statement lost against a concurrent one: it
/// was the victim of a deadlock, or the row it inserts is there already.
/// Callers expect these where writers race, and try again or go on.
pub fn is_conflict(err: &anyhow::Error) -> bool {
    err.chain()
        .find_map(|cause| cause.downcast_ref::<MysqlError>())
        .is_some_and(|err| match err {
            // ER_LOCK_DEADLOCK, ER_DUP_ENTRY
            MysqlError::Server(server) => matches!(server.code, 1213 | 1062),
            _ => false,
        })
}

/// Whether MySQL gave up waiting for a row lock (errno 1205). Not generally
/// retryable: only retry a transaction that is safe to repeat.
pub fn is_lock_wait_timeout(err: &anyhow::Error) -> bool {
    classify(err) == Some(MysqlErrorKind::LockWaitTimeout)
}

#[cfg(test)]
mod tests {
    use std::io;

    use anyhow::anyhow;
    use mononoke_macros::mononoke;
    use mysql_async::ServerError;

    use super::*;

    fn server_error(code: u16) -> anyhow::Error {
        anyhow::Error::from(MysqlError::Server(ServerError {
            code,
            message: "message".to_string(),
            state: "HY000".to_string(),
        }))
    }

    fn io_error(kind: io::ErrorKind) -> anyhow::Error {
        anyhow::Error::from(MysqlError::Io(IoError::Io(io::Error::from(kind))))
    }

    #[mononoke::test]
    fn classifies_server_errors() {
        use MysqlErrorKind::*;
        for (code, kind) in [
            (1213, Deadlock),
            (1205, LockWaitTimeout),
            (1290, ReadOnlyServer),
            (1836, ReadOnlyServer),
            (1053, ConnectionLost),
            (1927, ConnectionLost),
            (4031, ConnectionLost),
            (1040, NotConnected),
            // Duplicate key, syntax error, read-only transaction, query timeout.
            (1062, Other),
            (1064, Other),
            (1792, Other),
            (3024, Other),
        ] {
            assert_eq!(classify(&server_error(code)), Some(kind), "errno {code}");
        }
    }

    #[mononoke::test]
    fn classifies_client_side_errors() {
        assert_eq!(
            classify(&io_error(io::ErrorKind::BrokenPipe)),
            Some(MysqlErrorKind::ConnectionLost)
        );
        assert_eq!(
            classify(&io_error(io::ErrorKind::ConnectionRefused)),
            Some(MysqlErrorKind::NotConnected)
        );
        assert_eq!(
            classify(&anyhow::Error::from(MysqlError::Driver(
                DriverError::ConnectionClosed
            ))),
            Some(MysqlErrorKind::ConnectionLost)
        );
        assert_eq!(
            classify(&anyhow::Error::from(MysqlError::Driver(
                DriverError::PoolDisconnected
            ))),
            Some(MysqlErrorKind::Other)
        );
        assert_eq!(classify(&anyhow!("Deadlock found")), None);
    }

    #[mononoke::test]
    fn sees_through_context() {
        let err = server_error(1213)
            .context("While executing Foo query")
            .context("while updating bookmarks");
        assert_eq!(classify(&err), Some(MysqlErrorKind::Deadlock));
        assert!(should_retry(&err));
        assert!(!is_lock_wait_timeout(&err));
    }

    #[mononoke::test]
    fn conflicts() {
        assert!(is_conflict(&server_error(1213)));
        assert!(is_conflict(&server_error(1062).context("while adding a log entry")));
        // A lock that was not released in time is not a lost race.
        assert!(!is_conflict(&server_error(1205)));
        assert!(!is_conflict(&io_error(io::ErrorKind::BrokenPipe)));
        assert!(!is_conflict(&anyhow!("Duplicate entry")));
    }

    #[mononoke::test]
    fn retry_policy() {
        assert!(should_retry(&server_error(1213)));
        assert!(should_retry(&server_error(1290)));
        assert!(should_retry(&io_error(io::ErrorKind::UnexpectedEof)));
        assert!(should_retry(&io_error(io::ErrorKind::ConnectionRefused)));
        assert!(should_retry(&server_error(1040)));
        // A lock wait timeout leaves the transaction open; the caller decides.
        assert!(!should_retry(&server_error(1205)));
        assert!(is_lock_wait_timeout(&server_error(1205)));
        assert!(!should_retry(&server_error(1062)));
        assert!(!should_retry(&anyhow!("not a MySQL error")));
        assert!(!is_lock_wait_timeout(&anyhow!(
            "Lock wait timeout exceeded"
        )));
        // The connector's own failures are final.
        let exhausted = anyhow::Error::from(ConnectorError::PoolExhausted {
            database: "db".to_string(),
            max: 1,
            waited: Duration::from_secs(1),
        });
        assert!(!should_retry(&exhausted));
    }

    #[mononoke::fbinit_test]
    async fn a_write_is_not_repeated_after_a_lost_connection(_fb: fbinit::FacebookInit) {
        let lost = [
            io_error(io::ErrorKind::UnexpectedEof),
            io_error(io::ErrorKind::BrokenPipe),
            anyhow::Error::from(MysqlError::Driver(DriverError::ConnectionClosed)),
            server_error(1053),
            server_error(4031),
        ];
        let not_applied = [
            server_error(1213),
            server_error(1290),
            server_error(1040),
            io_error(io::ErrorKind::ConnectionRefused),
        ];
        for err in &lost {
            assert!(should_retry(err), "read: {err:#}");
            assert!(!as_write(async { should_retry(err) }).await, "write: {err:#}");
        }
        for err in &not_applied {
            assert!(should_retry(err), "read: {err:#}");
            assert!(as_write(async { should_retry(err) }).await, "write: {err:#}");
        }
        // The mark does not outlive the write.
        assert!(!is_write());
    }
}
