/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

//! Tests run against all blobstore implementations.

#![cfg_attr(not(fbcode_build), allow(unused_crate_dependencies))]

use std::collections::HashSet;
use std::io::Write;
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;

use anyhow::Error;
use anyhow::bail;
use blobstore::BlobExpiry;
use blobstore::Blobstore;
use blobstore::BlobstoreKeyParam;
use blobstore::BlobstoreKeySource;
use blobstore::BlobstoreWithExpiry;
use blobstore::CountedBlobstore;
use blobstore::OverwriteStatus;
use blobstore::PutBehaviour;
use borrowed::borrowed;
use bytes::Bytes;
use context::CoreContext;
use fbinit::FacebookInit;
use fileblob::Fileblob;
use futures::future;
use memblob::Memblob;
use mononoke_macros::mononoke;
use mononoke_types::BlobstoreBytes;
use objectstoreblob::ObjectStoreBlob;
use objectstoreblob::ObjectStoreOptions;
use sqlblob::Sqlblob;
use sqlblob::get_test_config_store;
use strum::IntoEnumIterator;
use tempfile::TempDir;

const MIB: usize = 1024 * 1024;

/// What a backend promises beyond the basic contract.
#[derive(Clone, Copy, Debug)]
struct Traits {
    /// For an optional backend that is not configured: why its tests cannot
    /// run. See [`skipped`].
    skip: Option<&'static str>,
    /// `copy` gives the new key the old key's ctime.
    copy_keeps_ctime: bool,
    /// Of concurrent `IfAbsent` puts of one key, exactly one writes.
    atomic_if_absent: bool,
    /// Keys may hold any characters, not only `[A-Za-z0-9._-]`.
    any_key: bool,
    /// Largest blob the size test writes; `None` skips that test.
    max_blob_size: Option<usize>,
}

/// Set this in the environment to make a test that cannot run fail instead
/// of being skipped, as a CI job that is meant to run them all should.
const REQUIRE_STORES_VAR: &str = "OBJECTSTOREBLOB_TEST_REQUIRE_STORES";

/// The outcome of a test that cannot run for `reason`. It is reported on
/// stderr directly, which the test harness does not capture, so that a run
/// shows what it did not cover.
fn skipped(test: &str, reason: &str) -> Result<(), Error> {
    if std::env::var_os(REQUIRE_STORES_VAR).is_some_and(|value| !value.is_empty()) {
        bail!("{test} cannot run: {reason}, and {REQUIRE_STORES_VAR} is set");
    }
    let _ = writeln!(std::io::stderr(), "SKIPPED {test}: {reason}");
    Ok(())
}

impl Traits {
    const BASIC: Traits = Traits {
        skip: None,
        copy_keeps_ctime: true,
        atomic_if_absent: false,
        any_key: false,
        max_blob_size: None,
    };
}

async fn overwrite<B: Blobstore>(
    fb: FacebookInit,
    blobstore: B,
    has_ctime: bool,
    put_behaviour: PutBehaviour,
) -> Result<(), Error> {
    let ctx = CoreContext::test_mock(fb);
    borrowed!(ctx);

    let key = "some_key".to_string() + &put_behaviour.to_string();
    let value = BlobstoreBytes::from_bytes(Bytes::copy_from_slice(b"appleveldatav1"));

    let put_status1 = blobstore
        .put_with_status(ctx, key.clone(), value.clone())
        .await?;
    let expected_status1 = match put_behaviour {
        PutBehaviour::Overwrite => OverwriteStatus::NotChecked,
        PutBehaviour::OverwriteAndLog => OverwriteStatus::New,
        PutBehaviour::IfAbsent => OverwriteStatus::New,
    };
    assert_eq!(
        expected_status1, put_status1,
        "checking new {put_behaviour:?}"
    );

    let roundtrip1 = blobstore.get(ctx, &key).await?.unwrap();

    let ctime1 = roundtrip1.as_meta().ctime();

    let value2 = BlobstoreBytes::from_bytes(Bytes::copy_from_slice(b"appleveldatav2"));

    let put_status2 = blobstore
        .put_with_status(ctx, key.clone(), value2.clone())
        .await?;

    let roundtrip2 = blobstore.get(ctx, &key).await?.unwrap();
    let ctime2 = roundtrip2.as_meta().ctime();
    if put_behaviour.should_overwrite() {
        assert_eq!(ctime2.is_some(), has_ctime);
        assert_eq!(
            value2,
            roundtrip2.into_bytes(),
            "checking overwrite value {put_behaviour:?}"
        );
    } else {
        assert_eq!(ctime1, ctime2);
        assert_eq!(
            value,
            roundtrip2.into_bytes(),
            "checking overwrite value {put_behaviour:?}"
        );
    }

    let expected_status2 = match put_behaviour {
        PutBehaviour::Overwrite => OverwriteStatus::NotChecked,
        PutBehaviour::OverwriteAndLog => OverwriteStatus::Overwrote,
        PutBehaviour::IfAbsent => OverwriteStatus::Prevented,
    };
    assert_eq!(
        expected_status2, put_status2,
        "checking overwrite {put_behaviour:?}"
    );

    Ok(())
}

