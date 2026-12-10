/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

//! The only module that talks to the object-store client library.

use std::collections::HashMap;
use std::path::Path;
use std::path::PathBuf;
use std::sync::LazyLock;
use std::sync::Mutex;
use std::time::Duration;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;

use anyhow::Context;
use anyhow::Error;
use anyhow::Result;
use anyhow::anyhow;
use anyhow::bail;
use bytes::Bytes;
use bytes::BytesMut;
use futures::TryStreamExt;
use opendal::ErrorKind;
use opendal::Operator;

use crate::location::Location;
use crate::location::ObjectStoreOptions;

/// Directories under a `file://` location: objects, and files being written.
const FILE_OBJECTS_DIR: &str = "objects";
const FILE_STAGING_DIR: &str = "staging";

/// Where the file blobstore keeps its `blob-<key>` files. A directory that
/// has those is not an object store.
const FILEBLOB_DIR: &str = "blobs";
const FILEBLOB_PREFIX: &str = "blob-";

/// Time allowed for opening a connection to a remote store.
const CONNECT_TIMEOUT: &str = "10s";

static MEMORY_STORES: LazyLock<Mutex<HashMap<String, Operator>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FailureKind {
    /// Sending the request again will not help.
    Permanent,
    /// The request may succeed if sent again.
    Transient,
    /// No answer came in time. The store may still act on the request.
    TimedOut,
}

#[derive(Debug)]
pub(crate) struct ClientError {
    pub kind: FailureKind,
    pub error: Error,
}

impl From<opendal::Error> for ClientError {
    fn from(error: opendal::Error) -> Self {
        let kind = if error.is_temporary() {
            FailureKind::Transient
        } else {
            FailureKind::Permanent
        };
        Self {
            kind,
            error: Error::from(error),
        }
    }
}

