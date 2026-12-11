/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

//! Runs requests against the store: concurrency limit, per-attempt timeout
//! and retries with backoff.

use std::future::Future;
use std::hash::BuildHasher;
use std::hash::RandomState;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;
use std::time::Instant;

use anyhow::Error;
use anyhow::Result;
use anyhow::anyhow;
use mononoke_macros::mononoke;
use stats::prelude::*;
use tokio::sync::Semaphore;
use tokio::task::JoinHandle;
use tracing::warn;

use crate::client::ClientError;
use crate::client::FailureKind;
use crate::client::ObjectClient;
use crate::location::ObjectStoreOptions;

const RETRY_BASE_DELAY: Duration = Duration::from_millis(100);
const RETRY_MAX_DELAY: Duration = Duration::from_secs(10);
/// Failed requests are logged no more often than this, so that a store
/// that is down does not fill the log.
const FAILURE_LOG_INTERVAL: Duration = Duration::from_secs(1);

define_stats_struct! {
    RequestStats("mononoke.objectstore.{}", store: String),
    // One attempt at a request, from the moment it had a slot to its answer.
    get_ms: quantile_stat(Average, Count; P 50, P 99; Duration::from_mins(1)),
    put_ms: quantile_stat(Average, Count; P 50, P 99; Duration::from_mins(1)),
    is_present_ms: quantile_stat(Average, Count; P 50, P 99; Duration::from_mins(1)),
    unlink_ms: quantile_stat(Average, Count; P 50, P 99; Duration::from_mins(1)),
    enumerate_ms: quantile_stat(Average, Count; P 50, P 99; Duration::from_mins(1)),
    // What an attempt waited for one of the slots.
    slot_wait_ms: quantile_stat(Average, Count; P 50, P 99; Duration::from_mins(1)),
    // Failed attempts that were sent again, and attempts that got no answer in time.
    retries: timeseries(Rate, Sum),
    timeouts: timeseries(Rate, Sum),
}

impl RequestStats {
    fn answered(&self, what: &str, took: Duration) {
        let stat = match what {
            "get" => &self.get_ms,
            "put" => &self.put_ms,
            "is_present" => &self.is_present_ms,
            "unlink" => &self.unlink_ms,
            "enumerate" => &self.enumerate_ms,
            _ => return,
        };
        stat.add_value(millis(took));
    }
}

fn millis(duration: Duration) -> i64 {
    i64::try_from(duration.as_millis()).unwrap_or(i64::MAX)
}

/// Told about time lost to waiting, for per-request accounting.
pub(crate) trait Observer: Clone + Send + 'static {
    /// A request waited this long for a concurrency permit.
    fn waited_for_permit(&self, wait: Duration);
    /// A failed attempt will be retried after `delay`.
    fn retrying(&self, delay: Duration);
}

/// How one kind of request is attempted.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Policy {
    /// Longest one attempt may take once it has a permit. `None` for a
    /// request that watches its own progress.
    pub timeout: Option<Duration>,
    /// Whether an attempt that got no answer in time may be sent again. The
    /// store can still act on such an attempt later, so this is false for
    /// requests that must not be applied after a newer one.
    pub retry_timeouts: bool,
}

#[derive(Clone)]
pub(crate) struct Requester {
    client: ObjectClient,
    semaphore: Arc<Semaphore>,
    permits: usize,
    queue_timeout: Duration,
    request_timeout: Duration,
    max_retries: u32,
    failure_log: Arc<Mutex<FailureLog>>,
    stats: Arc<RequestStats>,
}

/// Which failed requests get a line in the log.
#[derive(Default)]
struct FailureLog {
    logged_at: Option<Instant>,
    /// Failures since then that got no line.
    passed_over: u64,
}

impl FailureLog {
    /// Whether to log a failure now. If so, returns how many went unlogged
    /// since the last line.
    fn turn(&mut self) -> Option<u64> {
        if self
            .logged_at
            .is_some_and(|at| at.elapsed() < FAILURE_LOG_INTERVAL)
        {
            self.passed_over += 1;
            return None;
        }
        self.logged_at = Some(Instant::now());
        Some(std::mem::take(&mut self.passed_over))
    }
}