async fn roundtrip_and_link<B: Blobstore>(
    fb: FacebookInit,
    blobstore: B,
    has_ctime: bool,
    copy_keeps_ctime: bool,
) -> Result<(), Error> {
    let ctx = CoreContext::test_mock(fb);
    borrowed!(ctx);

    let key = "randomkey";
    let value = BlobstoreBytes::from_bytes(Bytes::copy_from_slice(b"appleveldata"));

    // Roundtrip
    blobstore.put(ctx, key.to_owned(), value.clone()).await?;

    let roundtrip = blobstore.get(ctx, key).await?.unwrap();

    let orig_ctime = roundtrip.as_meta().ctime();

    assert_eq!(orig_ctime.is_some(), has_ctime);
    assert_eq!(value, roundtrip.into_bytes());

    let newkey = "newkey";

    // And now the link
    blobstore.copy(ctx, key, newkey.to_owned()).await?;

    let newvalue = blobstore.get(ctx, newkey).await?.unwrap();

    let new_ctime = newvalue.as_meta().ctime();
    assert_eq!(new_ctime.is_some(), has_ctime);
    if copy_keeps_ctime {
        assert_eq!(orig_ctime, new_ctime);
    } else {
        assert!(new_ctime >= orig_ctime);
    }
    assert_eq!(value, newvalue.into_bytes());

    let newkey_is_present = blobstore
        .is_present(ctx, newkey)
        .await?
        .assume_not_found_if_unsure();

    assert!(newkey_is_present);

    // Try unlink
    blobstore.unlink(ctx, newkey).await?;
    let newkey_is_present2 = blobstore
        .is_present(ctx, newkey)
        .await?
        .assume_not_found_if_unsure();
    assert!(!newkey_is_present2);

    // Check we get error when unlinking an unknown key
    let unknown_key = "expected_missing_key";
    assert!(blobstore.unlink(ctx, unknown_key).await.is_err());

    Ok(())
}

async fn missing<B: Blobstore>(fb: FacebookInit, blobstore: B) -> Result<(), Error> {
    let ctx = CoreContext::test_mock(fb);
    borrowed!(ctx);

    let key = "missing";
    let out = blobstore.get(ctx, key).await?;

    assert!(out.is_none());
    Ok(())
}

/// A key removed twice: the second unlink fails, and the key can be written again.
async fn unlink_twice<B: Blobstore>(fb: FacebookInit, blobstore: B) -> Result<(), Error> {
    let ctx = CoreContext::test_mock(fb);
    borrowed!(ctx);

    let key = "unlinked_twice";
    let value = BlobstoreBytes::from_bytes(Bytes::copy_from_slice(b"appleveldata"));
    blobstore.put(ctx, key.to_owned(), value.clone()).await?;

    blobstore.unlink(ctx, key).await?;
    assert!(
        !blobstore
            .is_present(ctx, key)
            .await?
            .assume_not_found_if_unsure()
    );
    assert!(blobstore.get(ctx, key).await?.is_none());
    assert!(blobstore.unlink(ctx, key).await.is_err());

    let status = blobstore
        .put_explicit(ctx, key.to_owned(), value.clone(), PutBehaviour::IfAbsent)
        .await?;
    assert_eq!(status, OverwriteStatus::New);
    assert_eq!(
        blobstore.get(ctx, key).await?.map(|data| data.into_bytes()),
        Some(value)
    );
    Ok(())
}

/// Many writers put different values under one key with `IfAbsent`: exactly
/// one of them writes, and its value is the one stored.
async fn if_absent_race<B: Blobstore + 'static>(
    fb: FacebookInit,
    blobstore: B,
) -> Result<(), Error> {
    const WRITERS: usize = 32;
    const ROUNDS: usize = 5;

    let ctx = CoreContext::test_mock(fb);
    let blobstore = Arc::new(blobstore);

    for round in 0..ROUNDS {
        let key = format!("raced_key_{round}");
        let start = Arc::new(tokio::sync::Barrier::new(WRITERS));
        let writers = (0..WRITERS).map(|writer| {
            let ctx = ctx.clone();
            let blobstore = blobstore.clone();
            let key = key.clone();
            let start = start.clone();
            mononoke::spawn_task(async move {
                let value = BlobstoreBytes::from_bytes(format!("writer-{writer}"));
                start.wait().await;
                let status = blobstore
                    .put_explicit(&ctx, key, value, PutBehaviour::IfAbsent)
                    .await?;
                Ok::<_, Error>((writer, status))
            })
        });

        let mut winners = Vec::new();
        for outcome in future::try_join_all(writers).await? {
            let (writer, status) = outcome?;
            match status {
                OverwriteStatus::New => winners.push(writer),
                OverwriteStatus::Prevented => {}
                other => panic!("round {round}: unexpected status {other:?}"),
            }
        }
        assert_eq!(winners.len(), 1, "round {round}: winners {winners:?}");

        let stored = blobstore.get(&ctx, &key).await?.unwrap().into_bytes();
        assert_eq!(
            stored,
            BlobstoreBytes::from_bytes(format!("writer-{}", winners[0])),
            "round {round}"
        );
    }
    Ok(())
}

/// Keys of the shapes Mononoke produces, up to 200 bytes; with `any_key` also
/// keys with separators, spaces, punctuation, non-ASCII and control characters.
async fn key_shapes<B: Blobstore>(
    fb: FacebookInit,
    blobstore: B,
    any_key: bool,
) -> Result<(), Error> {
    let ctx = CoreContext::test_mock(fb);
    borrowed!(ctx);

    let hex = "0123456789abcdef".repeat(4);
    let mut long = format!("repo0000.long_name-with.mixed_chars.{hex}.");
    while long.len() < 200 {
        long.push('x');
    }
    let mut keys = vec![
        format!("repo0000.content.blake2.{hex}"),
        format!("repo0000.alias.sha256.{hex}"),
        "repo0000.derived_root-fsnode.v2_a-b.c".to_string(),
        "UPPER.lower.0123456789".to_string(),
        ".leading.dot".to_string(),
        "trailing.dot.".to_string(),
        "-leading-dash".to_string(),
        "_".to_string(),
        long,
    ];
    if any_key {
        keys.extend(
            [
                ".",
                "..",
                "a/b//c/",
                "/leading",
                "with space+plus%percent",
                "k=v:x@y&b$c,d;e!f'g(h)i*j?k#123[m]{o}",
                "back\\slash|^~`\"<>",
                "caf\u{e9}.\u{65e5}\u{672c}.\u{1f600}",
                "new\nline\ttab",
            ]
            .map(String::from),
        );
    }

    let value_of = |i: usize| BlobstoreBytes::from_bytes(format!("value {i}"));
    for (i, key) in keys.iter().enumerate() {
        let status = blobstore
            .put_explicit(ctx, key.clone(), value_of(i), PutBehaviour::IfAbsent)
            .await?;
        assert_eq!(status, OverwriteStatus::New, "key {key:?}");
        let status = blobstore
            .put_explicit(
                ctx,
                key.clone(),
                BlobstoreBytes::from_bytes("other"),
                PutBehaviour::IfAbsent,
            )
            .await?;
        assert_eq!(status, OverwriteStatus::Prevented, "key {key:?}");
    }
    // Read back once everything is written: no key may shadow another.
    for (i, key) in keys.iter().enumerate() {
        assert_eq!(
            blobstore.get(ctx, key).await?.map(|data| data.into_bytes()),
            Some(value_of(i)),
            "key {key:?}"
        );
        assert!(
            blobstore
                .is_present(ctx, key)
                .await?
                .assume_not_found_if_unsure(),
            "key {key:?}"
        );
    }
    for key in &keys {
        blobstore.unlink(ctx, key).await?;
        assert!(blobstore.get(ctx, key).await?.is_none(), "key {key:?}");
    }
    Ok(())
}

