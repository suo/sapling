/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

use std::collections::HashSet;
use std::fmt;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicU32;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;

use anyhow::Context;
use anyhow::Error;
use anyhow::Result;
use anyhow::bail;
use async_trait::async_trait;
use blobstore::Blobstore;
use blobstore::BlobstoreBytes;
use blobstore::BlobstoreEnumerationData;
use blobstore::BlobstoreGetData;
use blobstore::BlobstoreIsPresent;
use blobstore::BlobstoreKeyParam;
use blobstore::BlobstoreKeySource;
use blobstore::BlobstoreMetadata;
use blobstore::CountedBlobstore;
use blobstore::OverwriteStatus;
use blobstore::PutBehaviour;
use bytes::Bytes;
use context::CoreContext;
use context::PerfCounterType;
use futures::FutureExt;
use futures::future::BoxFuture;
use futures::future::Shared;
use mononoke_macros::mononoke;
use tokio::sync::OnceCell;

use crate::client::ObjectClient;
use crate::client::PutOutcome;
use crate::enumerate::Enumeration;
use crate::key::decode_key;
use crate::key::encode_key;
use crate::key::scratch_name;
use crate::location::Location;
use crate::location::ObjectStoreOptions;
use crate::request::Observer;
use crate::request::Policy;
use crate::request::Requester;

const MIB: u64 = 1024 * 1024;

/// How long after a request was sent its answer vouches for the bucket or
/// directory being there. An "absent" is only passed on while one does.
const CONFIRMATION_TTL: Duration = Duration::from_secs(30);

/// A check that the bucket or directory is there. The requests that need to
/// know while it is under way all wait for this one, and share its failure.
type Check = Shared<BoxFuture<'static, Result<(), String>>>;

/// What is known about the bucket or directory being there.
#[derive(Default)]
struct Presence {
    /// When the request was sent whose answer last showed that it exists.
    seen: Option<Instant>,
    /// The check under way, if there is one.
    check: Option<Check>,
}

impl Presence {
    /// The answer to a request sent at `asked` showed that it exists.
    fn saw(&mut self, asked: Instant) {
        self.seen = self.seen.max(Some(asked));
    }
}

/// Forgets the check when its task ends, however it ends, so that the next
/// request that needs one starts another.
struct CheckOver(Arc<Mutex<Presence>>);

impl Drop for CheckOver {
    fn drop(&mut self) {
        if let Ok(mut presence) = self.0.lock() {
            presence.check = None;
        }
    }
}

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

/// For requests made on the store's own account, outside any caller's.
#[derive(Clone)]
struct Unobserved;

impl Observer for Unobserved {
    fn waited_for_permit(&self, _wait: Duration) {}

    fn retrying(&self, _delay: Duration) {}
}

/// A blobstore that keeps each blob as one object in an object store, a
/// local directory or process memory, chosen by URL. See the crate docs.
pub struct ObjectStoreBlob {
    location: Location,
    requester: Requester,
    put_behaviour: PutBehaviour,
    list_page_size: usize,
    presence: Arc<Mutex<Presence>>,
    /// Set once the store has been seen to honour create-if-absent.
    create_if_absent_checked: OnceCell<()>,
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
    /// Check the configuration and prepare the store without contacting it.
    /// What [`ObjectStoreBlob::open`] checks at once is then checked before
    /// the first "absent" answer and before the first write.
    pub fn new(
        url: &str,
        options: ObjectStoreOptions,
        put_behaviour: PutBehaviour,
    ) -> Result<CountedBlobstore<Self>> {
        Ok(Self::prepare(url, options, put_behaviour)?.counted())
    }

    /// Prepare the store and check it now, so that a wrong bucket, endpoint
    /// or credential stops the process at start-up instead of making every
    /// blob look absent. With `writable`, also write a scratch object to
    /// check that the store honours create-if-absent; without, that check
    /// waits for the first write, so a read-only process writes nothing.
    pub async fn open(
        url: &str,
        options: ObjectStoreOptions,
        put_behaviour: PutBehaviour,
        writable: bool,
    ) -> Result<CountedBlobstore<Self>> {
        let store = Self::prepare(url, options, put_behaviour)?;
        store.confirm_store().await?;
        if writable {
            store.check_create_if_absent(&Unobserved).await?;
        }
        Ok(store.counted())
    }

    pub(crate) fn prepare(
        url: &str,
        options: ObjectStoreOptions,
        put_behaviour: PutBehaviour,
    ) -> Result<Self> {
        let location = Location::parse(url)?;
        options
            .validate(&location)
            .with_context(|| format!("in the options of object store {location}"))?;
        let client = ObjectClient::new(&location, &options)
            .with_context(|| format!("opening object store {location}"))?;
        let requester = Requester::new(client, &options, &location.counter_name());
        Ok(Self {
            location,
            requester,
            put_behaviour,
            list_page_size: options.list_page_size(),
            presence: Arc::default(),
            create_if_absent_checked: OnceCell::new(),
        })
    }

    /// Take the check before the first write as passed, for tests of
    /// single requests.
    #[cfg(test)]
    pub(crate) fn write_check_passed(self) -> Self {
        let _ = self.create_if_absent_checked.set(());
        self
    }

