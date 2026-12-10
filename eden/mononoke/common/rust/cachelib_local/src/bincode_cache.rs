/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

//! Typed entries, stored in a pool as bincode.

use std::time::Duration;

use anyhow::Result;
use bytes::Bytes;

use crate::VolatileLruCachePool;

pub fn get_cached<T>(cache_pool: &VolatileLruCachePool, cache_key: &String) -> Result<Option<T>>
where
    T: bincode::Decode<()>,
{
    // An entry that does not decode is a miss: the caller reads the source.
    Ok(cache_pool.get(cache_key)?.and_then(|bytes| {
        bincode::decode_from_slice(&bytes, bincode::config::standard())
            .ok()
            .map(|(entry, _)| entry)
    }))
}

/// Returns `false` if the entry was not inserted, which is the case when the
/// key is already cached.
pub fn set_cached<T>(
    cache_pool: &VolatileLruCachePool,
    cache_key: &str,
    entry: &T,
    ttl: Option<Duration>,
) -> Result<bool>
where
    T: bincode::Encode,
{
    let bytes = bincode::encode_to_vec(entry, bincode::config::standard())?;
    cache_pool.set_with_ttl(cache_key, Bytes::from(bytes), ttl)
}

/// Inserts the entry, replacing what is cached under the key.
pub fn set_or_replace_cached<T>(
    cache_pool: &VolatileLruCachePool,
    cache_key: &str,
    entry: &T,
    ttl: Option<Duration>,
) -> Result<()>
where
    T: bincode::Encode,
{
    let bytes = bincode::encode_to_vec(entry, bincode::config::standard())?;
    cache_pool.set_or_replace_with_ttl(cache_key, Bytes::from(bytes), ttl)?;
    Ok(())
}