/// Delay before retry number `retries` (zero-based): 100 ms growing fourfold
/// up to 10 s, with the upper half randomised so that requests that failed
/// together do not all come back together.
fn retry_delay(retries: u32) -> Duration {
    let ceiling = RETRY_BASE_DELAY
        .saturating_mul(4u32.saturating_pow(retries))
        .min(RETRY_MAX_DELAY);
    let random = RandomState::new().hash_one(retries) % 1000;
    ceiling / 2 + ceiling.mul_f64(random as f64 / 2000.0)
}

/// Stops the task when dropped: a caller that goes away takes its request,
/// and the permit the request holds, with it.
struct AbortOnDrop<T>(JoinHandle<T>);

impl<T> Drop for AbortOnDrop<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

impl Requester {
    /// `name` labels the store in the stats.
    pub fn new(client: ObjectClient, options: &ObjectStoreOptions, name: &str) -> Self {
        let permits = options.num_concurrent_operations();
        Self {
            client,
            semaphore: Arc::new(Semaphore::new(permits)),
            permits,
            queue_timeout: options.queue_timeout(),
            request_timeout: options.request_timeout(),
            max_retries: options.max_retries(),
            failure_log: Arc::default(),
            stats: Arc::new(RequestStats::new(name.to_string())),
        }
    }

    /// The configured time for one attempt, before any allowance for size.
    pub fn request_timeout(&self) -> Duration {
        self.request_timeout
    }

    /// Run `request` until it succeeds, fails in a way that will not go away,
    /// or has been retried `max_retries` times. `what` names the kind of
    /// request in the stats and, with `key`, in the error.
    pub async fn run<T, F, Fut>(
        &self,
        observer: &impl Observer,
        what: &'static str,
        key: &str,
        policy: Policy,
        request: F,
    ) -> Result<T>
    where
        T: Send + 'static,
        F: Fn(ObjectClient) -> Fut,
        Fut: Future<Output = Result<T, ClientError>> + Send + 'static,
    {
        let mut retries = 0;
        loop {
            let attempt =
                self.attempt(observer.clone(), what, policy, request(self.client.clone()));
            let failure = match attempt.await {
                Ok(value) => return Ok(value),
                Err(failure) => failure,
            };
            let retryable = match failure.kind {
                FailureKind::Permanent => false,
                FailureKind::Transient => true,
                FailureKind::TimedOut => {
                    self.stats.timeouts.add_value(1);
                    policy.retry_timeouts
                }
            };
            if !retryable || retries >= self.max_retries {
                let error = failure.error.context(format!(
                    "{what} of {key} failed after {} attempt(s)",
                    retries + 1
                ));
                // A caller may hand the error to its client and keep no
                // trace of it on this side.
                let turn = self.failure_log.lock().expect("lock poisoned").turn();
                match turn {
                    Some(0) => warn!("object store request failed: {error:#}"),
                    Some(others) => warn!(
                        "object store request failed, as did {others} more that were not logged: {error:#}"
                    ),
                    None => {}
                }
                return Err(error);
            }
            let delay = retry_delay(retries);
            self.stats.retries.add_value(1);
            observer.retrying(delay);
            tokio::time::sleep(delay).await;
            retries += 1;
        }
    }