/// Blobs around the sizes where a backend may switch how it uploads.
async fn blob_sizes<B: Blobstore>(
    fb: FacebookInit,
    blobstore: B,
    max_blob_size: usize,
) -> Result<(), Error> {
    let ctx = CoreContext::test_mock(fb);
    borrowed!(ctx);

    let sizes = [
        0,
        1,
        5 * MIB - 1,
        5 * MIB,
        5 * MIB + 1,
        8 * MIB,
        8 * MIB + 1,
        64 * MIB,
    ];
    for size in sizes.into_iter().filter(|size| *size <= max_blob_size) {
        let key = format!("blob_of_{size}_bytes");
        let content: Vec<u8> = (0..size)
            .map(|i| (i.wrapping_mul(2654435761) >> 7) as u8)
            .collect();
        let value = BlobstoreBytes::from_bytes(content);

        let status = blobstore
            .put_explicit(ctx, key.clone(), value.clone(), PutBehaviour::IfAbsent)
            .await?;
        assert_eq!(status, OverwriteStatus::New, "size {size}");

        let other = BlobstoreBytes::from_bytes("other");
        let status = blobstore
            .put_explicit(ctx, key.clone(), other, PutBehaviour::IfAbsent)
            .await?;
        assert_eq!(status, OverwriteStatus::Prevented, "size {size}");

        let stored = blobstore.get(ctx, &key).await?.unwrap().into_bytes();
        assert_eq!(stored.len(), size);
        assert!(stored == value, "size {size}: content differs");

        blobstore.unlink(ctx, &key).await?;
    }
    Ok(())
}

/// Follow continuation tokens to the end. Returns the keys and the number of pages.
async fn enumerate_all<B: BlobstoreKeySource>(
    ctx: &CoreContext,
    blobstore: &B,
    range: BlobstoreKeyParam,
) -> Result<(HashSet<String>, usize), Error> {
    let mut keys = HashSet::new();
    let mut pages = 0;
    let mut param = range;
    loop {
        let data = blobstore.enumerate(ctx, &param).await?;
        pages += 1;
        for key in data.keys {
            assert!(!keys.contains(&key), "{key} enumerated twice");
            keys.insert(key);
        }
        match data.next_token {
            Some(next) => param = next,
            None => return Ok((keys, pages)),
        }
    }
}

/// Enumeration by range over more keys than one page holds.
async fn enumerate_ranges<B: BlobstoreKeySource>(
    fb: FacebookInit,
    blobstore: B,
    min_pages: usize,
) -> Result<(), Error> {
    let ctx = CoreContext::test_mock(fb);
    borrowed!(ctx);

    let value = BlobstoreBytes::from_bytes(Bytes::copy_from_slice(b"v"));
    let first: HashSet<String> = (0..200)
        .map(|i| format!("eph7.repo0000.key.{i:03}"))
        .collect();
    let second: HashSet<String> = (0..50)
        .map(|i| format!("eph8.repo0000.key.{i:03}"))
        .collect();
    let others: HashSet<String> = ["eph70.other", "zzz"].map(String::from).into();
    let everything: HashSet<String> = first
        .iter()
        .chain(&second)
        .chain(&others)
        .cloned()
        .collect();
    future::try_join_all(
        everything
            .iter()
            .map(|key| blobstore.put(ctx, key.clone(), value.clone())),
    )
    .await?;

    let (keys, pages) = enumerate_all(ctx, &blobstore, BlobstoreKeyParam::from(..)).await?;
    assert_eq!(keys, everything);
    assert!(pages >= min_pages, "{pages} pages, expected {min_pages}");

    // The range a key prefix translates to.
    let range = "eph7.".to_string()..="eph7.\u{10ffff}".to_string();
    let (keys, _) = enumerate_all(ctx, &blobstore, range.into()).await?;
    assert_eq!(keys, first);

    // Both bounds are inclusive.
    let range = "eph8.repo0000.key.010".to_string()..="eph8.repo0000.key.019".to_string();
    let (keys, _) = enumerate_all(ctx, &blobstore, range.into()).await?;
    let expected: HashSet<String> = (10..20)
        .map(|i| format!("eph8.repo0000.key.{i:03}"))
        .collect();
    assert_eq!(keys, expected);

    // Open at either end.
    let (keys, _) = enumerate_all(
        ctx,
        &blobstore,
        ("eph8.repo0000.key.040".to_string()..).into(),
    )
    .await?;
    let mut expected: HashSet<String> = (40..50)
        .map(|i| format!("eph8.repo0000.key.{i:03}"))
        .collect();
    expected.insert("zzz".to_string());
    assert_eq!(keys, expected);
    let (keys, _) = enumerate_all(
        ctx,
        &blobstore,
        (..="eph7.repo0000.key.004".to_string()).into(),
    )
    .await?;
    let expected: HashSet<String> = (0..5)
        .map(|i| format!("eph7.repo0000.key.{i:03}"))
        .collect();
    assert_eq!(keys, expected);

    // An unlinked key is no longer enumerated.
    blobstore.unlink(ctx, "zzz").await?;
    let (keys, _) = enumerate_all(ctx, &blobstore, ("zz".to_string()..).into()).await?;
    assert!(keys.is_empty());
    Ok(())
}

