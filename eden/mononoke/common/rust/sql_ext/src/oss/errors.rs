/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

//! Classification of the errors a stock MySQL server and `mysql_async` return.

use mysql_async::DriverError;
use mysql_async::Error as MysqlError;
use mysql_async::IoError;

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
    /// The connection is gone or could not be made: closed by the server,
    /// broken on the way, or refused because the server is shutting down or
    /// out of connections.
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
        // ER_CON_COUNT_ERROR, ER_SERVER_SHUTDOWN, ER_NORMAL_SHUTDOWN, ER_SHUTDOWN_COMPLETE,
        // ER_FORCING_CLOSE, ER_ABORTING_CONNECTION, ER_CONNECTION_KILLED,
        // ER_SESSION_WAS_KILLED, ER_CLIENT_INTERACTION_TIMEOUT
        1040 | 1053 | 1077 | 1079 | 1080 | 1152 | 1927 | 3169 | 4031 => {
            MysqlErrorKind::ConnectionLost
        }
        _ => MysqlErrorKind::Other,
    }
}

/// Whether a query that failed with `err` should be tried again.
///
/// True when the statement is known not to have taken effect (deadlock,
/// read-only server) and when the connection was lost. In the last case a
/// write may have been applied before the connection broke, so this relies on
/// writes being safe to repeat.
pub fn should_retry(err: &anyhow::Error) -> bool {
    matches!(
        classify(err),
        Some(
            MysqlErrorKind::Deadlock
                | MysqlErrorKind::ReadOnlyServer
                | MysqlErrorKind::ConnectionLost
        )
    )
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
            (1040, ConnectionLost),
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
            Some(MysqlErrorKind::ConnectionLost)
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
    fn retry_policy() {
        assert!(should_retry(&server_error(1213)));
        assert!(should_retry(&server_error(1290)));
        assert!(should_retry(&io_error(io::ErrorKind::UnexpectedEof)));
        // A lock wait timeout leaves the transaction open; the caller decides.
        assert!(!should_retry(&server_error(1205)));
        assert!(is_lock_wait_timeout(&server_error(1205)));
        assert!(!should_retry(&server_error(1062)));
        assert!(!should_retry(&anyhow!("not a MySQL error")));
        assert!(!is_lock_wait_timeout(&anyhow!(
            "Lock wait timeout exceeded"
        )));
    }
}