    /// One attempt, in a task of its own: a permit is then never held by a
    /// future that its caller has stopped polling.
    async fn attempt<T, Fut>(
        &self,
        observer: impl Observer,
        what: &'static str,
        policy: Policy,
        request: Fut,
    ) -> Result<T, ClientError>
    where
        T: Send + 'static,
        Fut: Future<Output = Result<T, ClientError>> + Send + 'static,
    {
        let semaphore = self.semaphore.clone();
        let stats = self.stats.clone();
        let (permits, queue_timeout) = (self.permits, self.queue_timeout);
        let task = async move {
            let start = Instant::now();
            let _permit = match tokio::time::timeout(queue_timeout, semaphore.acquire_owned()).await
            {
                Ok(Ok(permit)) => permit,
                Ok(Err(closed)) => {
                    return Err(ClientError {
                        kind: FailureKind::Permanent,
                        error: Error::from(closed),
                    });
                }
                // The store is not keeping up; sending more would not help.
                Err(_) => {
                    return Err(ClientError {
                        kind: FailureKind::Permanent,
                        error: anyhow!(
                            "none of the {permits} request slots became free within {queue_timeout:?}"
                        ),
                    });
                }
            };
            let waited = start.elapsed();
            observer.waited_for_permit(waited);
            stats.slot_wait_ms.add_value(millis(waited));
            let sent = Instant::now();
            let result = match policy.timeout {
                None => request.await,
                Some(limit) => match tokio::time::timeout(limit, request).await {
                    Ok(result) => result,
                    Err(_) => Err(ClientError {
                        kind: FailureKind::TimedOut,
                        error: anyhow!("no response within {limit:?}"),
                    }),
                },
            };
            stats.answered(what, sent.elapsed());
            result
        };
        let mut task = AbortOnDrop(mononoke::spawn_task(task));
        match (&mut task.0).await {
            Ok(result) => result,
            Err(join_error) => Err(ClientError {
                kind: FailureKind::Permanent,
                error: Error::from(join_error),
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::sync::atomic::AtomicBool;
    use std::sync::atomic::AtomicUsize;
    use std::sync::atomic::Ordering;

    use mononoke_macros::mononoke;

    use super::*;
    use crate::location::Location;

    #[derive(Clone, Default)]
    struct Recorder {
        retries: Arc<Mutex<Vec<Duration>>>,
        waits: Arc<AtomicUsize>,
    }

    impl Observer for Recorder {
        fn waited_for_permit(&self, _wait: Duration) {
            self.waits.fetch_add(1, Ordering::SeqCst);
        }

        fn retrying(&self, delay: Duration) {
            self.retries.lock().unwrap().push(delay);
        }
    }

    const READ: Policy = Policy {
        timeout: Some(Duration::from_secs(5)),
        retry_timeouts: true,
    };

    const OVERWRITE: Policy = Policy {
        timeout: Some(Duration::from_secs(5)),
        retry_timeouts: false,
    };

    fn requester(options: ObjectStoreOptions) -> Requester {
        let client = ObjectClient::new(&Location::parse("memory://").unwrap(), &options).unwrap();
        Requester::new(client, &options, "memory")
    }

    fn failure(kind: FailureKind) -> ClientError {
        ClientError {
            kind,
            error: anyhow!("scripted failure"),
        }
    }

    #[mononoke::test]
    async fn retries_until_success() -> Result<()> {
        tokio::time::pause();
        let requester = requester(ObjectStoreOptions::default());
        let recorder = Recorder::default();
        let calls = Arc::new(AtomicUsize::new(0));
        let value = requester
            .run(&recorder, "get", "key", READ, |_client| {
                let calls = calls.clone();
                async move {
                    if calls.fetch_add(1, Ordering::SeqCst) < 2 {
                        Err(failure(FailureKind::Transient))
                    } else {
                        Ok(7)
                    }
                }
            })
            .await?;
        assert_eq!(value, 7);
        assert_eq!(calls.load(Ordering::SeqCst), 3);
        let delays = recorder.retries.lock().unwrap().clone();
        assert_eq!(delays.len(), 2);
        assert!(delays[0] >= Duration::from_millis(50) && delays[0] <= Duration::from_millis(100));
        assert!(delays[1] >= Duration::from_millis(200) && delays[1] <= Duration::from_millis(400));
        Ok(())
    }

    #[mononoke::test]
    async fn gives_up_after_max_retries() {
        tokio::time::pause();
        let requester = requester(ObjectStoreOptions {
            max_retries: Some(2),
            ..Default::default()
        });
        let recorder = Recorder::default();
        let calls = Arc::new(AtomicUsize::new(0));
        let result: Result<()> = requester
            .run(&recorder, "put", "some.key", READ, |_client| {
                let calls = calls.clone();
                async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    Err(failure(FailureKind::Transient))
                }
            })
            .await;
        let message = format!("{:#}", result.unwrap_err());
        assert!(
            message.contains("put of some.key failed after 3 attempt(s)"),
            "{message}"
        );
        assert!(message.contains("scripted failure"), "{message}");
        assert_eq!(calls.load(Ordering::SeqCst), 3);
        assert_eq!(recorder.retries.lock().unwrap().len(), 2);
    }

    #[mononoke::test]
    async fn permanent_failures_are_not_retried() {
        let requester = requester(ObjectStoreOptions::default());
        let recorder = Recorder::default();
        let calls = Arc::new(AtomicUsize::new(0));
        let result: Result<()> = requester
            .run(&recorder, "get", "key", READ, |_client| {
                let calls = calls.clone();
                async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    Err(failure(FailureKind::Permanent))
                }
            })
            .await;
        assert!(result.is_err());
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(recorder.retries.lock().unwrap().is_empty());
    }

    /// How many times a request that never answers is sent under `policy`.
    async fn attempts_of_a_silent_request(policy: Policy) -> (usize, String) {
        tokio::time::pause();
        let requester = requester(ObjectStoreOptions {
            max_retries: Some(1),
            ..Default::default()
        });
        let calls = Arc::new(AtomicUsize::new(0));
        let result: Result<()> = requester
            .run(&Recorder::default(), "request", "key", policy, |_client| {
                let calls = calls.clone();
                async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    futures::future::pending().await
                }
            })
            .await;
        (
            calls.load(Ordering::SeqCst),
            format!("{:#}", result.unwrap_err()),
        )
    }

    #[mononoke::test]
    async fn a_silent_store_times_out_and_is_retried() {
        let (calls, message) = attempts_of_a_silent_request(READ).await;
        assert_eq!(calls, 2);
        assert!(message.contains("no response within 5s"), "{message}");
    }

    #[mononoke::test]
    async fn a_timed_out_overwrite_is_not_sent_again() {
        let (calls, message) = attempts_of_a_silent_request(OVERWRITE).await;
        assert_eq!(calls, 1);
        assert!(
            message.contains("failed after 1 attempt(s)") && message.contains("no response"),
            "{message}"
        );
    }

    #[mononoke::test]
    async fn an_overwrite_is_retried_after_a_transient_failure() -> Result<()> {
        tokio::time::pause();
        let requester = requester(ObjectStoreOptions::default());
        let calls = Arc::new(AtomicUsize::new(0));
        requester
            .run(&Recorder::default(), "put", "key", OVERWRITE, |_client| {
                let calls = calls.clone();
                async move {
                    if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                        Err(failure(FailureKind::Transient))
                    } else {
                        Ok(())
                    }
                }
            })
            .await?;
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        Ok(())
    }