pub(crate) struct Object {
    pub bytes: Bytes,
    /// Modification time in seconds since the epoch, where the store has one.
    pub mtime: Option<i64>,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum PutOutcome {
    Written,
    /// A create-only put found an object already there and left it alone.
    AlreadyExists,
}

pub(crate) struct ListPage {
    pub names: Vec<String>,
    /// There may be more names after the last one returned.
    pub truncated: bool,
}

#[derive(Clone)]
pub(crate) struct ObjectClient {
    operator: Operator,
    /// Listing is in name order, so it can be resumed after a name.
    ordered_listing: bool,
    /// Reads do not report a modification time; ask for it separately.
    stat_for_mtime: bool,
    /// The directory holding the objects of a `file://` location.
    objects_dir: Option<PathBuf>,
}

fn root_of(prefix: &str) -> String {
    format!("/{prefix}")
}

fn utf8(path: &Path) -> Result<&str> {
    path.to_str()
        .with_context(|| format!("path {} is not valid UTF-8", path.display()))
}

fn seconds(time: opendal::raw::Timestamp) -> Option<i64> {
    let since_epoch = SystemTime::from(time).duration_since(UNIX_EPOCH).ok()?;
    i64::try_from(since_epoch.as_secs()).ok()
}

fn not_found(error: &opendal::Error) -> bool {
    error.kind() == ErrorKind::NotFound
}

/// Refuse a directory that the file blobstore has written to: every key in
/// it would read as absent.
fn refuse_fileblob_directory(path: &Path) -> Result<()> {
    let Ok(entries) = std::fs::read_dir(path.join(FILEBLOB_DIR)) else {
        return Ok(());
    };
    for entry in entries.flatten() {
        if entry
            .file_name()
            .to_string_lossy()
            .starts_with(FILEBLOB_PREFIX)
        {
            bail!(
                "{} holds a file blobstore ({FILEBLOB_DIR}/{FILEBLOB_PREFIX}...), which an object store cannot read",
                path.display()
            );
        }
    }
    Ok(())
}

impl ObjectClient {
    pub fn new(location: &Location, options: &ObjectStoreOptions) -> Result<Self> {
        // Makes the services and the HTTP context known to `via_iter`.
        opendal::install_default();

        let setting = |name: &str, value: &str| (name.to_string(), value.to_string());
        // Options for a store reached over HTTP. Naming a connect timeout
        // also gives the store a connection pool of its own.
        let remote = |bucket: &str, prefix: &str| {
            let mut settings = vec![
                setting("bucket", bucket),
                setting("root", &root_of(prefix)),
                setting("context.http.connect_timeout", CONNECT_TIMEOUT),
            ];
            if let Some(endpoint) = &options.endpoint {
                settings.push(setting("endpoint", endpoint));
            }
            if options.anonymous {
                settings.push(setting("skip_signature", "true"));
                settings.push(setting("disable_config_load", "true"));
            }
            settings
        };

        let mut objects_dir = None;
        let (operator, ordered_listing, stat_for_mtime) = match location {
            Location::Gs { bucket, prefix } => {
                let mut settings = remote(bucket, prefix);
                if options.anonymous {
                    settings.push(setting("disable_vm_metadata", "true"));
                }
                (Operator::via_iter("gcs", settings)?, true, false)
            }
            Location::S3 { bucket, prefix } => {
                let mut settings = remote(bucket, prefix);
                if let Some(region) = &options.region {
                    settings.push(setting("region", region));
                }
                if options.anonymous {
                    settings.push(setting("disable_ec2_metadata", "true"));
                }
                (Operator::via_iter("s3", settings)?, true, false)
            }
            Location::File { path } => {
                refuse_fileblob_directory(path)?;
                let objects = path.join(FILE_OBJECTS_DIR);
                let staging = path.join(FILE_STAGING_DIR);
                for dir in [&objects, &staging] {
                    std::fs::create_dir_all(dir)
                        .with_context(|| format!("creating {}", dir.display()))?;
                }
                // Staged writes: a reader never sees a partial object, and
                // create-only puts are a no-replace rename.
                let settings = vec![
                    setting("root", utf8(&objects)?),
                    setting("atomic_write_dir", utf8(&staging)?),
                ];
                let operator = Operator::via_iter("fs", settings)?;
                objects_dir = Some(objects);
                (operator, false, true)
            }
            Location::Memory { name } => {
                let open = || Operator::via_iter("memory", Vec::new());
                let operator = if name.is_empty() {
                    open()?
                } else {
                    let mut stores = MEMORY_STORES.lock().expect("lock poisoned");
                    match stores.get(name) {
                        Some(operator) => operator.clone(),
                        None => {
                            let operator = open()?;
                            stores.insert(name.clone(), operator.clone());
                            operator
                        }
                    }
                };
                (operator, true, false)
            }
        };
        Ok(Self {
            operator,
            ordered_listing,
            stat_for_mtime,
            objects_dir,
        })
    }

    /// Ask the store for something that only succeeds if the place the
    /// objects live in exists and may be read: one name of a listing.
    pub async fn check_reachable(&self) -> Result<(), ClientError> {
        if let Some(dir) = &self.objects_dir {
            // Listing a directory reads all of it; its presence is enough.
            return match std::fs::metadata(dir) {
                Ok(metadata) if metadata.is_dir() => Ok(()),
                Ok(_) => Err(ClientError {
                    kind: FailureKind::Permanent,
                    error: anyhow!("{} is not a directory", dir.display()),
                }),
                Err(error) => Err(ClientError {
                    kind: FailureKind::Permanent,
                    error: Error::from(error).context(format!("reading {}", dir.display())),
                }),
            };
        }
        if self.ordered_listing {
            let mut lister = self
                .operator
                .lister_with("/")
                .recursive(true)
                .limit(1)
                .await?;
            lister.try_next().await?;
        }
        Ok(())
    }

