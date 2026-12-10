/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

use std::collections::HashSet;
use std::fmt;
use std::sync::Arc;
use std::sync::atomic::AtomicU32;
use std::sync::atomic::Ordering;
use std::time::Duration;

use anyhow::Context;
use anyhow::Result;
use anyhow::bail;
use async_trait::async_trait;
use blobstore::BlobExpiry;
use blobstore::Blobstore;
use blobstore::BlobstoreBytes;
use blobstore::BlobstoreEnumerationData;
use blobstore::BlobstoreGetData;
use blobstore::BlobstoreIsPresent;
use blobstore::BlobstoreKeyParam;
use blobstore::BlobstoreKeySource;
use blobstore::BlobstoreMetadata;
use blobstore::BlobstoreWithExpiry;
use blobstore::CountedBlobstore;
use blobstore::OverwriteStatus;
use blobstore::PutBehaviour;
use bytes::Bytes;
use context::CoreContext;
use context::PerfCounterType;

use crate::client::ObjectClient;
use crate::client::PutOutcome;
use crate::enumerate::Enumeration;
use crate::key::decode_key;
use crate::key::encode_key;
use crate::location::Location;
use crate::location::ObjectStoreOptions;
use crate::request::Observer;
use crate::request::Requester;

/// Records waits and retries in the request's perf counters.
#[derive(Clone)]
struct PerfObserver(CoreContext);

fn millis(duration: Duration) -> i64 {
    i64::try_from(duration.as_millis()).unwrap_or(i64::MAX)
}

impl Observer for PerfObserver {
    fn waited_for_permit(&self, wait: Duration) {
        self.0
            .perf_counters()
            .add_to_counter(PerfCounterType::ObjectStoreAccessWait, millis(wait));
    }

    fn retrying(&self, delay: Duration) {
        let counters = self.0.perf_counters();
        counters.increment_counter(PerfCounterType::ObjectStoreBlobRetries);
        counters.add_to_counter(PerfCounterType::ObjectStoreBlobSumDelay, millis(delay));
    }
}

/// A blobstore that keeps each blob as one object in an object store, a
/// local directory or process memory, chosen by URL. See the crate docs.
pub struct ObjectStoreBlob {
    location: Location,
    requester: Requester,
    put_behaviour: PutBehaviour,
    list_page_size: usize,
}

impl fmt::Display for ObjectStoreBlob {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ObjectStoreBlob")
    }
}

impl fmt::Debug for ObjectStoreBlob {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ObjectStoreBlob")
            .field("location", &self.location)
            .field("put_behaviour", &self.put_behaviour)
            .finish()
    }
}

fn name_of(key: &str) -> Result<String> {
    if key.is_empty() {
        bail!("ObjectStoreBlob cannot store the empty key");
    }
    Ok(encode_key(key))
}

impl ObjectStoreBlob {
    pub fn new(
        url: &str,
        options: ObjectStoreOptions,
        put_behaviour: PutBehaviour,
    ) -> Result<CountedBlobstore<Self>> {
        let location = Location::parse(url)?;
        let client = ObjectClient::new(&location, &options)
            .with_context(|| format!("opening object store {url}"))?;
        let counter_name = format!("objectstore.{}", location.counter_name());
        let blobstore = Self {
            location,
            requester: Requester::new(client, &options),
            put_behaviour,
            list_page_size: options.list_page_size(),
        };
        Ok(CountedBlobstore::new(counter_name, blobstore))
    }

    pub fn location(&self) -> &Location {
        &self.location
    }

    async fn put_object(
        &self,
        ctx: &CoreContext,
        key: &str,
        name: &str,
        bytes: &Bytes,
        create_only: bool,
    ) -> Result<PutOutcome> {
        let name = name.to_string();
        let bytes = bytes.clone();
        let attempts = Arc::new(AtomicU32::new(0));
        self.requester
            .run(&PerfObserver(ctx.clone()), "put", key, move |client| {
                let name = name.clone();
                let bytes = bytes.clone();
                let retried = attempts.fetch_add(1, Ordering::Relaxed) > 0;
                async move { client.put(&name, bytes, create_only, retried).await }
            })
            .await
    }

    async fn object_exists(&self, ctx: &CoreContext, key: &str) -> Result<bool> {
        let name = name_of(key)?;
        self.requester
            .run(
                &PerfObserver(ctx.clone()),
                "is_present",
                key,
                move |client| {
                    let name = name.clone();
                    async move { client.exists(&name).await }
                },
            )
            .await
    }
}

