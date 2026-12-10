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
use std::time::Duration;
use std::time::Instant;

use anyhow::Error;
use anyhow::Result;
use anyhow::anyhow;
use mononoke_macros::mononoke;
use tokio::sync::Semaphore;

use crate::client::ClientError;
use crate::client::ObjectClient;
use crate::location::ObjectStoreOptions;

const RETRY_BASE_DELAY: Duration = Duration::from_millis(100);
const RETRY_MAX_DELAY: Duration = Duration::from_secs(10);

/// Told about time lost to waiting, for per-request accounting.
pub(crate) trait Observer: Clone + Send + 'static {
    /// A request waited this long for a concurrency permit.
    fn waited_for_permit(&self, wait: Duration);
    /// A failed attempt will be retried after `delay`.
    fn retrying(&self, delay: Duration);
}

#[derive(Clone)]
pub(crate) struct Requester {
    client: ObjectClient,
    semaphore: Option<Arc<Semaphore>>,
    request_timeout: Duration,
    max_retries: u32,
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

impl Requester {
    pub fn new(client: ObjectClient, options: &ObjectStoreOptions) -> Self {
        Self {
            client,
            semaphore: options
                .num_concurrent_operations
                .map(|permits| Arc::new(Semaphore::new(permits.max(1)))),
            request_timeout: options.request_timeout(),
            max_retries: options.max_retries(),
        }
    }

    /// Run `request` until it succeeds, fails in a way that will not go away,
    /// or has been retried `max_retries` times. `what` and `key` only label
    /// the error.
    pub async fn run<T, F, Fut>(
        &self,
        observer: &impl Observer,
        what: &str,
        key: &str,
        request: F,
    ) -> Result<T>
    where
        T: Send + 'static,
        F: Fn(ObjectClient) -> Fut,
        Fut: Future<Output = Result<T, ClientError>> + Send + 'static,
    {
        let mut retries = 0;
        loop {
            let attempt = self.attempt(observer.clone(), request(self.client.clone()));
            let failure = match attempt.await {
                Ok(value) => return Ok(value),
                Err(failure) => failure,
            };
            if !failure.retryable || retries >= self.max_retries {
                return Err(failure.error.context(format!(
                    "{what} of {key} failed after {} attempt(s)",
                    retries + 1
                )));
            }
            let delay = retry_delay(retries);
            observer.retrying(delay);
            tokio::time::sleep(delay).await;
            retries += 1;
        }
    }

    /// One attempt, in a task of its own: a permit is then never held by a
    /// future that its caller has stopped polling.
    async fn attempt<T, Fut>(&self, observer: impl Observer, request: Fut) -> Result<T, ClientError>
    where
        T: Send + 'static,
        Fut: Future<Output = Result<T, ClientError>> + Send + 'static,
    {
        let semaphore = self.semaphore.clone();
        let request_timeout = self.request_timeout;
        let task = async move {
            let _permit = match semaphore {
                Some(semaphore) => {
                    let start = Instant::now();
                    let permit = semaphore
                        .acquire_owned()
                        .await
                        .map_err(|closed| ClientError {
                            retryable: false,
                            error: Error::from(closed),
                        })?;
                    observer.waited_for_permit(start.elapsed());
                    Some(permit)
                }
                None => None,
            };
            match tokio::time::timeout(request_timeout, request).await {
                Ok(result) => result,
                Err(_) => Err(ClientError {
                    retryable: true,
                    error: anyhow!("no response within {request_timeout:?}"),
                }),
            }
        };
        match mononoke::spawn_task(task).await {
            Ok(result) => result,
            Err(join_error) => Err(ClientError {
                retryable: false,
                error: Error::from(join_error),
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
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

    fn requester(options: ObjectStoreOptions) -> Requester {
        let client = ObjectClient::new(&Location::parse("memory://").unwrap(), &options).unwrap();
        Requester::new(client, &options)
    }

    fn failure(retryable: bool) -> ClientError {
        ClientError {
            retryable,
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
            .run(&recorder, "get", "key", |_client| {
                let calls = calls.clone();
                async move {
                    if calls.fetch_add(1, Ordering::SeqCst) < 2 {
                        Err(failure(true))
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
            .run(&recorder, "put", "some.key", |_client| {
                let calls = calls.clone();
                async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    Err(failure(true))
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
            .run(&recorder, "get", "key", |_client| {
                let calls = calls.clone();
                async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    Err(failure(false))
                }
            })
            .await;
        assert!(result.is_err());
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(recorder.retries.lock().unwrap().is_empty());
    }

    #[mononoke::test]
    async fn a_silent_store_times_out_and_is_retried() {
        tokio::time::pause();
        let requester = requester(ObjectStoreOptions {
            request_timeout: Some(Duration::from_secs(5)),
            max_retries: Some(1),
            ..Default::default()
        });
        let recorder = Recorder::default();
        let calls = Arc::new(AtomicUsize::new(0));
        let result: Result<()> = requester
            .run(&recorder, "get", "key", |_client| {
                let calls = calls.clone();
                async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    futures::future::pending().await
                }
            })
            .await;
        let message = format!("{:#}", result.unwrap_err());
        assert!(message.contains("no response within 5s"), "{message}");
        assert_eq!(calls.load(Ordering::SeqCst), 2);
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
            requester.run(&recorder, "get", "key", |_client| {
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
