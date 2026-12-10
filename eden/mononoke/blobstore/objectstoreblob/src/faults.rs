/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

//! What the blobstore makes of a store whose answers go wrong: lost
//! connections, no answer in time, answers cut short, server errors. An
//! operation may then fail, but it must never report what is not so: a blob
//! as absent that is there, a blob with other bytes than were stored, a put
//! or an unlink as done that was not.

use std::collections::BTreeSet;
use std::collections::HashSet;
use std::sync::Mutex;
use std::time::Duration;

use anyhow::Result;
use blobstore::Blobstore;
use blobstore::BlobstoreBytes;
use blobstore::BlobstoreIsPresent;
use blobstore::BlobstoreKeyParam;
use blobstore::BlobstoreKeySource;
use blobstore::OverwriteStatus;
use blobstore::PutBehaviour;
use context::CoreContext;
use fbinit::FacebookInit;
use mononoke_macros::mononoke;

use crate::location::ObjectStoreOptions;
use crate::store::ObjectStoreBlob;
use crate::stub::Fault;
use crate::stub::Reply;
use crate::stub::Request;
use crate::stub::Stub;
use crate::stub::StubBucket;

const URL: &str = "s3://bucket/prefix";
/// How long the blobstore waits for an answer.
const PATIENCE: Duration = Duration::from_millis(250);
/// How long a store that is too slow takes to answer.
const TOO_LATE: Duration = Duration::from_millis(1000);

/// What goes wrong with a request.
#[derive(Clone, Copy, Debug)]
enum Trouble {
    /// The store acts on the request, and its answer breaks off.
    Broken(Fault),
    /// The connection is lost before the request reaches the store.
    Lost(Fault),
    /// The store acts on the request, and answers too late.
    Late,
    /// The request reaches nobody, and nothing answers.
    Unanswered,
    /// The service answers with this status instead of acting.
    Refused(u16),
    /// The store acts on the request, and the service answers with this
    /// status all the same.
    Failed(u16),
}

/// Which requests go wrong.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Often {
    Always,
    /// Each request the first time it is made; sent again, it is answered
    /// as it should be. Operations that run at the same time must not send
    /// the same request: they would race for the answer that goes wrong.
    Once,
}

/// What makes two requests the same: method, target, and whether the write
/// is conditional.
fn kind(request: &Request) -> (String, String, bool) {
    let conditional = request.header("if-none-match").is_some();
    (request.method.clone(), request.target.clone(), conditional)
}

fn troubled(bucket: &StubBucket, trouble: Trouble, often: Often) -> Stub {
    let bucket = bucket.clone();
    let seen = Mutex::new(HashSet::new());
    Stub::start(move |request| {
        let first_time = seen.lock().expect("lock poisoned").insert(kind(request));
        if often == Often::Once && !first_time {
            return bucket.respond(request);
        }
        match trouble {
            Trouble::Broken(fault) => bucket.respond(request).broken(fault),
            Trouble::Lost(fault) => Reply::status(200).broken(fault),
            Trouble::Late => bucket.respond(request).delayed(TOO_LATE),
            Trouble::Unanswered => Reply::status(200).delayed(TOO_LATE).broken(Fault::Closed),
            Trouble::Refused(status) => Reply::status(status),
            Trouble::Failed(status) => {
                bucket.respond(request);
                Reply::status(status)
            }
        }
    })
}

/// Bytes that are long enough to be cut in two, and tell where they are from.
fn bytes(of: &str) -> Vec<u8> {
    of.bytes().cycle().take(1000 + of.len()).collect()
}

fn blob(of: &str) -> BlobstoreBytes {
    BlobstoreBytes::from_bytes(bytes(of))
}

fn store(stub: &Stub, max_retries: u32, write_check_passed: bool) -> Result<ObjectStoreBlob> {
    let options = ObjectStoreOptions {
        endpoint: Some(stub.endpoint()),
        region: Some("us-east-1".to_string()),
        anonymous: true,
        request_timeout: Some(PATIENCE),
        max_retries: Some(max_retries),
        ..Default::default()
    };
    let store = ObjectStoreBlob::prepare(URL, options, PutBehaviour::IfAbsent)?;
    Ok(if write_check_passed {
        store.write_check_passed()
    } else {
        store
    })
}

