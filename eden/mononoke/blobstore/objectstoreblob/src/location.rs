/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

use std::path::PathBuf;
use std::time::Duration;

use anyhow::Result;
use anyhow::bail;

/// Where the objects live, parsed from a URL.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Location {
    /// `gs://bucket/prefix`
    Gs { bucket: String, prefix: String },
    /// `s3://bucket/prefix`
    S3 { bucket: String, prefix: String },
    /// `file:///absolute/directory`
    File { path: PathBuf },
    /// `memory://name`. Stores opened with the same non-empty name share
    /// their contents within a process; `memory://` is private to its opener.
    Memory { name: String },
}

impl Location {
    pub fn parse(url: &str) -> Result<Self> {
        let Some((scheme, rest)) = url.split_once("://") else {
            bail!("object store URL {url:?} is not of the form scheme://location");
        };
        if rest.contains(['?', '#']) {
            bail!("object store URL {url:?} must not have a query or fragment");
        }
        match scheme {
            "gs" | "s3" => {
                let (bucket, prefix) = rest.split_once('/').unwrap_or((rest, ""));
                if bucket.is_empty() {
                    bail!("object store URL {url:?} has no bucket");
                }
                let bucket = bucket.to_string();
                let prefix = prefix.trim_matches('/').to_string();
                if prefix.split('/').any(|part| part == "." || part == "..") {
                    bail!("object store URL {url:?} has a relative path segment");
                }
                Ok(if scheme == "gs" {
                    Location::Gs { bucket, prefix }
                } else {
                    Location::S3 { bucket, prefix }
                })
            }
            "file" => {
                if !rest.starts_with('/') {
                    bail!("object store URL {url:?} must name an absolute path: file:///path");
                }
                Ok(Location::File {
                    path: PathBuf::from(rest),
                })
            }
            "memory" => Ok(Location::Memory {
                name: rest.trim_matches('/').to_string(),
            }),
            _ => bail!(
                "object store URL {url:?} has an unsupported scheme, expected gs, s3, file or memory"
            ),
        }
    }

    pub fn scheme(&self) -> &'static str {
        match self {
            Location::Gs { .. } => "gs",
            Location::S3 { .. } => "s3",
            Location::File { .. } => "file",
            Location::Memory { .. } => "memory",
        }
    }

    /// True if the objects live on this machine or in this process.
    pub fn is_local(&self) -> bool {
        matches!(self, Location::File { .. } | Location::Memory { .. })
    }

    /// Name used in counters: the scheme, and the bucket where there is one.
    pub fn counter_name(&self) -> String {
        match self {
            Location::Gs { bucket, .. } | Location::S3 { bucket, .. } => {
                format!("{}.{}", self.scheme(), bucket)
            }
            Location::File { .. } | Location::Memory { .. } => self.scheme().to_string(),
        }
    }
}

/// Options that mean the same for every kind of store.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct ObjectStoreOptions {
    /// Endpoint to talk to instead of the store's default one, for emulators
    /// and compatible services.
    pub endpoint: Option<String>,
    /// Region of the bucket, for stores that sign requests per region.
    pub region: Option<String>,
    /// Send unsigned requests and do not look for credentials.
    pub anonymous: bool,
    /// Maximum number of requests in flight. Unlimited if `None`.
    pub num_concurrent_operations: Option<usize>,
    /// Time allowed for one attempt of one request.
    pub request_timeout: Option<Duration>,
    /// How many times a failed request is retried.
    pub max_retries: Option<u32>,
    /// Number of object names requested per listing page.
    pub list_page_size: Option<usize>,
}

impl ObjectStoreOptions {
    pub const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(60);
    pub const DEFAULT_MAX_RETRIES: u32 = 3;
    pub const DEFAULT_LIST_PAGE_SIZE: usize = 1000;

    pub fn request_timeout(&self) -> Duration {
        self.request_timeout
            .unwrap_or(Self::DEFAULT_REQUEST_TIMEOUT)
    }

    pub fn max_retries(&self) -> u32 {
        self.max_retries.unwrap_or(Self::DEFAULT_MAX_RETRIES)
    }

    pub fn list_page_size(&self) -> usize {
        self.list_page_size
            .unwrap_or(Self::DEFAULT_LIST_PAGE_SIZE)
            .max(1)
    }
}

#[cfg(test)]
mod tests {
    use mononoke_macros::mononoke;

    use super::*;

    #[mononoke::test]
    fn parse_buckets() {
        assert_eq!(
            Location::parse("gs://bucket/some/prefix/").unwrap(),
            Location::Gs {
                bucket: "bucket".to_string(),
                prefix: "some/prefix".to_string(),
            }
        );
        assert_eq!(
            Location::parse("s3://bucket").unwrap(),
            Location::S3 {
                bucket: "bucket".to_string(),
                prefix: String::new(),
            }
        );
        assert_eq!(
            Location::parse("s3://my.bucket-1/p")
                .unwrap()
                .counter_name(),
            "s3.my.bucket-1"
        );
    }

    #[mononoke::test]
    fn parse_local() {
        assert_eq!(
            Location::parse("file:///var/lib/blobs").unwrap(),
            Location::File {
                path: PathBuf::from("/var/lib/blobs"),
            }
        );
        assert_eq!(
            Location::parse("memory://").unwrap(),
            Location::Memory {
                name: String::new(),
            }
        );
        assert_eq!(
            Location::parse("memory://shared").unwrap(),
            Location::Memory {
                name: "shared".to_string(),
            }
        );
        assert!(Location::parse("file:///x").unwrap().is_local());
        assert!(!Location::parse("gs://b").unwrap().is_local());
    }

    #[mononoke::test]
    fn parse_rejects() {
        for url in [
            "bucket/prefix",
            "gs:///prefix",
            "s3://",
            "gs://bucket/a/../b",
            "s3://bucket/prefix?versionId=1",
            "file://relative/path",
            "ftp://host/path",
            "GS://bucket",
        ] {
            assert!(Location::parse(url).is_err(), "{url} should be rejected");
        }
    }
}
