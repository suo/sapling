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
//! shared future that every request waiting for it polls: it makes progress
//! as long as any of them is polled, and dropping a request does not stop
//! work that others wait for. Only those requests hold it: a batch that
//! nobody waits for any more is dropped, with what it had borrowed.
//!
//! Waiting is an optimisation, never needed for correctness, and bounded:
//!
//! * A request waits `REQUEST_PATIENCE` for a batch whose changesets have
//!   nothing to do with its own. It then moves to a second lane, where the
//!   requests that gave up are again derived together, and after another
//!   such wait derives alone.
//! * A request waits for a batch that derives its changesets, or ancestors
//!   or descendants of them, for as long as that batch derives: deriving
//!   alone would repeat that work. It gives up when the batch has derived
//!   nothing for `STALL_PATIENCE`.
//! * A request whose batch failed derives alone: the failure may belong to
//!   another request.

use std::collections::HashMap;
use std::collections::HashSet;
use std::collections::VecDeque;
use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::Duration;

use context::CoreContext;
use futures::future::BoxFuture;
use futures::future::FutureExt;
use futures::future::Shared;
use futures::future::WeakShared;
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

/// How long a request waits for a batch that derives nothing it needs.
const REQUEST_PATIENCE: Duration = Duration::from_secs(60);
/// A batch that has derived nothing for this long is given up on.
const STALL_PATIENCE: Duration = Duration::from_secs(300);
const LANES: usize = 2;
/// A batch stops taking requests over once it has this many heads.
const MAX_BATCH_HEADS: usize = 1000;
/// How many heads of a request, and of a batch, are compared to find out
/// whether the batch derives what the request needs.
const MAX_COMPARED_HEADS: usize = 16;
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
    /// The batch that new requests wait for before theirs. The lane does
    /// not keep it alive: the manager would then hold a future that holds
    /// the manager.
    current: Option<(Arc<BatchInfo>, WeakShared<BatchFuture>)>,
    last_id: u64,
}

struct Request {
    id: u64,
    ctx: CoreContext,
    heads: Vec<ChangesetId>,
    batch_size: u64,
    outcome: oneshot::Sender<Outcome>,
}

type BatchFuture = BoxFuture<'static, ()>;

/// A batch, as a request that waits for it holds it.
struct Batch {
    info: Arc<BatchInfo>,
    done: Shared<BatchFuture>,
}

struct BatchInfo {
    id: u64,
    /// The requests it derives for, and their heads. Both sorted.
    requests: Vec<u64>,
    heads: Vec<ChangesetId>,
    started: Instant,
    progress: Progress,
}

/// When a batch last derived something.
struct Progress {
    start: Instant,
    last_millis: AtomicU64,
}

enum Outcome {
    /// The heads are derived. A request counts those of its heads that
    /// were not derived yet; the first request of a batch also counts what
    /// was derived below the heads.
    Derived(u64),
    /// The batch failed. A request that was alone in it gets the error.
    Failed(Option<DerivationError>),
}

/// How a request's wait in a lane ended.
enum Waited {
    Done(Outcome),
    /// The batches ahead are stuck, or busy with other changesets.
    GaveUp,
    /// No batch will answer the request.
    Dropped,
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

    /// The batch to wait for, if requests still wait for it.
    fn current(&mut self) -> Option<Batch> {
        let (info, done) = self.current.as_ref()?;
        match done.upgrade() {
            Some(done) => Some(Batch {
                info: info.clone(),
                done,
            }),
            None => {
                self.current = None;
                None
            }
        }
    }

    fn forget(&mut self, batch_id: u64) {
        if self
            .current
            .as_ref()
            .is_some_and(|(info, _)| info.id == batch_id)
        {
            self.current = None;
        }
    }
}

impl BatchInfo {
    fn derives_for(&self, request: u64) -> bool {
        self.requests.binary_search(&request).is_ok()
    }
}

impl Progress {
    fn new() -> Self {
        Self {
            start: Instant::now(),
            last_millis: AtomicU64::new(0),
        }
    }