/// Run every kind of operation against a store in `trouble`, and hold each
/// outcome against what the bucket really contains. Every operation has a
/// key of its own.
async fn nothing_untrue(
    ctx: &CoreContext,
    trouble: Trouble,
    often: Often,
    max_retries: u32,
) -> Result<()> {
    let case = format!("{trouble:?}, {often:?}, {max_retries} retries");
    let bucket = StubBucket::new("bucket");
    let stored = |key: &str| bucket.object(&format!("prefix/{key}"));
    for key in ["held", "source", "kept", "replaced", "logged", "removed"] {
        bucket.insert(&format!("prefix/{key}"), &bytes(key));
    }
    let stub = troubled(&bucket, trouble, often);
    let store = store(&stub, max_retries, true)?;
    let put = |key: &'static str, behaviour| {
        store.put_explicit(ctx, key.to_string(), blob("new"), behaviour)
    };

    let (
        got_held,
        got_nothing,
        held_present,
        nothing_present,
        created,
        kept,
        replaced,
        written,
        logged,
        copied,
        removed,
        gone,
    ) = futures::join!(
        store.get(ctx, "held"),
        store.get(ctx, "nothing"),
        store.is_present(ctx, "held"),
        store.is_present(ctx, "nothing"),
        put("created", PutBehaviour::IfAbsent),
        put("kept", PutBehaviour::IfAbsent),
        put("replaced", PutBehaviour::Overwrite),
        put("written", PutBehaviour::Overwrite),
        put("logged", PutBehaviour::OverwriteAndLog),
        store.copy(ctx, "source", "copied".to_string()),
        store.unlink(ctx, "removed"),
        store.unlink(ctx, "gone"),
    );
    let listed = store.enumerate(ctx, &BlobstoreKeyParam::from(..)).await;

    // No request was sent by two operations. Without retries each is sent
    // once, apart from the check that the bucket is there, which every
    // lookup that finds nothing may make.
    if max_retries == 0 {
        let mut sent = HashSet::new();
        for request in stub.requests() {
            let bucket_check = request.query("max-keys").as_deref() == Some("1");
            assert!(
                bucket_check || sent.insert(kind(&request)),
                "{case}: {} {} was sent twice",
                request.method,
                request.target
            );
        }
    }

    // A blob that is there is never absent, and never has other bytes.
    let got_held = got_held.map(|data| data.map(|data| data.into_raw_bytes()));
    match &got_held {
        Ok(Some(found)) => assert!(*found == bytes("held"), "{case}: wrong bytes"),
        Ok(None) => panic!("{case}: a blob that is there was reported absent"),
        Err(_) => {}
    }
    assert!(
        !matches!(held_present, Ok(BlobstoreIsPresent::Absent)),
        "{case}: a blob that is there was reported not present"
    );
    // A blob that is not there is never found.
    assert!(!matches!(got_nothing, Ok(Some(_))), "{case}");
    assert!(
        !matches!(nothing_present, Ok(BlobstoreIsPresent::Present)),
        "{case}"
    );

    // A put that is reported done left exactly its bytes; one that failed
    // left either nothing of itself or all of it.
    let new = Some(bytes("new"));
    match created {
        Ok(_) => assert!(stored("created") == new, "{case}: created"),
        Err(_) => assert!(
            stored("created").is_none() || stored("created") == new,
            "{case}"
        ),
    }
    match replaced {
        Ok(_) => assert!(stored("replaced") == new, "{case}: replaced"),
        Err(_) => assert!(
            stored("replaced") == new || stored("replaced") == Some(bytes("replaced")),
            "{case}"
        ),
    }
    match written {
        Ok(_) => assert!(stored("written") == new, "{case}: written"),
        Err(_) => assert!(
            stored("written").is_none() || stored("written") == new,
            "{case}"
        ),
    }
    match logged {
        Ok(_) => assert!(stored("logged") == new, "{case}: logged"),
        Err(_) => assert!(
            stored("logged") == new || stored("logged") == Some(bytes("logged")),
            "{case}"
        ),
    }
    // A copy that is reported done is the whole blob.
    match copied {
        Ok(()) => assert!(stored("copied") == Some(bytes("source")), "{case}: copied"),
        Err(_) => assert!(
            stored("copied").is_none() || stored("copied") == Some(bytes("source")),
            "{case}"
        ),
    }
    // A put that may not replace never does, and never says it wrote.
    assert!(!matches!(kept, Ok(OverwriteStatus::New)), "{case}: kept");
    assert!(stored("kept") == Some(bytes("kept")), "{case}: kept");

    // An unlink that is reported done removed the blob; unlinking a blob
    // that is not there is never reported done.
    if removed.is_ok() {
        assert!(stored("removed").is_none(), "{case}: removed");
    }
    assert!(gone.is_err(), "{case}: gone");

    // A listing that is reported done has every key.
    if let Ok(listed) = &listed {
        let all: BTreeSet<String> = bucket
            .keys()
            .iter()
            .map(|name| name.trim_start_matches("prefix/").to_string())
            .collect();
        let listed: BTreeSet<String> = listed.keys.iter().cloned().collect();
        assert!(listed == all, "{case}: listed {listed:?} of {all:?}");
    }

    // A blob whose length the answer does not announce is refused, cut
    // short or whole: nothing could tell the two apart.
    let unannounced = matches!(
        trouble,
        Trouble::Broken(Fault::CutChunked | Fault::CutUnannounced)
    );
    if unannounced {
        let refused = got_held.as_ref().map(|_| ()).unwrap_err();
        assert!(
            format!("{refused:#}").contains("does not contain file content length"),
            "{case}: {refused:#}"
        );
    }

    // Where sending a request again helps, the operation succeeds.
    if often == Often::Once && max_retries >= 3 && !unannounced {
        assert!(matches!(got_held, Ok(Some(_))), "{case}: get");
        assert!(matches!(got_nothing, Ok(None)), "{case}: get of nothing");
        assert!(
            matches!(held_present, Ok(BlobstoreIsPresent::Present)),
            "{case}"
        );
        assert!(
            matches!(nothing_present, Ok(BlobstoreIsPresent::Absent)),
            "{case}"
        );
        assert!(created.is_ok(), "{case}: created {created:?}");
        assert!(
            matches!(kept, Ok(OverwriteStatus::Prevented)),
            "{case}: kept {kept:?}"
        );
        assert!(listed.is_ok(), "{case}: listing");
        // A request that replaces or removes is not sent again once it has
        // gone unanswered, so it only succeeds if the failure was plain.
        if !matches!(trouble, Trouble::Late | Trouble::Unanswered) {
            assert!(logged.is_ok(), "{case}: logged {logged:?}");
            assert!(copied.is_ok(), "{case}: copied {copied:?}");
            assert!(replaced.is_ok(), "{case}: replaced {replaced:?}");
            assert!(written.is_ok(), "{case}: written {written:?}");
            assert!(removed.is_ok(), "{case}: removed {removed:?}");
        }
    }
    Ok(())
}

