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
//! the whole stack. Requests of one type run one at a time, and the request
//! that runs derives for every request waiting behind it as well.

use std::collections::HashMap;
use std::collections::HashSet;
use std::sync::Arc;
use std::sync::Mutex;

use context::CoreContext;
use mononoke_types::ChangesetId;
use mononoke_types::DerivableType;

use super::DerivedDataManager;
use crate::context::DerivationContext;
use crate::derivable::BonsaiDerivable;
use crate::error::DerivationError;

#[derive(Default)]
pub(crate) struct LocalDerivationRequests {
    types: Mutex<HashMap<DerivableType, Arc<TypeRequests>>>,
}

#[derive(Default)]
struct TypeRequests {
    /// Held by the request that is deriving.
    running: tokio::sync::Mutex<Covered>,
    waiting: Mutex<Waiting>,
}

/// Requests that have not derived yet. Tickets number them in arrival order.
#[derive(Default)]
struct Waiting {
    heads: Vec<ChangesetId>,
    last_ticket: u64,
}

/// The tickets in `(after, through]` had their heads derived by another
/// request. A failed or abandoned derivation empties the range, and the
/// requests it had taken over derive for themselves.
#[derive(Default)]
struct Covered {
    after: u64,
    through: u64,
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
        let requests = self
            .inner
            .local_derivation_requests
            .of_type(Derivable::VARIANT);

        if derivation_ctx.rederivation.is_some() {
            // What counts as derived differs per rederivation request.
            let _running = requests.running.lock().await;
            return self
                .derive_underived_of::<Derivable>(ctx, heads, batch_size, derivation_ctx)
                .await;
        }

        heads.sort_unstable();
        heads.dedup();
        let ticket = {
            let mut waiting = requests.waiting.lock().expect("poisoned lock");
            waiting.heads.extend(heads.iter().copied());
            waiting.last_ticket += 1;
            waiting.last_ticket
        };

        let mut covered = requests.running.lock().await;
        if covered.after < ticket && ticket <= covered.through {
            return Ok(0);
        }

        let (mut all_heads, through) = {
            let mut waiting = requests.waiting.lock().expect("poisoned lock");
            (std::mem::take(&mut waiting.heads), waiting.last_ticket)
        };
        all_heads.extend(heads.iter().copied());
        all_heads.sort_unstable();
        all_heads.dedup();
        let others_included = all_heads != heads;

        // Nothing taken over counts as derived until this succeeds.
        let covered_after = covered.after;
        *covered = Covered {
            after: through,
            through,
        };
        let result = self
            .derive_underived_of::<Derivable>(
                ctx.clone(),
                all_heads,
                batch_size,
                derivation_ctx.clone(),
            )
            .await;
        match result {
            Ok(count) => {
                covered.after = covered_after;
                Ok(count)
            }
            // The failure may belong to another request's head.
            Err(_) if others_included => {
                self.derive_underived_of::<Derivable>(ctx, heads, batch_size, derivation_ctx)
                    .await
            }
            Err(error) => Err(error),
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
        let derived = derivation_ctx
            .fetch_derived_batch::<Derivable>(&ctx, heads.clone())
            .await?;
        let underived: HashSet<ChangesetId> = heads
            .into_iter()
            .filter(|head| !derived.contains_key(head))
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