    fn counted(self) -> CountedBlobstore<Self> {
        let name = format!("objectstore.{}", self.location.counter_name());
        CountedBlobstore::new(name, self)
    }

    pub fn location(&self) -> &Location {
        &self.location
    }

    /// For requests that are safe to send again whatever became of them.
    fn read_policy(&self) -> Policy {
        Policy {
            timeout: Some(self.requester.request_timeout()),
            retry_timeouts: true,
        }
    }

    /// An upload gets one more second per MiB. A write that replaces or
    /// removes an object is not sent again after a timeout: the first copy
    /// may still arrive, and could then undo something newer.
    fn write_policy(&self, len: usize, create_only: bool) -> Policy {
        let allowance = Duration::from_secs(len as u64 / MIB);
        Policy {
            timeout: Some(self.requester.request_timeout() + allowance),
            retry_timeouts: create_only,
        }
    }

    /// The answer to a request sent at `asked` showed that the bucket or
    /// directory exists.
    fn seen(&self, asked: Instant) {
        self.presence.lock().expect("lock poisoned").saw(asked);
    }

    /// Make sure the bucket or directory is there before an "absent" is
    /// believed: stores answer "no such object" for objects of a bucket that
    /// does not exist too. Blobs found absent together share one check.
    async fn confirm_store(&self) -> Result<()> {
        let check = {
            let mut presence = self.presence.lock().expect("lock poisoned");
            if presence
                .seen
                .is_some_and(|seen| seen.elapsed() < CONFIRMATION_TTL)
            {
                return Ok(());
            }
            presence
                .check
                .get_or_insert_with(|| self.start_check())
                .clone()
        };
        check.await.map_err(Error::msg).with_context(|| {
            format!(
                "object store {} cannot be listed: check that the bucket or directory exists and that this process may list it",
                self.location
            )
        })
    }

    /// A check gets no longer than its answer vouches for, so that it also
    /// vouches for a request that began to wait just before the answer.
    fn check_policy(&self) -> Policy {
        Policy {
            timeout: Some(self.requester.request_timeout().min(CONFIRMATION_TTL)),
            retry_timeouts: true,
        }
    }

    /// Ask the store for something that only succeeds if the bucket or
    /// directory exists. The check runs in a task of its own: the request
    /// that started it can stop being polled, or go away, without holding
    /// up the others that wait for the answer.
    fn start_check(&self) -> Check {
        let presence = self.presence.clone();
        let requester = self.requester.clone();
        let label = self.location.to_string();
        let policy = self.check_policy();
        let task = mononoke::spawn_task(async move {
            let _over = CheckOver(presence.clone());
            let sent = requester
                .run(&Unobserved, "check", &label, policy, |client| async move {
                    let sent = Instant::now();
                    client.check_reachable().await?;
                    Ok(sent)
                })
                .await
                .map_err(|error| format!("{error:#}"))?;
            presence.lock().expect("lock poisoned").saw(sent);
            Ok(())
        });
        async move {
            match task.await {
                Ok(answer) => answer,
                Err(error) => Err(format!("the check did not finish: {error}")),
            }
        }
        .boxed()
        .shared()
    }

    /// Before the first write, see the store refuse to create an object
    /// that exists. A service that ignores the condition would let
    /// concurrent `IfAbsent` writers overwrite each other.
    async fn check_create_if_absent(&self, observer: &impl Observer) -> Result<()> {
        self.create_if_absent_checked
            .get_or_try_init(|| self.create_if_absent_self_test(observer))
            .await?;
        Ok(())
    }

    async fn create_if_absent_self_test(&self, observer: &impl Observer) -> Result<()> {
        let name = scratch_name();
        let (first, second) = (Bytes::from_static(b"first"), Bytes::from_static(b"second"));
        let outcome = async {
            if self.put_named(observer, &name, &name, &first, true).await? != PutOutcome::Written {
                bail!("a new object was reported as already existing");
            }
            if self
                .put_named(observer, &name, &name, &second, true)
                .await?
                != PutOutcome::AlreadyExists
            {
                bail!(
                    "the store replaced an existing object when asked to create it only if absent"
                );
            }
            let stored = self.get_named(observer, &name, &name).await?;
            if stored.as_ref() != Some(&first) {
                bail!("an object did not read back as it was written");
            }
            Ok(())
        }
        .await;
        // Leave nothing behind, whatever was found.
        let removed = self.delete_named(observer, &name, &name).await;
        outcome
            .and(removed)
            .with_context(|| {
                format!(
                    "object store {} failed the write check on scratch object {name}, so it cannot hold blobs",
                    self.location
                )
            })
    }

    async fn get_named(
        &self,
        observer: &impl Observer,
        key: &str,
        name: &str,
    ) -> Result<Option<Bytes>> {
        let object = self.get_object(observer, key, name).await?;
        Ok(object.map(|object| object.0))
    }

