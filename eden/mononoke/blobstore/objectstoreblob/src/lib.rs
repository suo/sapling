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
//! * `file:///directory`: one file per blob under `directory/blobs`.
//! * `memory://name`: process memory, for tests.
//!
//! Every form behaves the same way:
//!
//! * `PutBehaviour::IfAbsent` is the store's own create-if-absent, so of
//!   several concurrent writers of one key exactly one writes.
//! * Keys can be any non-empty string; see [`key`] for how they become
//!   object names. Stores limit the length of a name, the strictest being a
//!   local directory at about 240 bytes.
//! * Keys can be enumerated by range, a page at a time.
//! * Blobs do not expire: `BlobstoreWithExpiry` is not implemented, so an
//!   ephemeral store on this blobstore refuses expiry requests and has to
//!   delete its blobs itself.
//!
//! Credentials are never part of the configuration: they come from the
//! environment the process runs in (workload identity, instance metadata,
//! credential files named by the usual environment variables).
//!
//! Requests are limited to a configurable number in flight, time out per
//! attempt, and are retried with backoff when the failure is transient.

mod client;
mod enumerate;
pub mod key;
mod location;
mod request;
mod store;

pub use crate::location::Location;
pub use crate::location::ObjectStoreOptions;
pub use crate::store::ObjectStoreBlob;