    fn made(&self) {
        let millis = self.start.elapsed().as_millis() as u64;
        self.last_millis.store(millis, Ordering::Relaxed);
    }

    fn idle_for(&self) -> Duration {
        let last = Duration::from_millis(self.last_millis.load(Ordering::Relaxed));
        self.start.elapsed().saturating_sub(last)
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
                .derive_underived_of::<Derivable>(ctx, heads, batch_size, derivation_ctx, &|_| ())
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
            match self
                .derive_in_lane::<Derivable>(&requests, lane, &ctx, &heads, batch_size)
                .await
            {
                Waited::Done(Outcome::Derived(count)) => return Ok(count),
                Waited::Done(Outcome::Failed(Some(error))) => return Err(error),
                // The failure may belong to another request's changeset.
                Waited::Done(Outcome::Failed(None)) | Waited::Dropped => break,
                Waited::GaveUp => {}
            }
        }
        self.derive_underived_of::<Derivable>(ctx, heads, batch_size, derivation_ctx, &|_| ())
            .await
    }

    /// Queue a request in a lane and drive the lane's batches until one has
    /// derived for it, or it is no longer worth waiting.
    async fn derive_in_lane<Derivable>(
        &self,
        requests: &Arc<TypeRequests>,
        lane: usize,
        ctx: &CoreContext,
        heads: &[ChangesetId],
        batch_size: u64,
    ) -> Waited
    where
        Derivable: BonsaiDerivable,
    {
        let lane_state = &requests.lanes[lane].state;
        let mut queued_again = false;
        'queued: loop {
            let (outcome, mut result) = oneshot::channel();
            let id = {
                let mut state = lane_state.lock().expect("poisoned lock");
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
                match result.try_recv() {
                    Ok(outcome) => return Waited::Done(outcome),
                    Err(oneshot::error::TryRecvError::Empty) => {}
                    // The batch that had taken the request over was dropped
                    // by the requests that polled it, before this one did.
                    Err(oneshot::error::TryRecvError::Closed) if !queued_again => {
                        queued_again = true;
                        continue 'queued;
                    }
                    Err(oneshot::error::TryRecvError::Closed) => return Waited::Dropped,
                }

                let (batch, started_here) = {
                    let mut state = lane_state.lock().expect("poisoned lock");
                    match state.current() {
                        Some(batch) => (batch, false),
                        None => {
                            let taken = state.take_requests();
                            if taken.is_empty() {
                                // Taken by a batch that was given up on.
                                return Waited::Dropped;
                            }
                            let batch =
                                self.new_batch::<Derivable>(requests, lane, &mut state, taken);
                            state.current = batch
                                .done
                                .downgrade()
                                .map(|done| (batch.info.clone(), done));
                            if !batch.info.derives_for(id) {
                                // Others are left to drive it.
                                return Waited::Dropped;
                            }
                            (batch, true)
                        }
                    }
                };
                let info = &batch.info;

                // A batch that has run for a while is not worth joining
                // unless it derives something this request needs.
                let mut needed = None;
                if !started_here && info.started.elapsed() >= REQUEST_PATIENCE {
                    if info.progress.idle_for() >= STALL_PATIENCE {
                        lane_state.lock().expect("poisoned lock").forget(info.id);
                        continue;
                    }
                    if !self.derives_towards(ctx, info, id, heads).await {
                        return Waited::GaveUp;
                    }
                    needed = Some(true);
                }

                while tokio::time::timeout(REQUEST_PATIENCE, batch.done.clone())
                    .await
                    .is_err()
                {
                    if info.progress.idle_for() >= STALL_PATIENCE {
                        // Requests that come now do not wait for it either.
                        lane_state.lock().expect("poisoned lock").forget(info.id);
                        return Waited::GaveUp;
                    }
                    if needed.is_none() {
                        needed = Some(self.derives_towards(ctx, info, id, heads).await);
                    }
                    if needed == Some(false) {
                        return Waited::GaveUp;
                    }
                }
            }
        }
    }

    /// Whether a batch derives something a request needs: it took the
    /// request over, or each head of the request is a head of the batch, an
    /// ancestor of one (the batch derives it) or a descendant of one (the
    /// batch derives its ancestors).
    async fn derives_towards(
        &self,
        ctx: &CoreContext,
        batch: &BatchInfo,
        request: u64,
        heads: &[ChangesetId],
    ) -> bool {
        if batch.derives_for(request) {
            return true;
        }
        if heads.len() > MAX_COMPARED_HEADS {
            return false;
        }
        let graph = self.commit_graph();
        for head in heads {
            if batch.heads.binary_search(head).is_ok() {
                continue;
            }
            let below = graph
                .is_ancestor_of_any(ctx, *head, batch.heads.to_vec())
                .await;
            if matches!(below, Ok(true)) {
                continue;
            }
            let mut above = false;
            for batch_head in batch.heads.iter().take(MAX_COMPARED_HEADS) {
                if matches!(graph.is_ancestor(ctx, *batch_head, *head).await, Ok(true)) {
                    above = true;
                    break;
                }
            }
            if !above {
                return false;
            }
        }
        true
    }

    fn new_batch<Derivable>(
        &self,
        requests: &Arc<TypeRequests>,
        lane: usize,
        state: &mut LaneState,
        taken: Vec<Request>,
    ) -> Batch
    where
        Derivable: BonsaiDerivable,
    {
        let mut ids: Vec<u64> = taken.iter().map(|request| request.id).collect();
        ids.sort_unstable();
        let mut heads: Vec<ChangesetId> = taken
            .iter()
            .flat_map(|request| request.heads.iter().copied())
            .collect();
        heads.sort_unstable();
        heads.dedup();
        let info = Arc::new(BatchInfo {
            id: state.next_id(),
            requests: ids,
            heads,
            started: Instant::now(),
            progress: Progress::new(),
        });
        let done = self
            .clone()
            .derive_batch::<Derivable>(requests.clone(), lane, info.clone(), taken)
            .boxed()
            .shared();
        Batch { info, done }
    }

    /// Derive the heads of some requests together and tell each the outcome.
    async fn derive_batch<Derivable>(
        self,
        requests: Arc<TypeRequests>,
        lane: usize,
        info: Arc<BatchInfo>,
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
        let derivation_ctx = self.derivation_context(None);

        let on_derived = |_| info.progress.made();
        let derive = async {
            // The heads are looked up here: they may have been derived
            // while their requests waited.
            let underived: HashSet<ChangesetId> =
                underived_of::<Derivable>(&ctx, &derivation_ctx, info.heads.clone())
                    .await?
                    .into_iter()
                    .collect();
            let mut count = 0;
            if !underived.is_empty() {
                count = self
                    .derive_underived_heads::<Derivable>(
                        ctx.clone(),
                        underived.iter().copied().collect(),
                        batch_size,
                        derivation_ctx.clone(),
                        &underived,
                        &on_derived,
                    )
                    .await?;
            }
            Ok::<_, DerivationError>((count, underived))
        };
        // A panic must not leave the shared future unusable for the others:
        // they derive for themselves, and the one it belongs to meets it again.
        let result = AssertUnwindSafe(derive).catch_unwind().await;

        // A request that stopped waiting does not take its result.
        match result {
            Ok(Ok((count, underived))) => {
                let own: Vec<u64> = batch
                    .iter()
                    .map(|request| {
                        let own = request.heads.iter().filter(|head| underived.contains(head));
                        own.count() as u64
                    })
                    .collect();
                let mut below = count.saturating_sub(own.iter().sum());
                for (request, own) in batch.into_iter().zip(own) {
                    let count = own + std::mem::take(&mut below);
                    let _ = request.outcome.send(Outcome::Derived(count));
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

        requests.lanes[lane]
            .state
            .lock()
            .expect("poisoned lock")
            .forget(info.id);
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
        on_derived: &(dyn Fn(u64) + Send + Sync),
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
            on_derived,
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