macro_rules! blobstore_test_impl {
    ($mod_name: ident => {
        state: $state: expr,
        new: $new_cb: expr,
        persistent: $persistent: expr,
        has_ctime: $has_ctime: expr,
    }) => {
        blobstore_test_impl! {
            $mod_name => {
                state: $state,
                new: $new_cb,
                persistent: $persistent,
                has_ctime: $has_ctime,
                traits: Traits::BASIC,
            }
        }
    };
    ($mod_name: ident => {
        state: $state: expr,
        new: $new_cb: expr,
        persistent: $persistent: expr,
        has_ctime: $has_ctime: expr,
        traits: $traits: expr,
    }) => {
        mod $mod_name {
            use super::*;

            #[mononoke::fbinit_test]
            async fn test_overwrite(fb: FacebookInit) -> Result<(), Error> {
                let traits: Traits = $traits;
                if let Some(reason) = traits.skip {
                    return skipped(concat!(stringify!($mod_name), "::test_overwrite"), reason);
                }
                let state = $state;
                let has_ctime = $has_ctime;
                let factory = $new_cb;
                for b in PutBehaviour::iter() {
                    overwrite(fb, factory(state.clone(), b)?, has_ctime, b).await?
                }
                Ok(())
            }

            #[mononoke::fbinit_test]
            async fn test_roundtrip_and_link(fb: FacebookInit) -> Result<(), Error> {
                let traits: Traits = $traits;
                if let Some(reason) = traits.skip {
                    return skipped(
                        concat!(stringify!($mod_name), "::test_roundtrip_and_link"),
                        reason,
                    );
                }
                let state = $state;
                let has_ctime = $has_ctime;
                let factory = $new_cb;
                roundtrip_and_link(
                    fb,
                    factory(state.clone(), PutBehaviour::Overwrite)?,
                    has_ctime,
                    traits.copy_keeps_ctime,
                )
                .await
            }

            #[mononoke::fbinit_test]
            async fn test_missing(fb: FacebookInit) -> Result<(), Error> {
                let traits: Traits = $traits;
                if let Some(reason) = traits.skip {
                    return skipped(concat!(stringify!($mod_name), "::test_missing"), reason);
                }
                let state = $state;
                let factory = $new_cb;
                missing(fb, factory(state.clone(), PutBehaviour::Overwrite)?).await
            }

            #[mononoke::fbinit_test]
            async fn test_boxable(_fb: FacebookInit) -> Result<(), Error> {
                let traits: Traits = $traits;
                if let Some(reason) = traits.skip {
                    return skipped(concat!(stringify!($mod_name), "::test_boxable"), reason);
                }
                let state = $state;
                let factory = $new_cb;
                // This is really just checking that the constructed type is Sized
                let _ = Box::new(factory(state.clone(), PutBehaviour::Overwrite)?);
                Ok(())
            }

            #[mononoke::fbinit_test]
            async fn test_unlink_twice(fb: FacebookInit) -> Result<(), Error> {
                let traits: Traits = $traits;
                if let Some(reason) = traits.skip {
                    return skipped(
                        concat!(stringify!($mod_name), "::test_unlink_twice"),
                        reason,
                    );
                }
                let state = $state;
                let factory = $new_cb;
                unlink_twice(fb, factory(state.clone(), PutBehaviour::Overwrite)?).await
            }

            #[mononoke::fbinit_test]
            fn test_if_absent_race(fb: FacebookInit) -> Result<(), Error> {
                let traits: Traits = $traits;
                if let Some(reason) = traits.skip {
                    return skipped(
                        concat!(stringify!($mod_name), "::test_if_absent_race"),
                        reason,
                    );
                }
                if !traits.atomic_if_absent {
                    return Ok(());
                }
                // Several threads, so that writers really run at once.
                let runtime = tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(8)
                    .enable_all()
                    .build()?;
                runtime.block_on(async move {
                    let state = $state;
                    let factory = $new_cb;
                    if_absent_race(fb, factory(state.clone(), PutBehaviour::IfAbsent)?).await
                })
            }

            #[mononoke::fbinit_test]
            async fn test_key_shapes(fb: FacebookInit) -> Result<(), Error> {
                let traits: Traits = $traits;
                if let Some(reason) = traits.skip {
                    return skipped(concat!(stringify!($mod_name), "::test_key_shapes"), reason);
                }
                let state = $state;
                let factory = $new_cb;
                key_shapes(
                    fb,
                    factory(state.clone(), PutBehaviour::IfAbsent)?,
                    traits.any_key,
                )
                .await
            }

            #[mononoke::fbinit_test]
            async fn test_blob_sizes(fb: FacebookInit) -> Result<(), Error> {
                let traits: Traits = $traits;
                if let Some(reason) = traits.skip {
                    return skipped(concat!(stringify!($mod_name), "::test_blob_sizes"), reason);
                }
                let Some(max_blob_size) = traits.max_blob_size else {
                    return Ok(());
                };
                let state = $state;
                let factory = $new_cb;
                blob_sizes(
                    fb,
                    factory(state.clone(), PutBehaviour::IfAbsent)?,
                    max_blob_size,
                )
                .await
            }
        }
    };
}

/// For backends that can enumerate their keys.
macro_rules! blobstore_enumerate_test_impl {
    ($mod_name: ident => {
        state: $state: expr,
        new: $new_cb: expr,
        skip: $skip: expr,
        min_pages: $min_pages: expr,
    }) => {
        mod $mod_name {
            use super::*;

            #[mononoke::fbinit_test]
            async fn test_enumerate_ranges(fb: FacebookInit) -> Result<(), Error> {
                let skip: Option<&'static str> = $skip;
                if let Some(reason) = skip {
                    return skipped(
                        concat!(stringify!($mod_name), "::test_enumerate_ranges"),
                        reason,
                    );
                }
                let state = $state;
                let factory = $new_cb;
                enumerate_ranges(
                    fb,
                    factory(state.clone(), PutBehaviour::IfAbsent)?,
                    $min_pages,
                )
                .await
            }
        }
    };
}

