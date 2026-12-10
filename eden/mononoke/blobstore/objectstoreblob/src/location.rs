/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

use std::fmt;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::Result;
use anyhow::bail;
use url::Url;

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

/// A bucket, a part of a prefix or the name of a memory store: letters,
/// digits, `.`, `_` and `-`, and not a relative path segment.
fn is_name(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

const NAME_RULE: &str = "letters, digits, '.', '_' and '-'";

impl Location {
    /// Parse a store URL. Nothing in an error repeats what precedes an `@`,
    /// in case credentials were put there.
    pub fn parse(url: &str) -> Result<Self> {
        let Some((scheme, rest)) = url.split_once("://") else {
            bail!("object store URL {url:?} is not of the form scheme://location");
        };
        if matches!(scheme, "gs" | "s3") && rest.contains('@') {
            bail!(
                "a {scheme}:// object store URL must not contain '@': credentials are never part of the configuration"
            );
        }
        if rest.contains(['?', '#']) {
            bail!("object store URL {url:?} must not have a query or fragment");
        }
        if url.chars().any(|c| c.is_control()) {
            bail!("object store URL {url:?} contains a control character");
        }
        match scheme {
            "gs" | "s3" => {
                let (bucket, prefix) = rest.split_once('/').unwrap_or((rest, ""));
                if !is_name(bucket) {
                    bail!("object store URL {url:?}: the bucket must be made of {NAME_RULE}");
                }
                let prefix = prefix.trim_matches('/');
                if !prefix.is_empty() && !prefix.split('/').all(is_name) {
                    bail!(
                        "object store URL {url:?}: each part of the prefix must be made of {NAME_RULE}"
                    );
                }
                let (bucket, prefix) = (bucket.to_string(), prefix.to_string());
                Ok(if scheme == "gs" {
                    Location::Gs { bucket, prefix }
                } else {
                    Location::S3 { bucket, prefix }
                })
            }
            "file" => {
                let path = rest.trim_end_matches('/');
                if !path.starts_with('/') {
                    bail!(
                        "object store URL {url:?} must name an absolute directory: file:///directory"
                    );
                }
                if path
                    .split('/')
                    .skip(1)
                    .any(|part| part.is_empty() || part == "." || part == "..")
                {
                    bail!("object store URL {url:?} has an empty or relative path segment");
                }
                Ok(Location::File {
                    path: PathBuf::from(path),
                })
            }
            "memory" => {
                let name = rest.trim_matches('/');
                if !name.is_empty() && !is_name(name) {
                    bail!(
                        "object store URL {url:?}: the name of a memory store must be made of {NAME_RULE}"
                    );
                }
                Ok(Location::Memory {
                    name: name.to_string(),
                })
            }
            _ => bail!(
                "object store URL has the unsupported scheme {scheme:?}, expected gs, s3, file or memory"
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

impl fmt::Display for Location {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let scheme = self.scheme();
        match self {
            Location::Gs { bucket, prefix } | Location::S3 { bucket, prefix } => {
                write!(f, "{scheme}://{bucket}/{prefix}")
            }
            Location::File { path } => write!(f, "{scheme}://{}", path.display()),
            Location::Memory { name } => write!(f, "{scheme}://{name}"),
        }
    }
}

/// Options that mean the same for every kind of store.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct ObjectStoreOptions {
    /// Endpoint to talk to instead of the store's default one, for emulators
    /// and compatible services. An `http://` or `https://` URL.
    pub endpoint: Option<String>,
    /// Region of the bucket, for `s3://` stores.
    pub region: Option<String>,
    /// Send unsigned requests and do not look for credentials.
    pub anonymous: bool,
    /// Maximum number of requests in flight.
    pub num_concurrent_operations: Option<usize>,
    /// Time allowed for one attempt of one request. An upload gets one more
    /// second per MiB; a download may take as long as it likes, provided the
    /// wait for the next piece of data never exceeds this.
    pub request_timeout: Option<Duration>,
    /// How many times a failed request is retried.
    pub max_retries: Option<u32>,
    /// Number of object names requested per listing page.
    pub list_page_size: Option<usize>,
    /// How long a request may wait for one of the `num_concurrent_operations`
    /// slots before it fails.
    pub queue_timeout: Option<Duration>,
}

impl ObjectStoreOptions {
    pub const DEFAULT_CONCURRENT_OPERATIONS: usize = 100;
    pub const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(60);
    pub const DEFAULT_MAX_RETRIES: u32 = 3;
    pub const DEFAULT_LIST_PAGE_SIZE: usize = 1000;
    pub const DEFAULT_QUEUE_TIMEOUT: Duration = Duration::from_secs(300);

    pub fn num_concurrent_operations(&self) -> usize {
        self.num_concurrent_operations
            .unwrap_or(Self::DEFAULT_CONCURRENT_OPERATIONS)
    }

    pub fn request_timeout(&self) -> Duration {
        self.request_timeout
            .unwrap_or(Self::DEFAULT_REQUEST_TIMEOUT)
    }

    pub fn max_retries(&self) -> u32 {
        self.max_retries.unwrap_or(Self::DEFAULT_MAX_RETRIES)
    }

    pub fn list_page_size(&self) -> usize {
        self.list_page_size.unwrap_or(Self::DEFAULT_LIST_PAGE_SIZE)
    }

    pub fn queue_timeout(&self) -> Duration {
        self.queue_timeout.unwrap_or(Self::DEFAULT_QUEUE_TIMEOUT)
    }

    /// Reject settings that cannot work or that mean nothing for `location`.
    pub fn validate(&self, location: &Location) -> Result<()> {
        let scheme = location.scheme();
        if let Some(endpoint) = &self.endpoint {
            if location.is_local() {
                bail!("an endpoint does not apply to a {scheme}:// object store");
            }
            validate_endpoint(endpoint)?;
        }
        if let Some(region) = &self.region {
            if !matches!(location, Location::S3 { .. }) {
                bail!("a region does not apply to a {scheme}:// object store");
            }
            if region.is_empty()
                || !region
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-')
            {
                bail!("object store region {region:?} is not the name of a region");
            }
        }
        if self.anonymous && location.is_local() {
            bail!("anonymous access does not apply to a {scheme}:// object store");
        }
        if self.num_concurrent_operations == Some(0) {
            bail!("an object store needs at least one concurrent operation");
        }
        if self.request_timeout == Some(Duration::ZERO) {
            bail!("the request timeout of an object store must not be zero");
        }
        if self.queue_timeout == Some(Duration::ZERO) {
            bail!("the queue timeout of an object store must not be zero");
        }
        if self.list_page_size == Some(0) {
            bail!("the listing page size of an object store must not be zero");
        }
        Ok(())
    }
}

fn validate_endpoint(endpoint: &str) -> Result<()> {
    if endpoint.contains('@') {
        bail!(
            "an object store endpoint must not contain '@': credentials are never part of the configuration"
        );
    }
    let parsed = match Url::parse(endpoint) {
        Ok(parsed) => parsed,
        Err(error) => bail!("object store endpoint {endpoint:?} is not a URL: {error}"),
    };
    if !matches!(parsed.scheme(), "http" | "https") {
        bail!("object store endpoint {endpoint:?} must be an http:// or https:// URL");
    }
    if parsed.host_str().is_none_or(str::is_empty) {
        bail!("object store endpoint {endpoint:?} names no host");
    }
    if parsed.query().is_some() || parsed.fragment().is_some() {
        bail!("object store endpoint {endpoint:?} must not have a query or fragment");
    }
    Ok(())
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
            Location::parse("file:///var/lib/blobs/").unwrap(),
            Location::File {
                path: PathBuf::from("/var/lib/blobs"),
            }
        );
        assert_eq!(
            Location::parse("file:///tmp/sub dir/user@host").unwrap(),
            Location::File {
                path: PathBuf::from("/tmp/sub dir/user@host"),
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
            "gs://bucket/a//b",
            "gs://bucket/%2e%2e/p",
            "gs://bucket/a b/c",
            "gs://my bucket/p",
            "gs://bucket:9000/p",
            "gs://bucket/p ",
            " gs://bucket/p",
            "gs://bucket/p#fragment",
            "s3://bucket/prefix?versionId=1",
            "s3://bucket/p\n",
            "file://relative/path",
            "file://localhost/tmp/x",
            "file:///",
            "file:///a/../b",
            "file:///a/./b",
            "file:///a//b",
            "file:///tmp/x?y",
            "memory://a/b",
            "memory://a b",
            "ftp://host/path",
            "GS://bucket",
        ] {
            assert!(Location::parse(url).is_err(), "{url:?} should be rejected");
        }
    }

    #[mononoke::test]
    fn credentials_in_a_url_are_rejected_and_not_repeated() {
        for url in [
            "gs://user:secretpw@bucket/p",
            "s3://bucket/user:secretpw@p",
            "ftp://user:secretpw@host/p",
        ] {
            let message = format!("{:#}", Location::parse(url).unwrap_err());
            assert!(!message.contains("secretpw"), "{message}");
        }
        let options = ObjectStoreOptions {
            endpoint: Some("https://user:secretpw@store.example.com".to_string()),
            ..Default::default()
        };
        let location = Location::parse("s3://bucket").unwrap();
        let message = format!("{:#}", options.validate(&location).unwrap_err());
        assert!(message.contains("must not contain '@'"), "{message}");
        assert!(!message.contains("secretpw"), "{message}");
    }

    fn rejected(url: &str, options: ObjectStoreOptions) -> String {
        let location = Location::parse(url).unwrap();
        match options.validate(&location) {
            Ok(()) => panic!("{options:?} should be rejected for {url}"),
            Err(error) => format!("{error:#}"),
        }
    }

    #[mononoke::test]
    fn endpoints_must_be_http_urls() {
        let with = |endpoint: &str| ObjectStoreOptions {
            endpoint: Some(endpoint.to_string()),
            ..Default::default()
        };
        for endpoint in [
            "",
            "not a url",
            "127.0.0.1:9",
            "localhost:9000",
            "ftp://127.0.0.1:9",
            "http://",
            "http://host/?x=1",
            "https://host/#f",
        ] {
            let message = rejected("gs://bucket/p", with(endpoint));
            assert!(message.contains("endpoint"), "{endpoint:?}: {message}");
        }
        let location = Location::parse("s3://bucket/p").unwrap();
        for endpoint in [
            "http://127.0.0.1:9000",
            "https://store.example.com",
            "https://store.example.com/base/",
            "http://[::1]:9000",
        ] {
            with(endpoint).validate(&location).unwrap();
        }
    }

    #[mononoke::test]
    fn options_that_cannot_work_are_rejected() {
        let defaults = ObjectStoreOptions::default;
        let message = rejected(
            "gs://bucket",
            ObjectStoreOptions {
                request_timeout: Some(Duration::ZERO),
                ..defaults()
            },
        );
        assert!(message.contains("timeout"), "{message}");
        let message = rejected(
            "gs://bucket",
            ObjectStoreOptions {
                num_concurrent_operations: Some(0),
                ..defaults()
            },
        );
        assert!(message.contains("concurrent"), "{message}");
        for region in ["", "us east", "us_east/1"] {
            let message = rejected(
                "s3://bucket",
                ObjectStoreOptions {
                    region: Some(region.to_string()),
                    ..defaults()
                },
            );
            assert!(message.contains("region"), "{region:?}: {message}");
        }
    }

    #[mononoke::test]
    fn options_that_do_not_apply_are_rejected() {
        let endpoint = || ObjectStoreOptions {
            endpoint: Some("http://127.0.0.1:9000".to_string()),
            ..Default::default()
        };
        let region = || ObjectStoreOptions {
            region: Some("us-east-1".to_string()),
            ..Default::default()
        };
        let anonymous = || ObjectStoreOptions {
            anonymous: true,
            ..Default::default()
        };
        for url in ["file:///tmp/x", "memory://m"] {
            assert!(rejected(url, endpoint()).contains("endpoint"));
            assert!(rejected(url, region()).contains("region"));
            assert!(rejected(url, anonymous()).contains("anonymous"));
        }
        assert!(rejected("gs://bucket", region()).contains("region"));

        let s3 = Location::parse("s3://bucket").unwrap();
        let gs = Location::parse("gs://bucket").unwrap();
        endpoint().validate(&s3).unwrap();
        endpoint().validate(&gs).unwrap();
        region().validate(&s3).unwrap();
        anonymous().validate(&s3).unwrap();
        anonymous().validate(&gs).unwrap();
        ObjectStoreOptions::default().validate(&gs).unwrap();
    }
}
