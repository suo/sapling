/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

//! A blobstore backed by an object store, selected by URL:
//!
//! * `gs://bucket/prefix` and `s3://bucket/prefix`: one object per blob,
//!   named `prefix/<encoded key>`.
//! * `file:///directory`: one file per blob under `directory/objects`. Meant
//!   for tests and single-machine set-ups: writes are not synced to disk, and
//!   a file that was being written when the process died is left in
//!   `directory/staging`.
//! * `memory://name`: process memory, for tests.
//!
//! # What every form does
//!
//! * `PutBehaviour::IfAbsent` is the store's own create-if-absent, so of
//!   several concurrent writers of one key exactly one writes.
//! * Keys can be any non-empty string; see [`key`] for how they become
//!   object names. Stores limit the length of a name, the strictest being a
//!   local directory at about 240 bytes.
//! * Keys can be enumerated by range, a page at a time. Objects whose names
//!   are not encoded keys are passed over.
//!
//! # What it does not do
//!
//! * Blob expiry. `BlobstoreWithExpiry` is not implemented, so an ephemeral
//!   store built on this blobstore refuses expiry requests instead of
//!   pretending to honour them. Run it with bubble deletion set to mark and
//!   delete, leave blob TTLs off, and do not give the bucket a lifecycle rule
//!   that deletes by age: such a rule would also delete the blobs of
//!   snapshots that were extended or kept.
//! * Links. `copy` stores a second, full copy of the blob. Packing blobs
//!   together relies on links, so the packer refuses this blobstore.
//! * Nesting. One store's prefix must not continue another's (`bucket/a` and
//!   `bucket/a/b`): some services reached with `s3://` cannot keep an object
//!   named `a/b` beside objects under `a/b/`, and then list nothing for the
//!   inner store. Sibling prefixes are fine.
//!
//! # Checks when a store is opened
//!
//! The URL and options are checked before anything else, and a mistake is an
//! error then. [`ObjectStoreBlob::open`] also asks the store for one name
//! under the prefix, which fails for a bucket that does not exist, an
//! endpoint that does not answer and credentials that are refused. When the
//! process may write, it creates a scratch object twice and expects the
//! second attempt to be refused, which catches a service that ignores the
//! create-if-absent condition. Scratch objects are named `%check.<unique>`
//! and removed at once; one left behind by a process that died in between
//! is safe to delete.
//!
//! A store answers "no such object" for a bucket that does not exist, too.
//! So "absent" is only reported if the answer to a request sent in the last
//! 30 seconds showed that the bucket is there. Otherwise the store is asked
//! first, once for all the blobs found absent at that time; if that fails,
//! so do they all.
//!
//! # Credentials
//!
//! Credentials are never part of the configuration: they come from the
//! environment the process runs in (workload identity, instance metadata,
//! credential files named by the usual environment variables). The identity
//! needs to read, create, delete and list objects. Without permission to
//! list, a store may answer "forbidden" for a missing object, and every
//! "is it there?" becomes an error.
//!
//! Nothing is added to what the transport does for integrity: use an
//! `https://` endpoint outside tests.
//!
//! # Requests
//!
//! At most `num_concurrent_operations` requests (100 by default) are in
//! flight; a request that waits five minutes for a slot fails. Each attempt
//! has `request_timeout` (60 s by default) to finish, an upload one more
//! second per MiB; a download may take as long as it needs while data keeps
//! arriving within that time. Transient failures are retried with backoff.
//! A request whose caller goes away is abandoned.
//!
//! An attempt that timed out may still reach the store later. For a
//! create-if-absent put that is harmless and the put is retried, unless the
//! key is unlinked in between: the late attempt then brings it back. A put
//! that replaces a blob, and an unlink, are not retried after a timeout and
//! fail instead, because a late first attempt could replace or remove
//! something written after it; the caller then knows the outcome is open.
//!
//! A lost connection, silence, an answer that breaks off and a server error
//! are all failures of the request. None of them makes a blob look absent,
//! a read return other bytes than were stored, or a write look done. A blob
//! whose answer does not announce its length is refused, since nothing
//! could tell whether it is whole.
//!
//! A request that fails for good is an error for the caller and a warning
//! in the log, at most one line a second.

mod client;
mod enumerate;
#[cfg(test)]
mod faults;
pub mod key;
mod location;
mod request;
mod store;
#[cfg(test)]
mod stub;

pub use crate::location::Location;
pub use crate::location::ObjectStoreOptions;
pub use crate::store::ObjectStoreBlob;