#[async_trait]
impl Blobstore for ObjectStoreBlob {
    async fn get<'a>(
        &'a self,
        ctx: &'a CoreContext,
        key: &'a str,
    ) -> Result<Option<BlobstoreGetData>> {
        let name = name_of(key)?;
        let object = self
            .requester
            .run(&PerfObserver(ctx.clone()), "get", key, move |client| {
                let name = name.clone();
                async move { client.get(&name).await }
            })
            .await?;
        Ok(object.map(|object| {
            BlobstoreGetData::new(
                BlobstoreMetadata::new(object.mtime, None),
                BlobstoreBytes::from_bytes(object.bytes),
            )
        }))
    }

    async fn put_explicit<'a>(
        &'a self,
        ctx: &'a CoreContext,
        key: String,
        value: BlobstoreBytes,
        put_behaviour: PutBehaviour,
    ) -> Result<OverwriteStatus> {
        let name = name_of(&key)?;
        let bytes = value.into_bytes();
        match put_behaviour {
            PutBehaviour::Overwrite => {
                self.put_object(ctx, &key, &name, &bytes, false).await?;
                Ok(OverwriteStatus::NotChecked)
            }
            PutBehaviour::IfAbsent => {
                match self.put_object(ctx, &key, &name, &bytes, true).await? {
                    PutOutcome::Written => Ok(OverwriteStatus::New),
                    PutOutcome::AlreadyExists => Ok(OverwriteStatus::Prevented),
                }
            }
            PutBehaviour::OverwriteAndLog => {
                match self.put_object(ctx, &key, &name, &bytes, true).await? {
                    PutOutcome::Written => Ok(OverwriteStatus::New),
                    PutOutcome::AlreadyExists => {
                        self.put_object(ctx, &key, &name, &bytes, false).await?;
                        Ok(OverwriteStatus::Overwrote)
                    }
                }
            }
        }
    }

    async fn put_with_status<'a>(
        &'a self,
        ctx: &'a CoreContext,
        key: String,
        value: BlobstoreBytes,
    ) -> Result<OverwriteStatus> {
        self.put_explicit(ctx, key, value, self.put_behaviour).await
    }

    async fn is_present<'a>(
        &'a self,
        ctx: &'a CoreContext,
        key: &'a str,
    ) -> Result<BlobstoreIsPresent> {
        Ok(if self.object_exists(ctx, key).await? {
            BlobstoreIsPresent::Present
        } else {
            BlobstoreIsPresent::Absent
        })
    }

    async fn copy<'a>(
        &'a self,
        ctx: &'a CoreContext,
        old_key: &'a str,
        new_key: String,
    ) -> Result<()> {
        // The new key is a separate object; it replaces whatever was there,
        // as a link would.
        let value = self
            .get(ctx, old_key)
            .await?
            .with_context(|| format!("key {old_key} not present"))?;
        self.put_explicit(ctx, new_key, value.into_bytes(), PutBehaviour::Overwrite)
            .await?;
        Ok(())
    }

    async fn unlink<'a>(&'a self, ctx: &'a CoreContext, key: &'a str) -> Result<()> {
        // Stores report success when deleting a missing object, so look first.
        if !self.object_exists(ctx, key).await? {
            bail!("ObjectStoreBlob::unlink: key {key} not present");
        }
        let name = name_of(key)?;
        self.requester
            .run(&PerfObserver(ctx.clone()), "unlink", key, move |client| {
                let name = name.clone();
                async move { client.delete(&name).await }
            })
            .await
    }
}

/// Expiry is left to the store (for example a lifecycle rule on the bucket):
/// the requested expiry is not recorded.
#[async_trait]
impl BlobstoreWithExpiry for ObjectStoreBlob {
    async fn put_with_expiry<'a>(
        &'a self,
        ctx: &'a CoreContext,
        key: String,
        value: BlobstoreBytes,
        put_behaviour: Option<PutBehaviour>,
        _expiry: BlobExpiry,
    ) -> Result<OverwriteStatus> {
        self.put_explicit(ctx, key, value, put_behaviour.unwrap_or(self.put_behaviour))
            .await
    }

    async fn set_expiry<'a>(
        &'a self,
        ctx: &'a CoreContext,
        key: &'a str,
        _expiry: BlobExpiry,
    ) -> Result<()> {
        if !self.object_exists(ctx, key).await? {
            bail!("ObjectStoreBlob::set_expiry: key {key} not present");
        }
        Ok(())
    }
}

#[async_trait]
impl BlobstoreKeySource for ObjectStoreBlob {
    /// Returns one page of keys. Follow `next_token` until it is `None`; a
    /// page can be empty before the end is reached.
    async fn enumerate<'a>(
        &'a self,
        ctx: &'a CoreContext,
        range: &'a BlobstoreKeyParam,
    ) -> Result<BlobstoreEnumerationData> {
        let enumeration = match range {
            BlobstoreKeyParam::Start(range) => Enumeration::start(&range.begin_key, &range.end_key),
            BlobstoreKeyParam::Continuation(token) => Enumeration::from_token(token)?,
        };
        let prefix = enumeration.name_prefix();
        let after = enumeration.after.clone();
        let limit = self.list_page_size;
        let page = self
            .requester
            .run(&PerfObserver(ctx.clone()), "enumerate", &prefix, {
                let prefix = prefix.clone();
                move |client| {
                    let prefix = prefix.clone();
                    let after = after.clone();
                    async move { client.list(&prefix, after.as_deref(), limit).await }
                }
            })
            .await?;

        // Names that are not encoded keys were not written by this blobstore.
        let keys: HashSet<String> = page
            .names
            .iter()
            .filter_map(|name| decode_key(name))
            .filter(|key| enumeration.contains(key))
            .collect();
        let next_token = match (page.truncated, page.names.last()) {
            (true, Some(last)) => Some(BlobstoreKeyParam::Continuation(
                enumeration.continue_after(last).to_token(),
            )),
            _ => None,
        };
        Ok(BlobstoreEnumerationData { keys, next_token })
    }
}