/// The check before the first write is subject to the same trouble: a put
/// that is reported done still left exactly its bytes.
async fn first_put_is_true(ctx: &CoreContext, trouble: Trouble, often: Often) -> Result<()> {
    let case = format!("{trouble:?}, {often:?}, first put");
    let bucket = StubBucket::new("bucket");
    let stub = troubled(&bucket, trouble, often);
    let store = store(&stub, 3, false)?;
    let put = store
        .put_explicit(
            ctx,
            "created".to_string(),
            blob("new"),
            PutBehaviour::IfAbsent,
        )
        .await;
    let stored = bucket.object("prefix/created");
    match put {
        Ok(_) => assert!(stored == Some(bytes("new")), "{case}"),
        Err(_) => assert!(stored.is_none() || stored == Some(bytes("new")), "{case}"),
    }
    Ok(())
}

async fn nothing_untrue_under(fb: FacebookInit, trouble: Trouble) -> Result<()> {
    let ctx = CoreContext::test_mock(fb);
    for often in [Often::Always, Often::Once] {
        for max_retries in [0, 3] {
            nothing_untrue(&ctx, trouble, often, max_retries).await?;
        }
        first_put_is_true(&ctx, trouble, often).await?;
    }
    Ok(())
}

macro_rules! fault_tests {
    ($($name: ident => $trouble: expr,)*) => {
        $(
            #[mononoke::fbinit_test]
            async fn $name(fb: FacebookInit) -> Result<()> {
                nothing_untrue_under(fb, $trouble).await
            }
        )*
    };
}

fault_tests! {
    connection_closed_before_the_store_acts => Trouble::Lost(Fault::Closed),
    connection_reset_before_the_store_acts => Trouble::Lost(Fault::Reset),
    connection_closed_after_the_store_acted => Trouble::Broken(Fault::Closed),
    connection_reset_after_the_store_acted => Trouble::Broken(Fault::Reset),
    no_answer_and_the_store_never_acts => Trouble::Unanswered,
    answer_too_late_after_the_store_acted => Trouble::Late,
    answer_cut_short => Trouble::Broken(Fault::Cut),
    chunked_answer_cut_short => Trouble::Broken(Fault::CutChunked),
    answer_of_unannounced_length_cut_short => Trouble::Broken(Fault::CutUnannounced),
    server_error_before_the_store_acts => Trouble::Refused(500),
    unavailable_before_the_store_acts => Trouble::Refused(503),
    server_error_after_the_store_acted => Trouble::Failed(500),
}
