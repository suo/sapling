/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

//! The heap a pool holds stays within the size it was given, whatever the
//! buffers behind the values handed to it.

use std::alloc::GlobalAlloc;
use std::alloc::Layout;
use std::alloc::System;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use bytes::Bytes;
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

fn held_since(before: usize) -> usize {
    ALLOCATED.load(Ordering::Relaxed).saturating_sub(before)
}

// One test: the allocator's count is process-wide.
#[fbinit::test]
fn pools_hold_no_more_than_their_size(fb: FacebookInit) -> anyhow::Result<()> {
    cachelib_local::init_cache(fb, cachelib_local::LruCacheConfig::new(1024 * MIB))?;

    // Small entries, as a mapping pool holds: a 74-byte key, a 1-byte value,
    // each read once so that its value is shared.
    let before = ALLOCATED.load(Ordering::Relaxed);
    let pool = cachelib_local::get_or_create_volatile_pool("small", 32 * MIB)?;
    let mut most = 0;
    for i in 0..1_000_000u64 {
        let key = format!("repo0000.{:064x}", i);
        pool.set(&key, Bytes::from(vec![1u8]))?;
        assert!(pool.get(&key)?.is_some());
        most = most.max(held_since(before));
    }
    assert!(most <= 32 * MIB, "small entries held {most} bytes");
    // The charge is not far above what is held either.
    assert!(most >= 16 * MIB, "small entries held {most} bytes");

    // Values in buffers larger than they are.
    let before = ALLOCATED.load(Ordering::Relaxed);
    let pool = cachelib_local::get_or_create_pool("roomy", 64 * MIB)?;
    for i in 0..200u32 {
        let mut value = Vec::with_capacity(8 * MIB);
        value.extend_from_slice(&[7u8; 64 * 1024]);
        assert!(pool.set(i.to_be_bytes(), Bytes::from(value))?);
    }
    let held = held_since(before);
    assert!(held <= 64 * MIB, "roomy buffers held {held} bytes");

    // Values that are slices of larger buffers.
    let before = ALLOCATED.load(Ordering::Relaxed);
    let pool = cachelib_local::get_or_create_pool("slices", 64 * MIB)?;
    for i in 0..200u32 {
        let buffer = Bytes::from(vec![7u8; 4 * MIB]);
        assert!(pool.set(i.to_be_bytes(), buffer.slice(0..1024))?);
    }
    let held = held_since(before);
    assert!(held <= 64 * MIB, "slices held {held} bytes");

    // A pool created when nothing is left holds nothing and fails nothing.
    let rest = cachelib_local::get_available_space()?;
    let _filler = cachelib_local::get_or_create_pool("filler", rest)?;
    let empty = cachelib_local::get_or_create_volatile_pool("empty", 10 * MIB)?;
    assert_eq!(empty.get_size()?, 0);
    assert!(!empty.set("key", Bytes::from_static(b"value"))?);
    assert!(!empty.set_or_replace("key", Bytes::from_static(b"value"))?);
    assert_eq!(empty.get("key")?, None);
    Ok(())
}
