/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

//! The only module that talks to the object-store client library.

use std::collections::HashMap;
use std::path::Path;
use std::sync::LazyLock;
use std::sync::Mutex;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;

use anyhow::Context;
use anyhow::Error;
use anyhow::Result;
use bytes::Bytes;
use futures::TryStreamExt;
use opendal::ErrorKind;
use opendal::Operator;

use crate::location::Location;
use crate::location::ObjectStoreOptions;

/// Directories under a `file://` location: objects, and files being written.
const FILE_OBJECTS_DIR: &str = "blobs";
const FILE_STAGING_DIR: &str = "staging";

/// Time allowed for opening a connection to a remote store.
const CONNECT_TIMEOUT: &str = "10s";

static MEMORY_STORES: LazyLock<Mutex<HashMap<String, Operator>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

#[derive(Debug)]
pub(crate) struct ClientError {
    /// The request may succeed if sent again.
    pub retryable: bool,
    pub error: Error,
}

impl From<opendal::Error> for ClientError {
    fn from(error: opendal::Error) -> Self {
        Self {
            retryable: error.is_temporary(),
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
                (Operator::via_iter("fs", settings)?, false, true)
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
        })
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
                if retried
                    && let Some(object) = self.get(name).await?
                    && object.bytes == value
                {
                    return Ok(PutOutcome::Written);
                }
                Ok(PutOutcome::AlreadyExists)
            }
            Err(error) => Err(error.into()),
        }
    }

    pub async fn get(&self, name: &str) -> Result<Option<Object>, ClientError> {
        let reader = match self.operator.reader(name).await {
            Ok(reader) => reader,
            Err(error) if not_found(&error) => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        let bytes = match reader.read(..).await {
            Ok(buffer) => buffer.to_bytes(),
            Err(error) if not_found(&error) => return Ok(None),
            Err(error) => return Err(error.into()),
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

    fn check<T>(result: Result<T, ClientError>) -> Result<T> {
        result.map_err(|e| e.error)
    }

    async fn exercise(client: ObjectClient) -> Result<()> {
        assert!(check(client.get("missing").await)?.is_none());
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
        assert_eq!(check(client.get("name").await)?.unwrap().bytes, one);
        assert_eq!(
            check(client.put("name", two.clone(), false, false).await)?,
            PutOutcome::Written
        );
        assert_eq!(check(client.get("name").await)?.unwrap().bytes, two);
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
        assert_eq!(check(client.get("retried").await)?.unwrap().bytes, one);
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
        let object = check(client.get("visible").await)?.unwrap();
        assert!(object.mtime.is_some());
        Ok(())
    }
}