/// An object store location for one test, and how to open it.
///
/// The `memory://` and `file://` forms always run. The `s3://` and `gs://`
/// forms run when the environment names a store to use. Otherwise each of
/// their tests prints a `SKIPPED` line and passes, or fails if
/// `OBJECTSTOREBLOB_TEST_REQUIRE_STORES` is set:
///
/// * `OBJECTSTOREBLOB_TEST_S3_URL` or `OBJECTSTOREBLOB_TEST_GS_URL`: the URL
///   of a bucket, with an optional prefix, that the tests may write to. Each
///   test works under its own sub-prefix.
/// * `..._ENDPOINT`, `..._REGION`: optional, as in the blobstore config.
/// * `..._ANONYMOUS=1`: send unsigned requests.
///
/// Credentials come from the environment, as they do in a server.
#[derive(Clone)]
struct ObjectStoreTest {
    url: String,
    options: ObjectStoreOptions,
    // Keeps the directory of a `file://` location alive.
    _dir: Option<Arc<TempDir>>,
}

impl ObjectStoreTest {
    fn unique() -> String {
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        format!(
            "test-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::SeqCst)
        )
    }

    fn options() -> ObjectStoreOptions {
        ObjectStoreOptions {
            // Small pages, so that listings need several.
            list_page_size: Some(100),
            num_concurrent_operations: Some(16),
            ..Default::default()
        }
    }

    fn memory() -> Self {
        Self {
            url: format!("memory://{}", Self::unique()),
            options: Self::options(),
            _dir: None,
        }
    }

    fn file() -> Self {
        let dir = TempDir::with_prefix("objectstoreblob_test.").unwrap();
        Self {
            url: format!("file://{}", dir.path().display()),
            options: Self::options(),
            _dir: Some(Arc::new(dir)),
        }
    }

    /// `scheme` is `S3` or `GS`.
    fn from_env(scheme: &str) -> Option<Self> {
        let var = |suffix: &str| {
            std::env::var(format!("OBJECTSTOREBLOB_TEST_{scheme}_{suffix}"))
                .ok()
                .filter(|value| !value.is_empty())
        };
        let url = var("URL")?;
        let since_epoch = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap();
        Some(Self {
            url: format!(
                "{}/{}-{}",
                url.trim_end_matches('/'),
                since_epoch.as_secs(),
                Self::unique()
            ),
            options: ObjectStoreOptions {
                endpoint: var("ENDPOINT"),
                region: var("REGION"),
                anonymous: var("ANONYMOUS").is_some_and(|value| value == "1" || value == "true"),
                ..Self::options()
            },
            _dir: None,
        })
    }

    /// Why the tests against the `scheme` store cannot run, if they cannot.
    fn missing(scheme: &str) -> Option<&'static str> {
        if Self::from_env(scheme).is_some() {
            return None;
        }
        Some(match scheme {
            "S3" => "OBJECTSTOREBLOB_TEST_S3_URL is not set",
            _ => "OBJECTSTOREBLOB_TEST_GS_URL is not set",
        })
    }

    fn open(
        &self,
        put_behaviour: PutBehaviour,
    ) -> Result<CountedBlobstore<ObjectStoreBlob>, Error> {
        ObjectStoreBlob::new(&self.url, self.options.clone(), put_behaviour)
    }
}

const OBJECT_STORE_TRAITS: Traits = Traits {
    skip: None,
    copy_keeps_ctime: false,
    atomic_if_absent: true,
    any_key: true,
    max_blob_size: Some(64 * MIB),
};

blobstore_test_impl! {
    memblob_test => {
        state: (),
        new: move |_, put_behaviour| Ok::<_,Error>(Memblob::new(put_behaviour)),
        persistent: false,
        has_ctime: false,
        traits: Traits {
            atomic_if_absent: true,
            any_key: true,
            max_blob_size: Some(64 * MIB),
            ..Traits::BASIC
        },
    }
}

blobstore_enumerate_test_impl! {
    memblob_enumerate_test => {
        state: (),
        new: move |_, put_behaviour| Ok::<_,Error>(Memblob::new(put_behaviour)),
        skip: None,
        min_pages: 1,
    }
}

blobstore_test_impl! {
    box_blobstore_test => {
        state: (),
        new: move |_, put_behaviour| Ok::<_,Error>(Box::new(Memblob::new(put_behaviour))),
        persistent: false,
        has_ctime: false,
    }
}

blobstore_test_impl! {
    fileblob_test => {
        state: Arc::new(TempDir::with_prefix("fileblob_test.").unwrap()),
        new: move |dir: Arc<TempDir>, put_behaviour,| Fileblob::open(&*dir, put_behaviour),
        persistent: true,
        has_ctime: true,
        // Keys become file names with `/` kept as is, so not any key works.
        traits: Traits {
            atomic_if_absent: true,
            max_blob_size: Some(64 * MIB),
            ..Traits::BASIC
        },
    }
}

blobstore_test_impl! {
    sqlblob_test_no_inline => {
        state: (),
        new: move |_, put_behaviour,| Sqlblob::with_sqlite_in_memory(put_behaviour, &(get_test_config_store().1), false, 0),
        persistent: true,
        has_ctime: true,
        // IfAbsent is a check followed by a put, and keys are limited to
        // 200 bytes of the plain character set.
        traits: Traits {
            max_blob_size: Some(64 * MIB),
            ..Traits::BASIC
        },
    }
}

blobstore_test_impl! {
    sqlblob_test_allow_inline => {
        state: (),
        new: move |_, put_behaviour,| Sqlblob::with_sqlite_in_memory(put_behaviour, &(get_test_config_store().1), true, 0),
        persistent: true,
        has_ctime: true,
        // IfAbsent is a check followed by a put, and keys are limited to
        // 200 bytes of the plain character set.
        traits: Traits {
            max_blob_size: Some(64 * MIB),
            ..Traits::BASIC
        },
    }
}

blobstore_test_impl! {
    objectstoreblob_memory_test => {
        state: ObjectStoreTest::memory(),
        new: move |test: ObjectStoreTest, put_behaviour| test.open(put_behaviour),
        persistent: false,
        has_ctime: false,
        traits: OBJECT_STORE_TRAITS,
    }
}