    /// Store `value` under `name`. With `create_only` the write only happens
    /// if no object has that name, decided atomically by the store.
    ///
    /// `retried` says that an earlier attempt of this same put may have
    /// reached the store without its answer being seen. A create-only put
    /// then counts as written if the object is there with exactly `value`.
    pub async fn put(
        &self,
        name: &str,
        value: Bytes,
        create_only: bool,
        retried: bool,
    ) -> Result<PutOutcome, ClientError> {
        let result = self
            .operator
            .write_with(name, value.clone())
            .if_not_exists(create_only)
            .await;
        match result {
            Ok(_) => Ok(PutOutcome::Written),
            Err(error)
                if create_only
                    && matches!(
                        error.kind(),
                        ErrorKind::ConditionNotMatch | ErrorKind::AlreadyExists
                    ) =>
            {
                if retried && self.holds(name, &value).await? {
                    return Ok(PutOutcome::Written);
                }
                Ok(PutOutcome::AlreadyExists)
            }
            Err(error) => Err(error.into()),
        }
    }

    /// True if the object `name` is exactly `value`. Only an object of the
    /// right size is downloaded.
    async fn holds(&self, name: &str, value: &Bytes) -> Result<bool, ClientError> {
        match self.operator.stat(name).await {
            Ok(metadata) if metadata.content_length() != value.len() as u64 => return Ok(false),
            Ok(_) => {}
            Err(error) if not_found(&error) => return Ok(false),
            Err(error) => return Err(error.into()),
        }
        let object = self.get(name, Duration::MAX).await?;
        Ok(object.is_some_and(|object| object.bytes == *value))
    }

    /// Read the object `name`. The read fails as timed out if the store goes
    /// `idle` without sending more of it, however large the object is.
    pub async fn get(&self, name: &str, idle: Duration) -> Result<Option<Object>, ClientError> {
        async fn within<T>(
            idle: Duration,
            step: impl Future<Output = opendal::Result<T>>,
        ) -> Result<Option<T>, ClientError> {
            match tokio::time::timeout(idle, step).await {
                Ok(Ok(value)) => Ok(Some(value)),
                Ok(Err(error)) if not_found(&error) => Ok(None),
                Ok(Err(error)) => Err(error.into()),
                Err(_) => Err(ClientError {
                    kind: FailureKind::TimedOut,
                    error: anyhow!("no data from the store for {idle:?}"),
                }),
            }
        }

        let Some(reader) = within(idle, self.operator.reader(name)).await? else {
            return Ok(None);
        };
        let Some(mut pieces) = within(idle, reader.clone().into_stream(..)).await? else {
            return Ok(None);
        };
        // One piece is returned as it came; more are gathered into one
        // buffer as they arrive, so the object is never held twice over.
        let mut first: Option<Bytes> = None;
        let mut gathered: Option<BytesMut> = None;
        loop {
            let Some(next) = within(idle, pieces.try_next()).await? else {
                return Ok(None);
            };
            let Some(buffer) = next else {
                break;
            };
            for piece in buffer {
                match (&mut gathered, first.take()) {
                    (Some(gathered), _) => gathered.extend_from_slice(&piece),
                    (None, None) => first = Some(piece),
                    (None, Some(earlier)) => {
                        let expected = reader
                            .metadata()
                            .map_or(0, |metadata| metadata.content_length() as usize);
                        let mut buffer =
                            BytesMut::with_capacity(expected.max(earlier.len() + piece.len()));
                        buffer.extend_from_slice(&earlier);
                        buffer.extend_from_slice(&piece);
                        gathered = Some(buffer);
                    }
                }
            }
        }
        let bytes = match gathered {
            Some(gathered) => gathered.freeze(),
            None => first.unwrap_or_default(),
        };
        let mut mtime = reader
            .metadata()
            .and_then(|metadata| metadata.last_modified())
            .and_then(seconds);
        if mtime.is_none() && self.stat_for_mtime {
            // Best effort: the object may have been removed since the read.
            if let Ok(metadata) = self.operator.stat(name).await {
                mtime = metadata.last_modified().and_then(seconds);
            }
        }
        Ok(Some(Object { bytes, mtime }))
    }