    #[mononoke::test]
    async fn a_request_without_a_time_limit_is_left_to_run() -> Result<()> {
        tokio::time::pause();
        let requester = requester(ObjectStoreOptions::default());
        let unlimited = Policy {
            timeout: None,
            retry_timeouts: true,
        };
        let value = requester
            .run(
                &Recorder::default(),
                "get",
                "key",
                unlimited,
                |_client| async move {
                    tokio::time::sleep(Duration::from_secs(3600)).await;
                    Ok(1)
                },
            )
            .await?;
        assert_eq!(value, 1);
        Ok(())
    }

    #[mononoke::test]
    async fn concurrency_is_limited() -> Result<()> {
        let requester = requester(ObjectStoreOptions {
            num_concurrent_operations: Some(3),
            ..Default::default()
        });
        let recorder = Recorder::default();
        let running = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let requests = (0..20).map(|_| {
            requester.run(&recorder, "get", "key", READ, |_client| {
                let running = running.clone();
                let peak = peak.clone();
                async move {
                    let now = running.fetch_add(1, Ordering::SeqCst) + 1;
                    peak.fetch_max(now, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(5)).await;
                    running.fetch_sub(1, Ordering::SeqCst);
                    Ok(())
                }
            })
        });
        futures::future::try_join_all(requests).await?;
        assert_eq!(peak.load(Ordering::SeqCst), 3);
        assert_eq!(recorder.waits.load(Ordering::SeqCst), 20);
        Ok(())
    }

    #[mononoke::test]
    async fn concurrency_is_limited_by_default() {
        let requester = requester(ObjectStoreOptions::default());
        assert_eq!(
            requester.semaphore.available_permits(),
            ObjectStoreOptions::DEFAULT_CONCURRENT_OPERATIONS
        );
    }

