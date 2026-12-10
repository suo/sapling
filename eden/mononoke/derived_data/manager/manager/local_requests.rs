/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

//! Coalescing of local derivation requests.
//!
//! Open source builds have no derivation service, so nothing else stops
//! concurrent requests for the changesets of one stack from each deriving
//! the whole stack.
//!
//! Requests of one type that arrive while a derivation of that type runs
//! wait for it, and are then derived together as one batch. A batch is a
//! shared future that every waiting request polls, so it makes progress as
//! long as any of them is polled, and dropping a request does not stop work
//! that others wait for. (It is not a task of its own: a task would run
//! outside the scope of the caller, which tests rely on to override knobs.)
//!
//! Waiting is an optimisation, never needed for correctness. A request that
//! has waited for `REQUEST_PATIENCE` moves to a second lane, where the
//! requests that gave up are again derived together, and after that derives
//! its own changesets alone. So does a request whose batch failed, since
//! the failure may belong to another request.

use std::collections::HashMap;
use std::collections::HashSet;
use std::collections::VecDeque;
use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;

use context::CoreContext;
use futures::future::BoxFuture;
use futures::future::FutureExt;
use futures::future::Shared;
use futures::stream;
use futures::stream::StreamExt;
use futures::stream::TryStreamExt;
use mononoke_types::ChangesetId;
use mononoke_types::DerivableType;
use tokio::sync::oneshot;
use tokio::time::Instant;

use super::DerivedDataManager;
use crate::context::DerivationContext;
use crate::derivable::BonsaiDerivable;
use crate::error::DerivationError;

/// How long a request waits in one lane for other requests' derivations,
/// and how long a batch may run before new requests stop waiting for it.
const REQUEST_PATIENCE: Duration = Duration::from_secs(60);
const LANES: usize = 2;
/// A batch stops taking requests over once it has this many heads.
const MAX_BATCH_HEADS: usize = 1000;
/// Heads looked up per query, and queries in flight.
const LOOKUP_CHUNK: usize = 1000;
const LOOKUP_CONCURRENCY: usize = 10;

/// The requests of one manager. Managers that read or write different
/// storage must not share one: a request would be told its changesets are
/// derived when they were derived somewhere else.
#[derive(Default)]
pub(crate) struct LocalDerivationRequests {
    types: Mutex<HashMap<DerivableType, Arc<TypeRequests>>>,
}

#[derive(Default)]
struct TypeRequests {
    lanes: [Lane; LANES],
}

#[derive(Default)]
struct Lane {
    state: Mutex<LaneState>,
}

#[derive(Default)]
struct LaneState {
    waiting: VecDeque<Request>,
    /// The batch that new requests wait for before theirs.
    current: Option<Batch>,
    last_id: u64,
}

struct Request {
    id: u64,
    ctx: CoreContext,
    heads: Vec<ChangesetId>,
    batch_size: u64,
    outcome: oneshot::Sender<Outcome>,
}

#[derive(Clone)]
struct Batch {
    id: u64,
    started: Instant,
    done: Shared<BoxFuture<'static, ()>>,
}

enum Outcome {
    /// The heads are derived. The count of a batch goes to its first request.
    Derived(u64),
    /// The batch failed. A request that was alone in it gets the error.
    Failed(Option<DerivationError>),
}

impl LocalDerivationRequests {
    fn of_type(&self, derivable_type: DerivableType) -> Arc<TypeRequests> {
        self.types
            .lock()
            .expect("poisoned lock")
            .entry(derivable_type)
            .or_default()
            .clone()
    }
}

impl LaneState {
    fn next_id(&mut self) -> u64 {
        self.last_id += 1;
        self.last_id
    }

    /// The next requests to derive together, oldest first. Requests nobody
    /// waits for any more are dropped.
    fn take_requests(&mut self) -> Vec<Request> {
        let mut requests = Vec::new();
        let mut heads = 0;
        while heads < MAX_BATCH_HEADS {
            let Some(request) = self.waiting.pop_front() else {
                break;
            };
            if !request.outcome.is_closed() {
                heads += request.heads.len();
                requests.push(request);
            }
        }
        requests
    }
}