    /// The bytes and modification time of the object `name`. The read has no
    /// overall time limit: it fails when the store stops sending.
    async fn get_object(
        &self,
        observer: &impl Observer,
        key: &str,
        name: &str,
    ) -> Result<Option<(Bytes, Option<i64>)>> {
        let name = name.to_string();
        let idle = self.requester.request_timeout();
        let policy = Policy {
            timeout: None,
            retry_timeouts: true,
        };
        let asked = Instant::now();
        let object = self
            .requester
            .run(observer, "get", key, policy, move |client| {
                let name = name.clone();
                async move { client.get(&name, idle).await }
            })
            .await?;
        if object.is_some() {
            self.seen(asked);
        }
        Ok(object.map(|object| (object.bytes, object.mtime)))
    }

    async fn put_named(
        &self,
        observer: &impl Observer,
        key: &str,
        name: &str,
        bytes: &Bytes,
        create_only: bool,
    ) -> Result<PutOutcome> {
        let name = name.to_string();
        let bytes = bytes.clone();
        let policy = self.write_policy(bytes.len(), create_only);
        let attempts = Arc::new(AtomicU32::new(0));
        let asked = Instant::now();
        let outcome = self
            .requester
            .run(observer, "put", key, policy, move |client| {
                let name = name.clone();
                let bytes = bytes.clone();
                let retried = attempts.fetch_add(1, Ordering::Relaxed) > 0;
                async move { client.put(&name, bytes, create_only, retried).await }
            })
            .await?;
        self.seen(asked);
        Ok(outcome)
    }

    async fn delete_named(&self, observer: &impl Observer, key: &str, name: &str) -> Result<()> {
        let name = name.to_string();
        let policy = self.write_policy(0, false);
        self.requester
            .run(observer, "unlink", key, policy, move |client| {
                let name = name.clone();
                async move { client.delete(&name).await }
            })
            .await
    }

    async fn put_object(
        &self,
        ctx: &CoreContext,
        key: &str,
        name: &str,
        bytes: &Bytes,
        create_only: bool,
    ) -> Result<PutOutcome> {
        let observer = PerfObserver(ctx.clone());
        self.check_create_if_absent(&observer).await?;
        self.put_named(&observer, key, name, bytes, create_only)
            .await
    }

