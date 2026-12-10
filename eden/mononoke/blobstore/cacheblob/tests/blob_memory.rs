/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

//! The blob cache holds no more heap than its pools were given, also for
//! large blobs that are cached in compressed form.

use std::alloc::GlobalAlloc;
use std::alloc::Layout;
use std::alloc::System;
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use anyhow::Result;
use async_trait::async_trait;
use blobstore::Blobstore;
use blobstore::BlobstoreBytes;
use blobstore::BlobstoreGetData;
use blobstore::OverwriteStatus;
use blobstore::PutBehaviour;
use cacheblob::CachelibBlobstoreOptions;
use cacheblob::new_cachelib_blobstore_no_lease;
use context::CoreContext;
use fbinit::FacebookInit;

struct Counting;

static ALLOCATED: AtomicUsize = AtomicUsize::new(0);

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ALLOCATED.fetch_add(layout.size(), Ordering::Relaxed);
        unsafe { System.alloc(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        ALLOCATED.fetch_sub(layout.size(), Ordering::Relaxed);
        unsafe { System.dealloc(ptr, layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        ALLOCATED.fetch_add(new_size, Ordering::Relaxed);
        ALLOCATED.fetch_sub(layout.size(), Ordering::Relaxed);
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static GLOBAL: Counting = Counting;

const MIB: usize = 1024 * 1024;

/// A store that keeps nothing, so that what stays allocated is the cache's.
#[derive(Debug)]
struct Null;

impl std::fmt::Display for Null {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "Null")
    }
}

#[async_trait]
impl Blobstore for Null {
    async fn get<'a>(
        &'a self,
        _ctx: &'a CoreContext,
        _key: &'a str,
    ) -> Result<Option<BlobstoreGetData>> {
        Ok(None)
    }

    async fn put_explicit<'a>(
        &'a self,
        _ctx: &'a CoreContext,
        _key: String,
        _value: BlobstoreBytes,
        _put_behaviour: PutBehaviour,
    ) -> Result<OverwriteStatus> {
        Ok(OverwriteStatus::NotChecked)
    }

    async fn put_with_status<'a>(
        &'a self,
        _ctx: &'a CoreContext,
        _key: String,
        _value: BlobstoreBytes,
    ) -> Result<OverwriteStatus> {
        Ok(OverwriteStatus::NotChecked)
    }

    async fn unlink<'a>(&'a self, _ctx: &'a CoreContext, _key: &'a str) -> Result<()> {
        Ok(())
    }
}

#[fbinit::test]
async fn large_compressible_blobs_stay_within_the_pool(fb: FacebookInit) -> Result<()> {
    cachelib::init_cache(fb, cachelib::LruCacheConfig::new(256 * MIB))?;
    let blob_pool = Arc::new(cachelib::get_or_create_pool("blobstore-blobs", 64 * MIB)?);
    let presence_pool = Arc::new(cachelib::get_or_create_pool("blobstore-presence", 8 * MIB)?);
    let ctx = CoreContext::test_mock(fb);
    // What a server builds with --cache-mode=local-only, except that cache
    // writes are awaited.
    let store = new_cachelib_blobstore_no_lease(
        Null,
        blob_pool,
        presence_pool,
        CachelibBlobstoreOptions::new_eager(None),
    );
    let before = ALLOCATED.load(Ordering::Relaxed);
    for i in 0..20 {
        let line = format!("line {i} of a large text file\n").into_bytes();
        let blob: Vec<u8> = line.iter().copied().cycle().take(16 * MIB).collect();
        store
            .put(&ctx, format!("key{i}"), BlobstoreBytes::from_bytes(blob))
            .await?;
    }
    let mut cached = 0;
    for i in 0..20 {
        if store.get(&ctx, &format!("key{i}")).await?.is_some() {
            cached += 1;
        }
    }
    let held = ALLOCATED.load(Ordering::Relaxed).saturating_sub(before);
    // The blobs are cached in their compressed form, which is small.
    assert_eq!(cached, 20);
    assert!(held <= 72 * MIB, "20 blobs of 16 MiB held {held} bytes");
    Ok(())
}