    pub async fn exists(&self, name: &str) -> Result<bool, ClientError> {
        match self.operator.stat(name).await {
            Ok(_) => Ok(true),
            Err(error) if not_found(&error) => Ok(false),
            Err(error) => Err(error.into()),
        }
    }

    /// Remove `name`. Succeeds whether or not the object existed.
    pub async fn delete(&self, name: &str) -> Result<(), ClientError> {
        Ok(self.operator.delete(name).await?)
    }

    /// Up to `limit` object names starting with `prefix`, after `after` in
    /// name order. Stores without ordered listing ignore `after` and `limit`
    /// and return every name at once.
    pub async fn list(
        &self,
        prefix: &str,
        after: Option<&str>,
        limit: usize,
    ) -> Result<ListPage, ClientError> {
        let path = if prefix.is_empty() { "/" } else { prefix };

        if !self.ordered_listing {
            let entries = self.operator.list_with(path).recursive(true).await?;
            let names = entries
                .into_iter()
                .filter(|entry| entry.metadata().is_file())
                .map(|entry| entry.path().to_string())
                .collect();
            return Ok(ListPage {
                names,
                truncated: false,
            });
        }

        let mut request = self.operator.lister_with(path).recursive(true).limit(limit);
        if let Some(after) = after {
            request = request.start_after(after);
        }
        let mut lister = request.await?;
        let mut names = Vec::new();
        while names.len() < limit {
            let Some(entry) = lister.try_next().await? else {
                return Ok(ListPage {
                    names,
                    truncated: false,
                });
            };
            if !entry.metadata().is_file() {
                continue;
            }
            // Some stores treat the starting point as inclusive.
            if after.is_some_and(|after| entry.path() <= after) {
                continue;
            }
            names.push(entry.path().to_string());
        }
        Ok(ListPage {
            names,
            truncated: true,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use mononoke_macros::mononoke;

    use super::*;
    use crate::stub::Reply;
    use crate::stub::Stub;
    use crate::stub::StubBucket;

    const IDLE: Duration = Duration::from_secs(30);

    fn check<T>(result: Result<T, ClientError>) -> Result<T> {
        result.map_err(|e| e.error)
    }

    async fn exercise(client: ObjectClient) -> Result<()> {
        assert!(check(client.get("missing", IDLE).await)?.is_none());
        assert!(!check(client.exists("missing").await)?);
        check(client.delete("missing").await)?;

        let one = Bytes::from_static(b"one");
        let two = Bytes::from_static(b"two");
        assert_eq!(
            check(client.put("name", one.clone(), true, false).await)?,
            PutOutcome::Written
        );
        assert_eq!(
            check(client.put("name", two.clone(), true, false).await)?,
            PutOutcome::AlreadyExists
        );
        assert_eq!(check(client.get("name", IDLE).await)?.unwrap().bytes, one);
        assert_eq!(
            check(client.put("name", two.clone(), false, false).await)?,
            PutOutcome::Written
        );
        assert_eq!(check(client.get("name", IDLE).await)?.unwrap().bytes, two);
        assert!(check(client.exists("name").await)?);
        check(client.delete("name").await)?;
        assert!(!check(client.exists("name").await)?);
        assert_eq!(
            check(client.put("name", one.clone(), true, false).await)?,
            PutOutcome::Written
        );
        check(client.delete("name").await)?;

        // A retried create-only put recognises its own earlier write, and
        // nobody else's.
        assert_eq!(
            check(client.put("retried", one.clone(), true, false).await)?,
            PutOutcome::Written
        );
        assert_eq!(
            check(client.put("retried", one.clone(), true, true).await)?,
            PutOutcome::Written
        );
        assert_eq!(
            check(client.put("retried", two.clone(), true, true).await)?,
            PutOutcome::AlreadyExists
        );
        assert_eq!(
            check(client.get("retried", IDLE).await)?.unwrap().bytes,
            one
        );
        check(client.delete("retried").await)?;

        let expected: BTreeSet<String> = (0..25).map(|i| format!("list.{i:02}")).collect();
        for name in &expected {
            check(client.put(name, one.clone(), true, false).await)?;
        }
        check(client.put("other", one.clone(), true, false).await)?;

        let mut listed = BTreeSet::new();
        let mut after: Option<String> = None;
        let mut pages = 0;
        loop {
            let page = check(client.list("list.", after.as_deref(), 10).await)?;
            pages += 1;
            for name in &page.names {
                assert!(listed.insert(name.clone()), "{name} listed twice");
            }
            if !page.truncated {
                break;
            }
            after = page.names.last().cloned();
            assert!(after.is_some(), "a truncated page must not be empty");
        }
        assert_eq!(listed, expected);
        if client.ordered_listing {
            assert!(pages >= 3, "25 names in pages of 10, got {pages} pages");
        }

        let everything = check(client.list("", None, 1000).await)?;
        assert_eq!(everything.names.len(), 26);
        assert!(!everything.truncated);
        Ok(())
    }

    fn remote(scheme: &str, stub: &Stub) -> ObjectClient {
        let options = ObjectStoreOptions {
            endpoint: Some(stub.endpoint()),
            region: (scheme == "s3").then(|| "us-east-1".to_string()),
            anonymous: true,
            ..Default::default()
        };
        let location = Location::parse(&format!("{scheme}://bucket/prefix")).unwrap();
        ObjectClient::new(&location, &options).unwrap()
    }

    #[mononoke::test]
    async fn over_http() -> Result<()> {
        let bucket = StubBucket::new("bucket");
        exercise(remote("s3", &bucket.serve())).await?;
        // Objects live under the prefix.
        assert!(bucket.keys().iter().all(|key| key.starts_with("prefix/")));
        Ok(())
    }

    #[mononoke::test]
    async fn anonymous_requests_go_to_the_endpoint_unsigned() -> Result<()> {
        for scheme in ["s3", "gs"] {
            let stub = Stub::start(|_| Reply::status(404));
            let client = remote(scheme, &stub);
            assert!(check(client.get("name", IDLE).await)?.is_none(), "{scheme}");
            let requests = stub.requests();
            assert_eq!(requests.len(), 1, "{scheme}");
            assert_eq!(requests[0].header("authorization"), None, "{scheme}");
            assert!(!requests[0].target.contains("ignature"), "{scheme}");
        }
        Ok(())
    }

    #[mononoke::test]
    async fn each_store_has_its_own_connections() -> Result<()> {
        let stub = Stub::start(|_| Reply::status(404));
        let (one, two) = (remote("s3", &stub), remote("s3", &stub));
        assert!(!check(one.exists("name").await)?);
        assert_eq!(stub.connections(), 1);
        // A second store does not borrow the first one's connection ...
        assert!(!check(two.exists("name").await)?);
        assert_eq!(stub.connections(), 2);
        // ... and each keeps its own for its next request.
        assert!(!check(one.exists("name").await)?);
        assert!(!check(two.exists("name").await)?);
        assert_eq!(stub.connections(), 2);
        Ok(())
    }

    #[mononoke::test]
    async fn a_download_may_be_slow_but_must_not_stall() -> Result<()> {
        let body: Vec<u8> = (0..600_000).map(|i| (i % 251) as u8).collect();
        let idle = Duration::from_millis(400);

        // Six pieces 150 ms apart take longer than `idle` in all, but data
        // keeps coming.
        let reply = Reply::status(200)
            .body(body.clone())
            .dripped(100_000, Duration::from_millis(150));
        let steady = Stub::start(move |_| reply.clone());
        let begin = std::time::Instant::now();
        let object = check(remote("s3", &steady).get("name", idle).await)?.unwrap();
        assert!(begin.elapsed() > idle);
        assert!(object.bytes == body, "the pieces were not put together");

        let reply = Reply::status(200)
            .body(body)
            .dripped(300_000, Duration::from_millis(1500));
        let stalled = Stub::start(move |_| reply.clone());
        let Err(error) = remote("s3", &stalled).get("name", idle).await else {
            panic!("a stalled download finished");
        };
        assert_eq!(error.kind, FailureKind::TimedOut, "{:#}", error.error);
        Ok(())
    }

    #[mononoke::test]
    async fn a_retried_create_compares_sizes_before_contents() -> Result<()> {
        let bucket = StubBucket::new("bucket");
        let stub = bucket.serve();
        let client = remote("s3", &stub);
        bucket.insert("prefix/name", b"theirs");
        let retried_put = |value: &'static [u8]| {
            let client = client.clone();
            async move {
                check(
                    client
                        .put("name", Bytes::from_static(value), true, true)
                        .await,
                )
            }
        };

        // Another size is told apart without a download.
        assert_eq!(retried_put(b"mine").await?, PutOutcome::AlreadyExists);
        assert_eq!(stub.count("GET"), 0);
        // The same size has to be read.
        assert_eq!(retried_put(b"theirz").await?, PutOutcome::AlreadyExists);
        assert_eq!(stub.count("GET"), 1);
        assert_eq!(retried_put(b"theirs").await?, PutOutcome::Written);
        Ok(())
    }

    #[mononoke::test]
    fn a_file_blobstore_directory_is_refused() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let location = Location::parse(&format!("file://{}", utf8(dir.path())?))?;
        let options = ObjectStoreOptions::default();

        // An empty `blobs` directory is not a file blobstore.
        std::fs::create_dir(dir.path().join(FILEBLOB_DIR))?;
        ObjectClient::new(&location, &options)?;

        let blob = dir.path().join(FILEBLOB_DIR).join("blob-repo0000.key");
        std::fs::write(blob, b"value")?;
        let Err(error) = ObjectClient::new(&location, &options) else {
            panic!("a file blobstore directory was accepted");
        };
        assert!(
            format!("{error:#}").contains("holds a file blobstore"),
            "{error:#}"
        );
        Ok(())
    }

    #[mononoke::test]
    async fn memory() -> Result<()> {
        let client = ObjectClient::new(
            &Location::parse("memory://")?,
            &ObjectStoreOptions::default(),
        )?;
        exercise(client).await
    }

    #[mononoke::test]
    async fn memory_stores_are_shared_by_name() -> Result<()> {
        let options = ObjectStoreOptions::default();
        let name = format!("memory://client-test-{}", std::process::id());
        let a = ObjectClient::new(&Location::parse(&name)?, &options)?;
        let b = ObjectClient::new(&Location::parse(&name)?, &options)?;
        let private = ObjectClient::new(&Location::parse("memory://")?, &options)?;
        check(a.put("k", Bytes::from_static(b"v"), true, false).await)?;
        assert!(check(b.exists("k").await)?);
        assert!(!check(private.exists("k").await)?);
        Ok(())
    }

    #[mononoke::test]
    async fn file() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let url = format!("file://{}", utf8(dir.path())?);
        let client = ObjectClient::new(&Location::parse(&url)?, &ObjectStoreOptions::default())?;
        exercise(client.clone()).await?;

        // Objects are plain files named after the object; nothing is left
        // behind in the staging directory.
        check(
            client
                .put("visible", Bytes::from_static(b"v"), true, false)
                .await,
        )?;
        assert!(dir.path().join(FILE_OBJECTS_DIR).join("visible").is_file());
        assert_eq!(
            std::fs::read_dir(dir.path().join(FILE_STAGING_DIR))?.count(),
            0
        );
        let object = check(client.get("visible", IDLE).await)?.unwrap();
        assert!(object.mtime.is_some());
        Ok(())
    }
}