    async fn object_exists(&self, ctx: &CoreContext, key: &str) -> Result<bool> {
        let name = name_of(key)?;
        let observer = PerfObserver(ctx.clone());
        let asked = Instant::now();
        let exists = self
            .requester
            .run(
                &observer,
                "is_present",
                key,
                self.read_policy(),
                move |client| {
                    let name = name.clone();
                    async move { client.exists(&name).await }
                },
            )
            .await?;
        if exists {
            self.seen(asked);
        } else {
            self.confirm_store().await?;
        }
        Ok(exists)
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
        let observer = PerfObserver(ctx.clone());
        let Some((bytes, mtime)) = self.get_object(&observer, key, &name).await? else {
            self.confirm_store().await?;
            return Ok(None);
        };
        Ok(Some(BlobstoreGetData::new(
            BlobstoreMetadata::new(mtime, None),
            BlobstoreBytes::from_bytes(bytes),
        )))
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

    /// The new key gets a full copy of the blob, downloaded and uploaded
    /// again; nothing is shared between the two keys.
    async fn copy<'a>(
        &'a self,
        ctx: &'a CoreContext,
        old_key: &'a str,
        new_key: String,
    ) -> Result<()> {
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
        self.delete_named(&PerfObserver(ctx.clone()), key, &name)
            .await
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
        let label = if prefix.is_empty() {
            "all keys".to_string()
        } else {
            format!("keys starting {prefix}")
        };
        let after = enumeration.after.clone();
        let limit = self.list_page_size;
        let asked = Instant::now();
        let page = self
            .requester
            .run(
                &PerfObserver(ctx.clone()),
                "enumerate",
                &label,
                self.read_policy(),
                move |client| {
                    let prefix = prefix.clone();
                    let after = after.clone();
                    async move { client.list(&prefix, after.as_deref(), limit).await }
                },
            )
            .await?;
        self.seen(asked);

        // Names that are not encoded keys were not written as blobs: the
        // scratch objects of the start-up check, or someone else's objects.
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

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;
    use std::sync::atomic::AtomicBool;
    use std::sync::atomic::AtomicUsize;

    use fbinit::FacebookInit;

    use super::*;
    use crate::stub::Request;
    use crate::stub::Stub;
    use crate::stub::StubBucket;

    const URL: &str = "s3://bucket/prefix";

    fn options(stub: &Stub) -> ObjectStoreOptions {
        ObjectStoreOptions {
            endpoint: Some(stub.endpoint()),
            region: Some("us-east-1".to_string()),
            anonymous: true,
            max_retries: Some(0),
            ..Default::default()
        }
    }

    fn value(text: &'static str) -> BlobstoreBytes {
        BlobstoreBytes::from_bytes(text)
    }

    fn message<T>(result: Result<T>) -> String {
        match result {
            Ok(_) => panic!("expected an error"),
            Err(error) => format!("{error:#}"),
        }
    }

    fn is_listing(request: &Request) -> bool {
        request.method == "GET" && request.query("list-type").is_some()
    }

    fn listings(stub: &Stub) -> usize {
        stub.requests().iter().filter(|r| is_listing(r)).count()
    }

    async fn stored(store: &impl Blobstore, ctx: &CoreContext, key: &str) -> Result<Option<Bytes>> {
        Ok(store.get(ctx, key).await?.map(|data| data.into_raw_bytes()))
    }

    async fn present(store: &impl Blobstore, ctx: &CoreContext, key: &str) -> Result<bool> {
        let present = store.is_present(ctx, key).await?;
        Ok(matches!(present, BlobstoreIsPresent::Present))
    }

    /// As if no request had been sent to the store for longer than an
    /// answer vouches for the bucket.
    fn idle(store: &ObjectStoreBlob) {
        let mut presence = store.presence.lock().unwrap();
        let long_ago = CONFIRMATION_TTL + Duration::from_secs(1);
        presence.seen = presence
            .seen
            .map(|seen| seen.checked_sub(long_ago).unwrap());
    }

    /// Several threads, so that lookups really run at the same time.
    fn several_threads() -> Result<tokio::runtime::Runtime> {
        let mut runtime = tokio::runtime::Builder::new_multi_thread();
        Ok(runtime.worker_threads(8).enable_all().build()?)
    }

    /// Wait for something that other tasks bring about.
    async fn eventually(what: &str, happened: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(60);
        while !happened() {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    #[mononoke::fbinit_test]
    async fn opening_checks_the_store_and_leaves_nothing_behind(fb: FacebookInit) -> Result<()> {
        let ctx = CoreContext::test_mock(fb);
        let dir = tempfile::tempdir()?;
        for url in [
            "memory://".to_string(),
            format!("file://{}", dir.path().display()),
        ] {
            let store =
                ObjectStoreBlob::open(&url, Default::default(), PutBehaviour::IfAbsent, true)
                    .await?;
            let everything = store.enumerate(&ctx, &BlobstoreKeyParam::from(..)).await?;
            assert!(everything.keys.is_empty(), "{url}");
            store.put(&ctx, "key".to_string(), value("v")).await?;
        }
        let files = |sub: &str| std::fs::read_dir(dir.path().join(sub)).map(|dir| dir.count());
        assert_eq!((files("objects")?, files("staging")?), (1, 0));

        let bucket = StubBucket::new("bucket");
        let stub = bucket.serve();
        ObjectStoreBlob::open(URL, options(&stub), PutBehaviour::IfAbsent, true).await?;
        assert!(bucket.keys().is_empty());
        assert_eq!(listings(&stub), 1);
        // The scratch object was created twice, under a name no key has.
        let puts: Vec<Request> = stub
            .requests()
            .into_iter()
            .filter(|request| request.method == "PUT")
            .collect();
        assert_eq!(puts.len(), 2);
        for put in puts {
            assert!(put.target.contains("/prefix/%25check."), "{}", put.target);
            assert_eq!(put.header("if-none-match"), Some("*"));
        }
        Ok(())
    }

    #[mononoke::fbinit_test]
    async fn nothing_is_written_before_the_first_put_of_a_read_only_open(
        fb: FacebookInit,
    ) -> Result<()> {
        let ctx = CoreContext::test_mock(fb);
        let bucket = StubBucket::new("bucket");
        let stub = bucket.serve();
        let store =
            ObjectStoreBlob::open(URL, options(&stub), PutBehaviour::IfAbsent, false).await?;
        assert!(store.get(&ctx, "key").await?.is_none());
        assert_eq!(stub.count("PUT"), 0);

        // The first write is preceded by the write check; later ones are not.
        store.put(&ctx, "key".to_string(), value("v")).await?;
        assert_eq!(stub.count("PUT"), 3);
        store.put(&ctx, "other".to_string(), value("v")).await?;
        assert_eq!(stub.count("PUT"), 4);
        assert_eq!(bucket.keys(), vec!["prefix/key", "prefix/other"]);
        Ok(())
    }

    #[mononoke::fbinit_test]
    async fn a_missing_bucket_is_an_error_and_never_an_absent_blob(fb: FacebookInit) -> Result<()> {
        let ctx = CoreContext::test_mock(fb);
        let mut bucket = StubBucket::new("bucket");
        bucket.exists = false;
        let stub = bucket.serve();

        for writable in [false, true] {
            let opened =
                ObjectStoreBlob::open(URL, options(&stub), PutBehaviour::IfAbsent, writable).await;
            let message = message(opened);
            assert!(
                message.contains("object store s3://bucket/prefix cannot be listed"),
                "{message}"
            );
        }
        assert_eq!(stub.count("PUT"), 0);

        // A store made without the check does not answer "absent" either.
        let store = ObjectStoreBlob::new(URL, options(&stub), PutBehaviour::IfAbsent)?;
        assert!(message(store.is_present(&ctx, "key").await).contains("cannot be listed"));
        assert!(message(store.unlink(&ctx, "key").await).contains("cannot be listed"));
        assert!(store.get(&ctx, "key").await.is_err());
        assert!(
            store
                .put(&ctx, "key".to_string(), value("v"))
                .await
                .is_err()
        );
        let everything = store.enumerate(&ctx, &BlobstoreKeyParam::from(..)).await;
        assert!(everything.is_err());
        Ok(())
    }

    #[mononoke::fbinit_test]
    async fn absence_is_confirmed_by_one_listing(fb: FacebookInit) -> Result<()> {
        let ctx = CoreContext::test_mock(fb);
        let bucket = StubBucket::new("bucket");
        bucket.insert("prefix/there", b"v");

        let stub = bucket.serve();
        let store = ObjectStoreBlob::new(URL, options(&stub), PutBehaviour::IfAbsent)?;
        for _ in 0..3 {
            assert!(store.get(&ctx, "missing").await?.is_none());
            assert!(!present(&store, &ctx, "missing").await?);
        }
        assert_eq!(listings(&stub), 1);

        // A blob that was found vouches for the bucket as well.
        let stub = bucket.serve();
        let store = ObjectStoreBlob::new(URL, options(&stub), PutBehaviour::IfAbsent)?;
        assert!(store.get(&ctx, "there").await?.is_some());
        assert!(store.get(&ctx, "missing").await?.is_none());
        assert_eq!(listings(&stub), 0);
        Ok(())
    }

    #[mononoke::fbinit_test]
    fn blobs_found_absent_together_after_an_idle_time_share_one_check(
        fb: FacebookInit,
    ) -> Result<()> {
        const LOOKUPS: usize = 100;
        several_threads()?.block_on(async move {
            let ctx = CoreContext::test_mock(fb);
            let bucket = StubBucket::new("bucket");
            bucket.insert("prefix/there", b"v");
            let stub = bucket.serve();
            let store = ObjectStoreBlob::prepare(URL, options(&stub), PutBehaviour::IfAbsent)?;
            let store = Arc::new(store);

            // The store has been in use, and then not for a while.
            assert!(store.get(&ctx, "there").await?.is_some());
            assert!(store.get(&ctx, "missing").await?.is_none());
            assert_eq!(listings(&stub), 0);
            idle(&store);

            let start = Arc::new(tokio::sync::Barrier::new(LOOKUPS));
            let lookups = (0..LOOKUPS).map(|i| {
                let (ctx, store, start) = (ctx.clone(), store.clone(), start.clone());
                mononoke::spawn_task(async move {
                    let key = format!("missing{i}");
                    start.wait().await;
                    // Both ways of finding a blob absent.
                    if i % 2 == 0 {
                        anyhow::Ok(store.get(&ctx, &key).await?.is_none())
                    } else {
                        anyhow::Ok(!present(&*store, &ctx, &key).await?)
                    }
                })
            });
            for lookup in futures::future::join_all(lookups).await {
                assert!(lookup??);
            }
            assert_eq!(listings(&stub), 1);

            // The answer holds for the lookups that follow as well.
            assert!(store.get(&ctx, "missing").await?.is_none());
            assert_eq!(listings(&stub), 1);
            Ok(())
        })
    }

    #[mononoke::fbinit_test]
    fn a_failed_check_fails_every_lookup_that_waited_for_it(fb: FacebookInit) -> Result<()> {
        const LOOKUPS: usize = 50;
        several_threads()?.block_on(async move {
            let ctx = CoreContext::test_mock(fb);
            // A bucket that is missing at first, and a service that holds
            // listings back until told to answer them.
            let there = StubBucket::new("bucket");
            let mut missing = there.clone();
            missing.exists = false;
            let exists = Arc::new(AtomicBool::new(false));
            let answer = Arc::new(AtomicBool::new(false));
            let stub = {
                let (exists, answer) = (exists.clone(), answer.clone());
                Stub::start(move |request| {
                    while is_listing(request) && !answer.load(Ordering::SeqCst) {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    let exists = exists.load(Ordering::SeqCst);
                    let bucket = if exists { &there } else { &missing };
                    bucket.respond(request)
                })
            };
            let store = ObjectStoreBlob::prepare(URL, options(&stub), PutBehaviour::IfAbsent)?;
            let store = Arc::new(store);

            let lookups: Vec<_> = (0..LOOKUPS)
                .map(|i| {
                    let (ctx, store) = (ctx.clone(), store.clone());
                    mononoke::spawn_task(async move {
                        present(&*store, &ctx, &format!("missing{i}")).await
                    })
                })
                .collect();
            // The check is answered once every lookup is waiting for it.
            let waiting = || {
                let presence = store.presence.lock().unwrap();
                presence.check.as_ref().and_then(Shared::strong_count)
            };
            let all = Some(LOOKUPS + 1);
            eventually("the lookups to wait for the check", || waiting() == all).await;
            answer.store(true, Ordering::SeqCst);
            for lookup in futures::future::join_all(lookups).await {
                assert!(message(lookup?).contains("cannot be listed"));
            }
            assert_eq!(listings(&stub), 1);

            // The failure is not held against the next lookup, which asks
            // again ...
            let again = present(&*store, &ctx, "missing").await;
            assert!(message(again).contains("cannot be listed"));
            assert_eq!(listings(&stub), 2);
            // ... and has its answer once the bucket is there.
            exists.store(true, Ordering::SeqCst);
            assert!(!present(&*store, &ctx, "missing").await?);
            assert_eq!(listings(&stub), 3);
            Ok(())
        })
    }

    #[mononoke::fbinit_test]
    async fn a_check_does_not_depend_on_the_lookup_that_started_it(fb: FacebookInit) -> Result<()> {
        let ctx = CoreContext::test_mock(fb);
        let bucket = StubBucket::new("bucket");
        let stub = {
            let bucket = bucket.clone();
            Stub::start(move |request| {
                let reply = bucket.respond(request);
                if is_listing(request) {
                    reply.delayed(Duration::from_millis(500))
                } else {
                    reply
                }
            })
        };
        let store = ObjectStoreBlob::prepare(URL, options(&stub), PutBehaviour::IfAbsent)?;
        let patience = Duration::from_secs(20);

        // A lookup is polled until its check has reached the store, and then
        // left alone. Another one still gets the answer.
        let mut stalled = Box::pin(store.get(&ctx, "missing"));
        while listings(&stub) == 0 {
            assert!(futures::poll!(stalled.as_mut()).is_pending());
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let other = tokio::time::timeout(patience, store.get(&ctx, "other")).await;
        assert!(
            other
                .expect("held up by a lookup that is not polled")?
                .is_none()
        );
        assert!(stalled.await?.is_none());
        assert_eq!(listings(&stub), 1);

        // The same when the lookup that started the check goes away.
        idle(&store);
        let mut gone = Box::pin(store.get(&ctx, "missing"));
        while listings(&stub) == 1 {
            assert!(futures::poll!(gone.as_mut()).is_pending());
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        drop(gone);
        let other = tokio::time::timeout(patience, store.get(&ctx, "other")).await;
        assert!(
            other
                .expect("held up by a lookup that went away")?
                .is_none()
        );
        assert_eq!(listings(&stub), 2);
        Ok(())
    }

    #[mononoke::fbinit_test]
    async fn an_answer_vouches_from_when_its_request_was_sent(fb: FacebookInit) -> Result<()> {
        let ctx = CoreContext::test_mock(fb);
        let slow = Duration::from_millis(300);
        let bucket = StubBucket::new("bucket");
        bucket.insert("prefix/there", b"v");
        let stub = {
            let bucket = bucket.clone();
            Stub::start(move |request| bucket.respond(request).delayed(slow))
        };
        let seen = |store: &ObjectStoreBlob| store.presence.lock().unwrap().seen;

        // A blob that was found, however long the answer took ...
        let store = ObjectStoreBlob::prepare(URL, options(&stub), PutBehaviour::IfAbsent)?;
        assert!(store.get(&ctx, "there").await?.is_some());
        assert!(seen(&store).unwrap().elapsed() >= slow);

        // ... and the check itself.
        let store = ObjectStoreBlob::prepare(URL, options(&stub), PutBehaviour::IfAbsent)?;
        assert!(store.get(&ctx, "missing").await?.is_none());
        assert!(seen(&store).unwrap().elapsed() >= slow);
        assert_eq!(listings(&stub), 1);
        Ok(())
    }

    #[mononoke::test]
    fn a_check_gets_no_longer_than_its_answer_vouches_for() -> Result<()> {
        let timeout = |request_timeout: u64| {
            let options = ObjectStoreOptions {
                request_timeout: Some(Duration::from_secs(request_timeout)),
                ..Default::default()
            };
            let store = ObjectStoreBlob::prepare("memory://", options, PutBehaviour::IfAbsent)?;
            anyhow::Ok(store.check_policy().timeout)
        };
        assert_eq!(timeout(5)?, Some(Duration::from_secs(5)));
        assert_eq!(timeout(120)?, Some(CONFIRMATION_TTL));
        Ok(())
    }

    #[mononoke::fbinit_test]
    async fn a_service_that_ignores_create_if_absent_is_refused(fb: FacebookInit) -> Result<()> {
        let ctx = CoreContext::test_mock(fb);
        let mut bucket = StubBucket::new("bucket");
        bucket.honours_create_if_absent = false;
        let stub = bucket.serve();

        let opened = ObjectStoreBlob::open(URL, options(&stub), PutBehaviour::IfAbsent, true).await;
        let message_at_open = message(opened);
        assert!(
            message_at_open.contains("failed the write check")
                && message_at_open.contains("replaced an existing object"),
            "{message_at_open}"
        );
        assert!(
            bucket.keys().is_empty(),
            "the scratch object was left behind"
        );

        // Opened without the write check, it serves reads and refuses writes.
        let store =
            ObjectStoreBlob::open(URL, options(&stub), PutBehaviour::Overwrite, false).await?;
        bucket.insert("prefix/key", b"v");
        assert!(store.get(&ctx, "key").await?.is_some());
        for _ in 0..2 {
            let put = store.put(&ctx, "new".to_string(), value("v")).await;
            assert!(message(put).contains("replaced an existing object"));
        }
        assert_eq!(bucket.keys(), vec!["prefix/key"]);
        Ok(())
    }

    #[mononoke::fbinit_test]
    async fn a_store_that_may_only_be_read_needs_a_read_only_open(fb: FacebookInit) -> Result<()> {
        let ctx = CoreContext::test_mock(fb);
        let dir = tempfile::tempdir()?;
        let url = format!("file://{}", dir.path().display());
        let store =
            ObjectStoreBlob::open(&url, Default::default(), PutBehaviour::IfAbsent, true).await?;
        store.put(&ctx, "key".to_string(), value("v")).await?;
        drop(store);

        let set_mode = |mode: u32| {
            for sub in ["objects", "staging"] {
                let permissions = std::fs::Permissions::from_mode(mode);
                std::fs::set_permissions(dir.path().join(sub), permissions).unwrap();
            }
        };
        set_mode(0o555);
        if std::fs::write(dir.path().join("staging/unbound"), b"").is_ok() {
            // Permissions do not bind this user; nothing to show.
            set_mode(0o755);
            return Ok(());
        }
        let writable =
            ObjectStoreBlob::open(&url, Default::default(), PutBehaviour::IfAbsent, true).await;
        let read_only =
            ObjectStoreBlob::open(&url, Default::default(), PutBehaviour::IfAbsent, false).await;
        let read = match &read_only {
            Ok(store) => Some((
                stored(store, &ctx, "key").await,
                stored(store, &ctx, "missing").await,
            )),
            Err(_) => None,
        };
        set_mode(0o755);

        assert!(message(writable).contains("failed the write check"));
        read_only?;
        let (found, missing) = read.unwrap();
        assert_eq!(found?, Some(Bytes::from_static(b"v")));
        assert_eq!(missing?, None);
        Ok(())
    }

    #[mononoke::test]
    fn uploads_get_time_for_their_size() -> Result<()> {
        let store = ObjectStoreBlob::prepare(
            "memory://",
            ObjectStoreOptions {
                request_timeout: Some(Duration::from_secs(60)),
                ..Default::default()
            },
            PutBehaviour::IfAbsent,
        )?;
        let timeout = |len: usize| store.write_policy(len, true).timeout.unwrap().as_secs();
        assert_eq!(timeout(0), 60);
        assert_eq!(timeout(1024 * 1024 - 1), 60);
        assert_eq!(timeout(5 * 1024 * 1024), 65);
        assert_eq!(timeout(64 * 1024 * 1024), 124);
        // Creating may be retried after a timeout; replacing and removing not.
        assert!(store.write_policy(1, true).retry_timeouts);
        assert!(!store.write_policy(1, false).retry_timeouts);
        assert!(store.read_policy().retry_timeouts);
        Ok(())
    }

    /// A store behind `respond`, with short timeouts and the write check
    /// taken as passed.
    fn impatient_store(stub: &Stub, max_retries: u32) -> Result<ObjectStoreBlob> {
        let store = ObjectStoreBlob::prepare(
            URL,
            ObjectStoreOptions {
                request_timeout: Some(Duration::from_millis(300)),
                max_retries: Some(max_retries),
                ..options(stub)
            },
            PutBehaviour::IfAbsent,
        )?;
        store.create_if_absent_checked.set(())?;
        Ok(store)
    }

    /// A service whose answer to the first upload is lost: the upload is
    /// stored, and the answer comes after the client has stopped waiting.
    fn loses_first_answer(bucket: &StubBucket) -> Stub {
        let bucket = bucket.clone();
        let uploads = AtomicUsize::new(0);
        Stub::start(move |request| {
            let reply = bucket.respond(request);
            if request.method == "PUT" && uploads.fetch_add(1, Ordering::SeqCst) == 0 {
                reply.delayed(Duration::from_millis(1500))
            } else {
                reply
            }
        })
    }

    /// A service that the first upload reaches late: it is stored only
    /// after the client has stopped waiting and moved on.
    fn delivers_first_upload_late(bucket: &StubBucket) -> Stub {
        let bucket = bucket.clone();
        let uploads = AtomicUsize::new(0);
        Stub::start(move |request| {
            if request.method == "PUT" && uploads.fetch_add(1, Ordering::SeqCst) == 0 {
                std::thread::sleep(Duration::from_millis(1500));
            }
            bucket.respond(request)
        })
    }

    #[mononoke::fbinit_test]
    async fn a_create_whose_answer_was_lost_is_recognised_on_retry(fb: FacebookInit) -> Result<()> {
        let ctx = CoreContext::test_mock(fb);
        let put = |store: ObjectStoreBlob| {
            let ctx = ctx.clone();
            async move {
                store
                    .put_explicit(
                        &ctx,
                        "key".to_string(),
                        value("mine"),
                        PutBehaviour::IfAbsent,
                    )
                    .await
            }
        };

        // The retry is told "exists", finds its own bytes, and reports a write.
        let bucket = StubBucket::new("bucket");
        let store = impatient_store(&loses_first_answer(&bucket), 3)?;
        assert_eq!(put(store).await?, OverwriteStatus::New);
        assert_eq!(bucket.keys(), vec!["prefix/key"]);
        assert_eq!(
            ctx.perf_counters()
                .get_counter(PerfCounterType::ObjectStoreBlobRetries),
            1
        );

        // With no retry left the put fails, though the blob is stored.
        let bucket = StubBucket::new("bucket");
        let store = impatient_store(&loses_first_answer(&bucket), 0)?;
        let failed = message(put(store).await);
        assert!(failed.contains("no response within 300ms"), "{failed}");
        assert_eq!(bucket.keys(), vec!["prefix/key"]);

        // Someone else replaced the blob between the attempts: not ours.
        let bucket = StubBucket::new("bucket");
        let stub = loses_first_answer(&bucket);
        let store = impatient_store(&stub, 3)?;
        let writer = mononoke::spawn_task(put(store));
        while stub.count("PUT") == 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        bucket.insert("prefix/key", b"theirs");
        assert_eq!(writer.await??, OverwriteStatus::Prevented);
        Ok(())
    }

    #[mononoke::fbinit_test]
    async fn a_put_that_times_out_is_sent_again_only_if_it_creates(fb: FacebookInit) -> Result<()> {
        let ctx = CoreContext::test_mock(fb);
        let bucket = StubBucket::new("bucket");
        bucket.insert("prefix/there", b"v");
        let silent = {
            let bucket = bucket.clone();
            Stub::start(move |request| match request.method.as_str() {
                "PUT" | "DELETE" => bucket.respond(request).delayed(Duration::from_secs(5)),
                _ => bucket.respond(request),
            })
        };
        let store = impatient_store(&silent, 2)?;

        let create = store
            .put_explicit(&ctx, "new".to_string(), value("v"), PutBehaviour::IfAbsent)
            .await;
        assert!(message(create).contains("failed after 3 attempt(s)"));
        let replace = store
            .put_explicit(
                &ctx,
                "there".to_string(),
                value("w"),
                PutBehaviour::Overwrite,
            )
            .await;
        assert!(message(replace).contains("failed after 1 attempt(s)"));
        let remove = store.unlink(&ctx, "there").await;
        assert!(message(remove).contains("failed after 1 attempt(s)"));
        Ok(())
    }

    /// What the crate documentation says about a late first attempt.
    #[mononoke::fbinit_test]
    async fn an_attempt_that_arrives_late_still_takes_effect(fb: FacebookInit) -> Result<()> {
        let ctx = CoreContext::test_mock(fb);
        let late = Duration::from_millis(2000);

        // A replacing put fails rather than being retried: the caller knows
        // the outcome is open, and the late copy does overwrite a newer one.
        let bucket = StubBucket::new("bucket");
        let store = impatient_store(&delivers_first_upload_late(&bucket), 3)?;
        let old = store
            .put_explicit(
                &ctx,
                "key".to_string(),
                value("old"),
                PutBehaviour::Overwrite,
            )
            .await;
        assert!(message(old).contains("failed after 1 attempt(s)"));
        store
            .put_explicit(
                &ctx,
                "key".to_string(),
                value("new"),
                PutBehaviour::Overwrite,
            )
            .await?;
        assert_eq!(
            stored(&store, &ctx, "key").await?,
            Some(Bytes::from_static(b"new"))
        );
        tokio::time::sleep(late).await;
        assert_eq!(
            stored(&store, &ctx, "key").await?,
            Some(Bytes::from_static(b"old"))
        );

        // A creating put is retried and succeeds; if the key is unlinked
        // before the late copy arrives, the late copy brings it back.
        let bucket = StubBucket::new("bucket");
        let store = impatient_store(&delivers_first_upload_late(&bucket), 3)?;
        let created = store
            .put_explicit(
                &ctx,
                "key".to_string(),
                value("blob"),
                PutBehaviour::IfAbsent,
            )
            .await?;
        assert_eq!(created, OverwriteStatus::New);
        store.unlink(&ctx, "key").await?;
        assert!(!present(&store, &ctx, "key").await?);
        tokio::time::sleep(late).await;
        assert!(present(&store, &ctx, "key").await?);
        Ok(())
    }

    #[mononoke::fbinit_test]
    async fn a_put_dropped_by_its_caller_frees_its_slot(fb: FacebookInit) -> Result<()> {
        let ctx = CoreContext::test_mock(fb);
        let bucket = StubBucket::new("bucket");
        let slow = {
            let bucket = bucket.clone();
            Stub::start(move |request| match request.method.as_str() {
                "PUT" => bucket.respond(request).delayed(Duration::from_secs(5)),
                _ => bucket.respond(request),
            })
        };
        let store = ObjectStoreBlob::prepare(
            URL,
            ObjectStoreOptions {
                num_concurrent_operations: Some(1),
                ..options(&slow)
            },
            PutBehaviour::IfAbsent,
        )?;
        store.create_if_absent_checked.set(())?;

        let put = store.put(&ctx, "key".to_string(), value("v"));
        assert!(
            tokio::time::timeout(Duration::from_millis(300), put)
                .await
                .is_err()
        );
        let begin = Instant::now();
        store.is_present(&ctx, "other").await?;
        assert!(
            begin.elapsed() < Duration::from_secs(2),
            "the next request waited {:?} for the abandoned one",
            begin.elapsed()
        );
        Ok(())
    }
}
