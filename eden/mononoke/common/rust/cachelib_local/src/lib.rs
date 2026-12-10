/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

//! A bounded in-process cache with the interface of the `cachelib` crate.
//!
//! Open source builds have no cachelib. This crate stands in for it so that
//! the callers written against cachelib pools cache in process memory: one
//! cache of a fixed size, divided into named pools, each evicting its least
//! recently used entries when full. Until `init_cache` is called there are
//! no pools, which is how the callers see caching as disabled.

#![deny(warnings)]

pub mod bincode_cache;
mod pool;

use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::OnceLock;

use anyhow::Result;
use anyhow::bail;
use fbinit::FacebookInit;

pub use crate::pool::LruCachePool;
pub use crate::pool::VolatileLruCachePool;

/// What `init_cache` takes: the size of the whole cache.
pub struct LruCacheConfig {
    size_bytes: usize,
}

impl LruCacheConfig {
    pub fn new(size_bytes: usize) -> Self {
        Self { size_bytes }
    }
}

struct Cache {
    size_bytes: usize,
    pools: Mutex<HashMap<String, LruCachePool>>,
}

static CACHE: OnceLock<Cache> = OnceLock::new();

/// Create the process-wide cache, whose size the pools created later share.
/// The first call decides; later ones change nothing.
pub fn init_cache(_fb: FacebookInit, config: LruCacheConfig) -> Result<()> {
    CACHE.get_or_init(|| Cache {
        size_bytes: config.size_bytes,
        pools: Mutex::new(HashMap::new()),
    });
    Ok(())
}

pub fn init_cacheadmin() -> Result<()> {
    Ok(())
}

/// The part of the cache that no pool has claimed yet.
pub fn get_available_space() -> Result<usize> {
    let Some(cache) = CACHE.get() else {
        return Ok(0);
    };
    let pools = cache.pools.lock().expect("poisoned lock");
    let claimed: usize = pools.values().map(|pool| pool.capacity()).sum();
    Ok(cache.size_bytes.saturating_sub(claimed))
}

/// The pool of that name, created with `pool_bytes` if it does not exist. A
/// new pool gets at most the space that is still available.
pub fn get_or_create_pool(pool_name: &str, pool_bytes: usize) -> Result<LruCachePool> {
    let Some(cache) = CACHE.get() else {
        bail!("the cache is not initialized");
    };
    let mut pools = cache.pools.lock().expect("poisoned lock");
    if let Some(pool) = pools.get(pool_name) {
        return Ok(pool.clone());
    }
    let claimed: usize = pools.values().map(|pool| pool.capacity()).sum();
    let available = cache.size_bytes.saturating_sub(claimed);
    let pool = LruCachePool::new(pool_name, pool_bytes.min(available));
    pools.insert(pool_name.to_owned(), pool.clone());
    Ok(pool)
}

pub fn get_or_create_volatile_pool(
    pool_name: &str,
    pool_bytes: usize,
) -> Result<VolatileLruCachePool> {
    Ok(VolatileLruCachePool::new(get_or_create_pool(
        pool_name, pool_bytes,
    )?))
}

/// An existing pool, by name.
pub fn get_pool(pool_name: &str) -> Option<LruCachePool> {
    let cache = CACHE.get()?;
    let pools = cache.pools.lock().expect("poisoned lock");
    pools.get(pool_name).cloned()
}

/// An existing pool, by name.
pub fn get_volatile_pool(pool_name: &str) -> Result<Option<VolatileLruCachePool>> {
    Ok(get_pool(pool_name).map(VolatileLruCachePool::new))
}

#[cfg(test)]
mod tests {
    use bytes::Bytes;

    use super::*;

    // One test: the cache is process-wide and is initialized once.
    #[fbinit::test]
    fn pools_share_the_cache(fb: FacebookInit) -> Result<()> {
        assert!(get_pool("blobs").is_none());
        assert!(get_volatile_pool("blobs")?.is_none());
        assert!(get_or_create_pool("blobs", 1024).is_err());
        assert_eq!(get_available_space()?, 0);

        init_cache(fb, LruCacheConfig::new(1000))?;
        init_cache(fb, LruCacheConfig::new(5000))?;
        assert_eq!(get_available_space()?, 1000);
        let mapping = get_or_create_volatile_pool("mapping", 300)?;
        assert_eq!(mapping.get_size()?, 300);
        assert_eq!(get_available_space()?, 700);
        // The existing pool is returned whatever size is asked for.
        assert_eq!(get_or_create_pool("mapping", 10)?.get_size()?, 300);
        // A pool cannot take more than what is left.
        assert_eq!(get_or_create_pool("blobs", 5000)?.get_size()?, 700);
        assert_eq!(get_available_space()?, 0);

        assert!(mapping.set("key", Bytes::from_static(b"value"))?);
        let same = get_volatile_pool("mapping")?.expect("pool exists");
        assert_eq!(same.get("key")?, Some(Bytes::from_static(b"value")));
        assert_eq!(get_pool("blobs").expect("pool exists").get("key")?, None);

        bincode_cache::set_cached(&mapping, "typed", &(7u64, "seven".to_owned()), None)?;
        let typed: Option<(u64, String)> =
            bincode_cache::get_cached(&mapping, &"typed".to_owned())?;
        assert_eq!(typed, Some((7, "seven".to_owned())));
        assert!(!bincode_cache::set_cached(&mapping, "typed", &(8u64, String::new()), None)?);
        bincode_cache::set_or_replace_cached(&mapping, "typed", &(8u64, String::new()), None)?;
        let typed: Option<(u64, String)> =
            bincode_cache::get_cached(&mapping, &"typed".to_owned())?;
        assert_eq!(typed, Some((8, String::new())));
        Ok(())
    }
}