blobstore_enumerate_test_impl! {
    objectstoreblob_memory_enumerate_test => {
        state: ObjectStoreTest::memory(),
        new: move |test: ObjectStoreTest, put_behaviour| test.open(put_behaviour),
        skip: None,
        min_pages: 3,
    }
}

blobstore_test_impl! {
    objectstoreblob_file_test => {
        state: ObjectStoreTest::file(),
        new: move |test: ObjectStoreTest, put_behaviour| test.open(put_behaviour),
        persistent: true,
        has_ctime: true,
        traits: OBJECT_STORE_TRAITS,
    }
}

blobstore_enumerate_test_impl! {
    objectstoreblob_file_enumerate_test => {
        state: ObjectStoreTest::file(),
        new: move |test: ObjectStoreTest, put_behaviour| test.open(put_behaviour),
        skip: None,
        // A directory is listed in one go.
        min_pages: 1,
    }
}

blobstore_test_impl! {
    objectstoreblob_s3_test => {
        state: ObjectStoreTest::from_env("S3").unwrap(),
        new: move |test: ObjectStoreTest, put_behaviour| test.open(put_behaviour),
        persistent: true,
        has_ctime: true,
        traits: Traits {
            skip: ObjectStoreTest::missing("S3"),
            ..OBJECT_STORE_TRAITS
        },
    }
}

blobstore_enumerate_test_impl! {
    objectstoreblob_s3_enumerate_test => {
        state: ObjectStoreTest::from_env("S3").unwrap(),
        new: move |test: ObjectStoreTest, put_behaviour| test.open(put_behaviour),
        skip: ObjectStoreTest::missing("S3"),
        min_pages: 3,
    }
}

blobstore_test_impl! {
    objectstoreblob_gs_test => {
        state: ObjectStoreTest::from_env("GS").unwrap(),
        new: move |test: ObjectStoreTest, put_behaviour| test.open(put_behaviour),
        persistent: true,
        has_ctime: true,
        traits: Traits {
            skip: ObjectStoreTest::missing("GS"),
            ..OBJECT_STORE_TRAITS
        },
    }
}

blobstore_enumerate_test_impl! {
    objectstoreblob_gs_enumerate_test => {
        state: ObjectStoreTest::from_env("GS").unwrap(),
        new: move |test: ObjectStoreTest, put_behaviour| test.open(put_behaviour),
        skip: ObjectStoreTest::missing("GS"),
        min_pages: 3,
    }
}

/// Stores opened on one `memory://` name or one directory share their blobs.
#[mononoke::fbinit_test]
async fn objectstoreblob_instances_share_storage(fb: FacebookInit) -> Result<(), Error> {
    let ctx = CoreContext::test_mock(fb);
    borrowed!(ctx);
    let value = BlobstoreBytes::from_bytes(Bytes::copy_from_slice(b"appleveldata"));

    for test in [ObjectStoreTest::memory(), ObjectStoreTest::file()] {
        let writer = test.open(PutBehaviour::IfAbsent)?;
        let reader = test.open(PutBehaviour::IfAbsent)?;
        writer.put(ctx, "k".to_string(), value.clone()).await?;
        assert_eq!(
            reader.get(ctx, "k").await?.map(|data| data.into_bytes()),
            Some(value.clone()),
            "{}",
            test.url
        );
        let status = reader
            .put_with_status(ctx, "k".to_string(), value.clone())
            .await?;
        assert_eq!(status, OverwriteStatus::Prevented, "{}", test.url);
    }
    Ok(())
}

/// Configuration mistakes are errors when the blobstore is made, before any
/// request: none of these reaches a store.
#[mononoke::fbinit_test]
async fn objectstoreblob_rejects_bad_configuration(fb: FacebookInit) -> Result<(), Error> {
    let ctx = CoreContext::test_mock(fb);
    borrowed!(ctx);
    let local = "http://127.0.0.1:9";
    let options = |endpoint: Option<&str>, region: Option<&str>| ObjectStoreOptions {
        endpoint: endpoint.map(str::to_string),
        region: region.map(str::to_string),
        ..Default::default()
    };
    let zero_timeout = ObjectStoreOptions {
        request_timeout: Some(Duration::ZERO),
        ..options(Some(local), None)
    };
    let no_slots = ObjectStoreOptions {
        num_concurrent_operations: Some(0),
        ..Default::default()
    };
    let cases = [
        ("bucket/prefix", options(None, None)),
        ("ftp://host/path", options(None, None)),
        ("gs://", options(None, None)),
        (" gs://bucket/p", options(Some(local), None)),
        ("gs://user:secretpw@bucket/p", options(Some(local), None)),
        ("gs://my bucket/p", options(Some(local), None)),
        ("gs://bucket:9000/p", options(Some(local), None)),
        ("gs://bucket/%2e%2e/p", options(Some(local), None)),
        ("gs://bucket/a b/c", options(Some(local), None)),
        ("gs://bucket/p#frag", options(Some(local), None)),
        ("gs://bucket/p", options(Some(""), None)),
        ("gs://bucket/p", options(Some("not a url"), None)),
        ("gs://bucket/p", options(Some("127.0.0.1:9"), None)),
        ("gs://bucket/p", options(Some("ftp://127.0.0.1:9"), None)),
        ("gs://bucket/p", options(Some(local), Some("us-east-1"))),
        ("gs://bucket/p", zero_timeout),
        ("s3://bucket/p", options(Some(local), Some(""))),
        ("file://relative", options(None, None)),
        ("file://localhost/tmp/x", options(None, None)),
        ("file:///tmp/a/../b", options(None, None)),
        ("file:///tmp/x", options(Some(local), None)),
        ("memory://a/b", options(None, None)),
        ("memory://m", no_slots),
    ];
    for (url, options) in cases {
        let Err(error) = ObjectStoreBlob::new(url, options.clone(), PutBehaviour::IfAbsent) else {
            panic!("{url} with {options:?} should be rejected");
        };
        assert!(
            !format!("{error:#}").contains("secretpw"),
            "the error repeats a password: {error:#}"
        );
    }

    let blobstore = ObjectStoreTest::memory().open(PutBehaviour::IfAbsent)?;
    assert!(
        blobstore
            .put(ctx, String::new(), BlobstoreBytes::from_bytes("v"))
            .await
            .is_err()
    );
    Ok(())
}