impl DerivedDataManager {
    /// As `derive_underived_heads`, sharing the work with concurrent calls
    /// for the same type.
    pub(super) async fn derive_underived_heads_coalesced<Derivable>(
        &self,
        ctx: CoreContext,
        mut heads: Vec<ChangesetId>,
        batch_size: u64,
        derivation_ctx: DerivationContext,
    ) -> Result<u64, DerivationError>
    where
        Derivable: BonsaiDerivable,
    {
        if derivation_ctx.rederivation.is_some() {
            // What counts as derived differs per rederivation request.
            return self
                .derive_underived_of::<Derivable>(ctx, heads, batch_size, derivation_ctx)
                .await;
        }

        heads.sort_unstable();
        heads.dedup();
        if heads.is_empty() {
            return Ok(0);
        }

        let requests = self
            .inner
            .local_derivation_requests
            .of_type(Derivable::VARIANT);
        for lane in 0..LANES {
            let wait = self.derive_in_lane::<Derivable>(&requests, lane, &ctx, &heads, batch_size);
            match tokio::time::timeout(REQUEST_PATIENCE, wait).await {
                Ok(Some(Outcome::Derived(count))) => return Ok(count),
                Ok(Some(Outcome::Failed(Some(error)))) => return Err(error),
                // The failure may belong to another request's changeset, or
                // the batch was abandoned.
                Ok(Some(Outcome::Failed(None))) | Ok(None) => break,
                Err(_) => {
                    // The derivations ahead are slow or stuck. Requests that
                    // come now do not wait for one that has run this long.
                    let mut state = requests.lanes[lane].state.lock().expect("poisoned lock");
                    if state
                        .current
                        .as_ref()
                        .is_some_and(|batch| batch.started.elapsed() >= REQUEST_PATIENCE)
                    {
                        state.current = None;
                    }
                }
            }
        }
        self.derive_underived_of::<Derivable>(ctx, heads, batch_size, derivation_ctx)
            .await
    }

    /// Queue a request in a lane and drive the lane's batches until one has
    /// derived for it. `None` if no batch will.
    async fn derive_in_lane<Derivable>(
        &self,
        requests: &Arc<TypeRequests>,
        lane: usize,
        ctx: &CoreContext,
        heads: &[ChangesetId],
        batch_size: u64,
    ) -> Option<Outcome>
    where
        Derivable: BonsaiDerivable,
    {
        let (outcome, mut result) = oneshot::channel();
        let id = {
            let mut state = requests.lanes[lane].state.lock().expect("poisoned lock");
            let id = state.next_id();
            state.waiting.push_back(Request {
                id,
                ctx: ctx.clone(),
                heads: heads.to_vec(),
                batch_size,
                outcome,
            });
            id
        };
        loop {
            let batch = {
                let mut state = requests.lanes[lane].state.lock().expect("poisoned lock");
                match state.current.clone() {
                    Some(batch) => batch,
                    None => {
                        let taken = state.take_requests();
                        if taken.is_empty() {
                            // Taken by a batch that was given up on.
                            return None;
                        }
                        let mine = taken.iter().any(|request| request.id == id);
                        let batch_id = state.next_id();
                        let batch = Batch {
                            id: batch_id,
                            started: Instant::now(),
                            done: self
                                .clone()
                                .derive_batch::<Derivable>(
                                    requests.clone(),
                                    lane,
                                    batch_id,
                                    taken,
                                )
                                .boxed()
                                .shared(),
                        };
                        state.current = Some(batch.clone());
                        if !mine {
                            return None;
                        }
                        batch
                    }
                }
            };
            batch.done.await;
            match result.try_recv() {
                Ok(outcome) => return Some(outcome),
                Err(oneshot::error::TryRecvError::Empty) => {}
                Err(oneshot::error::TryRecvError::Closed) => return None,
            }
        }
    }