    /// Sets a flag when the request it belongs to is dropped unfinished.
    struct DroppedFlag(Arc<AtomicBool>);

    impl Drop for DroppedFlag {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    #[mononoke::test]
    async fn a_request_dropped_by_its_caller_is_stopped_and_frees_its_slot() -> Result<()> {
        let requester = requester(ObjectStoreOptions {
            num_concurrent_operations: Some(1),
            request_timeout: Some(Duration::from_secs(3600)),
            ..Default::default()
        });
        let recorder = Recorder::default();
        let started = Arc::new(AtomicBool::new(false));
        let dropped = Arc::new(AtomicBool::new(false));
        let slow = Policy {
            timeout: Some(Duration::from_secs(3600)),
            retry_timeouts: true,
        };

        let stuck = requester.run(&recorder, "put", "stuck", slow, |_client| {
            let started = started.clone();
            let flag = DroppedFlag(dropped.clone());
            async move {
                started.store(true, Ordering::SeqCst);
                futures::future::pending::<()>().await;
                drop(flag);
                Ok(())
            }
        });
        // The caller gives up after the request has taken the only slot.
        let gave_up = tokio::time::timeout(Duration::from_millis(100), stuck).await;
        assert!(gave_up.is_err());
        assert!(started.load(Ordering::SeqCst));

        let begin = Instant::now();
        requester
            .run(&recorder, "get", "next", READ, |_client| async { Ok(()) })
            .await?;
        assert!(
            begin.elapsed() < Duration::from_secs(2),
            "the next request waited {:?} for the abandoned one",
            begin.elapsed()
        );
        assert!(dropped.load(Ordering::SeqCst), "the request kept running");
        Ok(())
    }

    #[mononoke::test]
    async fn the_wait_for_a_slot_is_bounded() -> Result<()> {
        tokio::time::pause();
        let requester = requester(ObjectStoreOptions {
            num_concurrent_operations: Some(1),
            queue_timeout: Some(Duration::from_secs(30)),
            ..Default::default()
        });
        let recorder = Recorder::default();
        let unlimited = Policy {
            timeout: None,
            retry_timeouts: true,
        };
        let holder = {
            let requester = requester.clone();
            let recorder = recorder.clone();
            mononoke::spawn_task(async move {
                requester
                    .run(&recorder, "get", "holder", unlimited, |_client| async {
                        tokio::time::sleep(Duration::from_secs(120)).await;
                        Ok(())
                    })
                    .await
            })
        };
        while requester.semaphore.available_permits() > 0 {
            tokio::task::yield_now().await;
        }

        let calls = Arc::new(AtomicUsize::new(0));
        let waiting: Result<()> = requester
            .run(&recorder, "get", "waiting", READ, |_client| {
                let calls = calls.clone();
                async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                }
            })
            .await;
        let message = format!("{:#}", waiting.unwrap_err());
        assert!(
            message.contains("none of the 1 request slots became free within 30s"),
            "{message}"
        );
        // It never ran and was not retried.
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        assert!(recorder.retries.lock().unwrap().is_empty());

        holder.await??;
        Ok(())
    }

    #[mononoke::test]
    fn failures_are_logged_once_in_a_while() {
        let mut log = FailureLog::default();
        assert_eq!(log.turn(), Some(0));
        assert_eq!(log.turn(), None);
        assert_eq!(log.turn(), None);
        // After the interval the next failure is logged, with the count of
        // those that were not.
        log.logged_at = log.logged_at.unwrap().checked_sub(FAILURE_LOG_INTERVAL);
        assert_eq!(log.turn(), Some(2));
        assert_eq!(log.turn(), None);
    }

    #[mononoke::test]
    fn delays_grow_and_are_capped() {
        for (retries, ceiling) in [
            (0, 100),
            (1, 400),
            (2, 1600),
            (3, 6400),
            (4, 10000),
            (30, 10000),
        ] {
            let delay = retry_delay(retries).as_millis();
            assert!(
                delay >= ceiling / 2 && delay <= ceiling,
                "retry {retries}: {delay} ms"
            );
        }
    }
}