/// Opening a store checks it there and then, and leaves nothing in it.
async fn open_checks(test: ObjectStoreTest, ctx: &CoreContext) -> Result<(), Error> {
    for writable in [false, true] {
        let store = ObjectStoreBlob::open(
            &test.url,
            test.options.clone(),
            PutBehaviour::IfAbsent,
            writable,
        )
        .await?;
        let (keys, _) = enumerate_all(ctx, &store, BlobstoreKeyParam::from(..)).await?;
        assert!(keys.is_empty(), "{}: {keys:?}", test.url);
    }
    Ok(())
}

/// A bucket that does not exist is an error when the store is opened, and
/// never makes a blob look absent.
async fn missing_bucket(test: ObjectStoreTest, ctx: &CoreContext) -> Result<(), Error> {
    let (scheme, _) = test.url.split_once("://").unwrap();
    let url = format!("{scheme}://objectstoreblob-test-no-such-bucket/prefix");
    let options = ObjectStoreOptions {
        max_retries: Some(0),
        ..test.options.clone()
    };
    let message = |error: Error| format!("{error:#}");

    for writable in [false, true] {
        let opened =
            ObjectStoreBlob::open(&url, options.clone(), PutBehaviour::IfAbsent, writable).await;
        let Err(error) = opened else {
            panic!("{url} was opened");
        };
        assert!(message(error).contains("cannot be listed"), "{url}");
    }

    // A store made without the check does not answer "absent" either.
    let store = ObjectStoreBlob::new(&url, options, PutBehaviour::IfAbsent)?;
    let key = "repo0000.content.blake2.0123";
    let absent = store.is_present(ctx, key).await;
    assert!(
        message(absent.unwrap_err()).contains("cannot be listed"),
        "{url}"
    );
    assert!(store.get(ctx, key).await.is_err(), "{url}");
    assert!(store.unlink(ctx, key).await.is_err(), "{url}");
    let put = store.put(ctx, key.to_string(), BlobstoreBytes::from_bytes("v"));
    assert!(put.await.is_err(), "{url}");
    let listed = store.enumerate(ctx, &BlobstoreKeyParam::from(..)).await;
    assert!(listed.is_err(), "{url}");

    // Nor do lookups made together, which share one check and its failure.
    let keys: Vec<String> = (0..16).map(|i| format!("{key}{i}")).collect();
    let lookups = future::join_all(keys.iter().map(|key| store.is_present(ctx, key))).await;
    for lookup in lookups {
        assert!(
            message(lookup.unwrap_err()).contains("cannot be listed"),
            "{url}"
        );
    }
    Ok(())
}

/// Blobs looked up at the same time in a store that has not heard from its
/// bucket yet, so that it has to ask about it, are all found absent.
async fn absent_together(test: ObjectStoreTest, ctx: &CoreContext) -> Result<(), Error> {
    let keys: Vec<String> = (0..64).map(|i| format!("absent_together_{i}")).collect();

    let store = ObjectStoreBlob::new(&test.url, test.options.clone(), PutBehaviour::IfAbsent)?;
    let found = future::try_join_all(keys.iter().map(|key| store.get(ctx, key))).await?;
    assert!(found.iter().all(Option::is_none), "{}", test.url);

    let store = ObjectStoreBlob::new(&test.url, test.options.clone(), PutBehaviour::IfAbsent)?;
    let lookups = future::try_join_all(keys.iter().map(|key| store.is_present(ctx, key))).await?;
    for present in lookups {
        assert!(!present.fail_if_unsure()?, "{}", test.url);
    }
    Ok(())
}

#[mononoke::fbinit_test]
async fn objectstoreblob_open_checks_local_stores(fb: FacebookInit) -> Result<(), Error> {
    let ctx = CoreContext::test_mock(fb);
    open_checks(ObjectStoreTest::memory(), &ctx).await?;
    open_checks(ObjectStoreTest::file(), &ctx).await
}

#[mononoke::fbinit_test]
async fn objectstoreblob_absent_together_local_stores(fb: FacebookInit) -> Result<(), Error> {
    let ctx = CoreContext::test_mock(fb);
    absent_together(ObjectStoreTest::memory(), &ctx).await?;
    absent_together(ObjectStoreTest::file(), &ctx).await
}

/// Tests that only make sense against a real service, one set per scheme.
macro_rules! objectstoreblob_service_tests {
    ($mod_name: ident => $scheme: literal) => {
        mod $mod_name {
            use super::*;

            #[mononoke::fbinit_test]
            async fn test_open_checks(fb: FacebookInit) -> Result<(), Error> {
                if let Some(reason) = ObjectStoreTest::missing($scheme) {
                    return skipped(concat!(stringify!($mod_name), "::test_open_checks"), reason);
                }
                let ctx = CoreContext::test_mock(fb);
                open_checks(ObjectStoreTest::from_env($scheme).unwrap(), &ctx).await
            }

            #[mononoke::fbinit_test]
            async fn test_missing_bucket(fb: FacebookInit) -> Result<(), Error> {
                if let Some(reason) = ObjectStoreTest::missing($scheme) {
                    return skipped(
                        concat!(stringify!($mod_name), "::test_missing_bucket"),
                        reason,
                    );
                }
                let ctx = CoreContext::test_mock(fb);
                missing_bucket(ObjectStoreTest::from_env($scheme).unwrap(), &ctx).await
            }

            #[mononoke::fbinit_test]
            async fn test_absent_together(fb: FacebookInit) -> Result<(), Error> {
                if let Some(reason) = ObjectStoreTest::missing($scheme) {
                    return skipped(
                        concat!(stringify!($mod_name), "::test_absent_together"),
                        reason,
                    );
                }
                let ctx = CoreContext::test_mock(fb);
                absent_together(ObjectStoreTest::from_env($scheme).unwrap(), &ctx).await
            }
        }
    };
}