    /// Derive the heads of some requests together and tell each the outcome.
    async fn derive_batch<Derivable>(
        self,
        requests: Arc<TypeRequests>,
        lane: usize,
        id: u64,
        batch: Vec<Request>,
    ) where
        Derivable: BonsaiDerivable,
    {
        let Some(first) = batch.first() else {
            return;
        };
        // The work is accounted to the first request, with the smallest
        // batch size any of the requests asked for.
        let ctx = first.ctx.clone();
        let batch_size = batch
            .iter()
            .map(|request| request.batch_size)
            .min()
            .unwrap_or(first.batch_size);
        let mut heads: Vec<ChangesetId> = batch
            .iter()
            .flat_map(|request| request.heads.iter().copied())
            .collect();
        heads.sort_unstable();
        heads.dedup();
        let derivation_ctx = self.derivation_context(None);

        // The heads are looked up here: they may have been derived while
        // their requests waited.
        let derive =
            self.derive_underived_of::<Derivable>(ctx, heads, batch_size, derivation_ctx);
        // A panic must not leave the shared future unusable for the others:
        // they derive for themselves, and the one it belongs to meets it again.
        let result = AssertUnwindSafe(derive).catch_unwind().await;

        // A request that stopped waiting does not take its result.
        match result {
            Ok(Ok(count)) => {
                let mut count = Some(count);
                for request in batch {
                    let _ = request
                        .outcome
                        .send(Outcome::Derived(count.take().unwrap_or(0)));
                }
            }
            Ok(Err(error)) if batch.len() == 1 => {
                let mut error = Some(error);
                for request in batch {
                    let _ = request.outcome.send(Outcome::Failed(error.take()));
                }
            }
            Ok(Err(error)) => {
                tracing::warn!(
                    "Derivation of {} for {} requests of {} failed, each now derives alone: {:#}",
                    Derivable::NAME,
                    batch.len(),
                    self.repo_name(),
                    anyhow::Error::from(error),
                );
                for request in batch {
                    let _ = request.outcome.send(Outcome::Failed(None));
                }
            }
            Err(_panic) => {
                tracing::warn!(
                    "Derivation of {} for {} requests of {} panicked, each now derives alone",
                    Derivable::NAME,
                    batch.len(),
                    self.repo_name(),
                );
                for request in batch {
                    let _ = request.outcome.send(Outcome::Failed(None));
                }
            }
        }

        let mut state = requests.lanes[lane].state.lock().expect("poisoned lock");
        if state.current.as_ref().is_some_and(|current| current.id == id) {
            state.current = None;
        }
    }

    /// Look all heads up at once before deriving. The walk down from the
    /// heads looks changesets up one after the other, and with a whole stack
    /// as heads it would visit every changeset of it.
    async fn derive_underived_of<Derivable>(
        &self,
        ctx: CoreContext,
        heads: Vec<ChangesetId>,
        batch_size: u64,
        derivation_ctx: DerivationContext,
    ) -> Result<u64, DerivationError>
    where
        Derivable: BonsaiDerivable,
    {
        let underived: HashSet<ChangesetId> =
            underived_of::<Derivable>(&ctx, &derivation_ctx, heads)
                .await?
                .into_iter()
                .collect();
        if underived.is_empty() {
            return Ok(0);
        }
        self.derive_underived_heads::<Derivable>(
            ctx,
            underived.iter().copied().collect(),
            batch_size,
            derivation_ctx,
            &underived,
        )
        .await
    }
}

/// The heads that are not derived, in the order given.
async fn underived_of<Derivable>(
    ctx: &CoreContext,
    derivation_ctx: &DerivationContext,
    heads: Vec<ChangesetId>,
) -> Result<Vec<ChangesetId>, DerivationError>
where
    Derivable: BonsaiDerivable,
{
    // Chunked: a mapping kept in SQL takes the heads of a lookup as the
    // parameters of one statement.
    let chunks: Vec<Vec<ChangesetId>> = heads.chunks(LOOKUP_CHUNK).map(<[_]>::to_vec).collect();
    let derived: Vec<HashMap<ChangesetId, Derivable>> = stream::iter(chunks)
        .map(|chunk| async move {
            derivation_ctx
                .fetch_derived_batch::<Derivable>(ctx, chunk)
                .await
        })
        .buffered(LOOKUP_CONCURRENCY)
        .try_collect()
        .await?;
    Ok(heads
        .into_iter()
        .filter(|head| !derived.iter().any(|found| found.contains_key(head)))
        .collect())
}
