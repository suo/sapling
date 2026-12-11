/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

//! When a statement that failed on a stock MySQL server is tried again.

use std::future::Future;
use std::hash::BuildHasher;
use std::hash::RandomState;
use std::time::Duration;

use anyhow::Result;

use super::errors::MysqlErrorKind;
use super::errors::classify;
use super::errors::should_retry;

/// Attempts at one statement, the first included.
const MAX_ATTEMPTS: usize = 3;

enum Pause {
    Short(Duration),
    Long(Duration),
}

/// How long to wait after `err` before another attempt.
///
/// The victim of a deadlock was rolled back and the other transaction is
/// about to finish; a connection that broke is replaced by another. Neither
/// gains from a long wait, and the request that waits is a client's. A
/// server that is down, read-only or out of connections may be back later.
fn pause_after(err: &anyhow::Error) -> Pause {
    let random = |ceiling: Duration| {
        let roll = RandomState::new().hash_one(0u8) % 1000;
        ceiling.mul_f64(roll as f64 / 1000.0)
    };
    match classify(err) {
        Some(MysqlErrorKind::Deadlock) => {
            Pause::Short(Duration::from_millis(2) + random(Duration::from_millis(20)))
        }
        Some(MysqlErrorKind::ConnectionLost) => {
            Pause::Short(Duration::from_millis(20) + random(Duration::from_millis(80)))
        }
        _ => Pause::Long(Duration::from_secs(10) + random(Duration::from_secs(5))),
    }
}

/// Run `statement` until it succeeds, fails in a way another attempt would
/// not help (see `should_retry`), or has been attempted three times. Only
/// one of the waits in between is a long one. `failed` is told of every
/// failed attempt, and whether another follows. Returns the result and the
/// number of the attempt that gave it, counted from 1.
pub async fn retry<T, Fut>(
    statement: impl Fn(usize) -> Fut,
    mut failed: impl FnMut(usize, &anyhow::Error, bool),
) -> Result<(T, usize)>
where
    Fut: Future<Output = Result<T>>,
{
    let mut waited_long = false;
    let mut attempt = 1;
    loop {
        let err = match statement(attempt).await {
            Ok(value) => return Ok((value, attempt)),
            Err(err) => err,
        };
        let pause = pause_after(&err);
        let again = attempt < MAX_ATTEMPTS
            && should_retry(&err)
            && !(waited_long && matches!(pause, Pause::Long(_)));
        failed(attempt, &err, again);
        if !again {
            return Err(err);
        }
        let pause = match pause {
            Pause::Short(pause) => pause,
            Pause::Long(pause) => {
                waited_long = true;
                pause
            }
        };
        tokio::time::sleep(pause).await;
        attempt += 1;
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::io;

    use anyhow::anyhow;
    use fbinit::FacebookInit;
    use mononoke_macros::mononoke;
    use mysql_async::Error as MysqlError;
    use mysql_async::IoError;
    use mysql_async::ServerError;
    use tokio::time::Instant;

    use super::super::errors::as_write;
    use super::*;

    const DEADLOCK: u16 = 1213;
    const DUPLICATE_KEY: u16 = 1062;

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

    /// A statement that fails with each of `errors` in turn and then
    /// succeeds. Returns the outcome, what `failed` was told, and the time
    /// taken on the test's paused clock, which only moves for the waits.
    async fn run(
        errors: Vec<anyhow::Error>,
    ) -> (Result<usize>, Vec<(usize, bool)>, Duration) {
        let errors = RefCell::new(errors.into_iter());
        let told = RefCell::new(Vec::new());
        let start = Instant::now();
        let outcome = retry(
            |_attempt| {
                let next = errors.borrow_mut().next();
                async move { next.map_or(Ok(()), Err) }
            },
            |attempt, _err, again| told.borrow_mut().push((attempt, again)),
        )
        .await
        .map(|((), attempt)| attempt);
        (outcome, told.into_inner(), start.elapsed())
    }

    #[mononoke::fbinit_test]
    async fn a_deadlock_victim_is_tried_again_at_once(_fb: FacebookInit) {
        tokio::time::pause();
        let (outcome, told, took) = run(vec![server_error(DEADLOCK)]).await;
        assert_eq!(outcome.unwrap(), 2);
        assert_eq!(told, vec![(1, true)]);
        assert!(took < Duration::from_millis(50), "{took:?}");
    }

    #[mononoke::fbinit_test]
    async fn a_read_on_a_broken_connection_is_tried_again_at_once(_fb: FacebookInit) {
        tokio::time::pause();
        let (outcome, _, took) = run(vec![io_error(io::ErrorKind::BrokenPipe)]).await;
        assert_eq!(outcome.unwrap(), 2);
        assert!(took < Duration::from_millis(200), "{took:?}");

        // A write may have been applied: it is not sent again.
        let (outcome, told, _) = as_write(run(vec![io_error(io::ErrorKind::BrokenPipe)])).await;
        assert!(outcome.is_err());
        assert_eq!(told, vec![(1, false)]);
    }

    #[mononoke::fbinit_test]
    async fn a_server_that_is_away_is_waited_for_once(_fb: FacebookInit) {
        tokio::time::pause();
        let refused = || io_error(io::ErrorKind::ConnectionRefused);
        let (outcome, _, took) = run(vec![refused()]).await;
        assert_eq!(outcome.unwrap(), 2);
        assert!(
            (Duration::from_secs(10)..Duration::from_secs(16)).contains(&took),
            "{took:?}"
        );

        // Not a second time.
        let (outcome, told, took) = run(vec![refused(), refused(), refused()]).await;
        assert!(outcome.is_err());
        assert_eq!(told, vec![(1, true), (2, false)]);
        assert!(took < Duration::from_secs(16), "{took:?}");

        // A quick attempt before does not use the wait up.
        let (outcome, told, took) =
            run(vec![io_error(io::ErrorKind::UnexpectedEof), refused()]).await;
        assert_eq!(outcome.unwrap(), 3);
        assert_eq!(told, vec![(1, true), (2, true)]);
        assert!(took >= Duration::from_secs(10), "{took:?}");
    }

    #[mononoke::fbinit_test]
    async fn gives_up_after_three_attempts(_fb: FacebookInit) {
        tokio::time::pause();
        let deadlocks = (0..5).map(|_| server_error(DEADLOCK)).collect();
        let (outcome, told, took) = run(deadlocks).await;
        assert!(outcome.is_err());
        assert_eq!(told, vec![(1, true), (2, true), (3, false)]);
        assert!(took < Duration::from_millis(100), "{took:?}");
    }

    #[mononoke::fbinit_test]
    async fn other_errors_are_final(_fb: FacebookInit) {
        tokio::time::pause();
        for err in [server_error(DUPLICATE_KEY), anyhow!("not a MySQL error")] {
            let (outcome, told, took) = run(vec![err]).await;
            assert!(outcome.is_err());
            assert_eq!(told, vec![(1, false)]);
            assert_eq!(took, Duration::ZERO);
        }
    }
}