objectstoreblob_service_tests!(objectstoreblob_s3_service_test => "S3");
objectstoreblob_service_tests!(objectstoreblob_gs_service_test => "GS");

#[mononoke::fbinit_test]
async fn counted_blobstore_forwards_expiry(fb: FacebookInit) -> Result<(), Error> {
    let ctx = CoreContext::test_mock(fb);
    borrowed!(ctx);
    let memblob = Memblob::default();
    let counted = CountedBlobstore::new("t".to_string(), memblob.clone());
    let counted: &dyn BlobstoreWithExpiry = &counted;

    counted
        .put_with_expiry(
            ctx,
            "k".to_string(),
            BlobstoreBytes::from_bytes(Bytes::copy_from_slice(b"v")),
            None,
            BlobExpiry::AtUnixSeconds(100),
        )
        .await?;
    assert_eq!(memblob.expiry("k"), Some(BlobExpiry::AtUnixSeconds(100)));

    counted.set_expiry(ctx, "k", BlobExpiry::Never).await?;
    assert_eq!(memblob.expiry("k"), Some(BlobExpiry::Never));
    Ok(())
}

#[mononoke::fbinit_test]
async fn fileblob_put_with_expiry_ignores_expiry(fb: FacebookInit) -> Result<(), Error> {
    let ctx = CoreContext::test_mock(fb);
    borrowed!(ctx);
    let dir = TempDir::with_prefix("fileblob_expiry_test.")?;
    let blobstore = Fileblob::open(&dir, PutBehaviour::IfAbsent)?;
    let value = BlobstoreBytes::from_bytes(Bytes::copy_from_slice(b"appleveldata"));

    let status = blobstore
        .put_with_expiry(
            ctx,
            "k".to_string(),
            value.clone(),
            None,
            BlobExpiry::AtUnixSeconds(100),
        )
        .await?;
    assert_eq!(status, OverwriteStatus::New);
    assert_eq!(
        blobstore.get(ctx, "k").await?.map(|b| b.into_bytes()),
        Some(value)
    );

    blobstore.set_expiry(ctx, "k", BlobExpiry::Never).await?;
    assert!(
        blobstore
            .set_expiry(ctx, "missing", BlobExpiry::Never)
            .await
            .is_err()
    );
    Ok(())
}

#[cfg(fbcode_build)]
fn create_cache(fb: FacebookInit) -> Result<(), Error> {
    let config = cachelib::LruCacheConfig::new(128 * 1024 * 1024);
    cachelib::init_cache(fb, config)?;
    Ok(())
}

#[cfg(fbcode_build)]
#[mononoke::fbinit_test]
async fn test_cache_blob_maybe_zstd(fb: FacebookInit) -> Result<(), Error> {
    cache_blob_tests(fb, true).await
}

#[cfg(fbcode_build)]
#[mononoke::fbinit_test]
async fn test_cache_blob_no_zstd(fb: FacebookInit) -> Result<(), Error> {
    cache_blob_tests(fb, false).await
}

#[cfg(fbcode_build)]
async fn cache_blob_tests(fb: FacebookInit, expect_zstd: bool) -> Result<(), Error> {
    let options = cacheblob::CachelibBlobstoreOptions::new_eager(Some(expect_zstd));
    let suffix = if expect_zstd { "_maybe_zstd" } else { "_raw" };

    let ctx = CoreContext::test_mock(fb);
    borrowed!(ctx);
    create_cache(fb)?;
    let blob_pool = Arc::new(cachelib::get_or_create_pool(
        &["blob_pool", suffix].concat(),
        20 * 1024 * 1024,
    )?);
    let presence_pool = Arc::new(cachelib::get_or_create_pool(
        &["presence_pool", suffix].concat(),
        20 * 1024 * 1024,
    )?);

    let inner = Arc::new(Memblob::new(PutBehaviour::Overwrite));
    let cache_blob =
        cacheblob::new_cachelib_blobstore(inner.clone(), blob_pool.clone(), presence_pool, options);

    let small_key = "small_key";
    let value = BlobstoreBytes::from_bytes(Bytes::copy_from_slice(b"smalldata"));
    cache_blob
        .put(ctx, small_key.to_owned(), value.clone())
        .await?;

    // Peek into cachelib to check its as expected
    let cachelib_len = blob_pool
        .get(small_key)
        .map(|bytes| bytes.map(|b| b.len()))?;
    assert!(cachelib_len.is_some());
    assert!(
        cachelib_len.unwrap() > value.as_bytes().len(),
        "Expected cachelib value to be larger due to framing"
    );

    assert_eq!(
        cache_blob
            .get(ctx, small_key)
            .await?
            .map(|bytes| bytes.into_bytes()),
        Some(value)
    );

    let large_key = "large_key";
    let size = 5 * 1024 * 1024;
    let mut large_value = Vec::with_capacity(size);
    large_value.resize(size, b'a');
    let large_value = BlobstoreBytes::from_bytes(large_value);

    cache_blob
        .put(ctx, large_key.to_owned(), large_value.clone())
        .await?;

    // Peek into cachelib to check its as expected
    let cachelib_len = blob_pool
        .get(large_key)
        .map(|bytes| bytes.map(|b| b.len()))?;

    if expect_zstd {
        assert!(cachelib_len.is_some());
        assert!(
            cachelib_len < Some(large_value.len()),
            "Expected cachelib value to be smaller due to compression"
        );
    } else {
        assert!(
            cachelib_len.is_none(),
            "Cachelib value is too large, so should not be in cachelib"
        );
    }

    // Check that inner blob is same size after put
    let inner_blob = inner.get(ctx, large_key).await?;
    assert_eq!(
        inner_blob.map(|b| b.as_bytes().len()),
        Some(large_value.len())
    );

    // Check that blob is the same when read through cache_blob's cachelib
    // layer
    assert_eq!(
        cache_blob
            .get(ctx, large_key)
            .await?
            .map(|bytes| bytes.into_bytes()),
        Some(large_value)
    );

    Ok(())
}
