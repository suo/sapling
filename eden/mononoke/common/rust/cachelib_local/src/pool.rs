/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

use std::hash::BuildHasher;
use std::hash::RandomState;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;
use std::time::Instant;

use anyhow::Result;
use bytes::Buf;
use bytes::Bytes;
use linked_hash_map::LinkedHashMap;

/// Largest value a pool stores, as in cachelib.
pub const MAX_VALUE_BYTES: usize = 4 * 1024 * 1024;
/// Memory charged to an entry on top of its key and value: the map's node
/// and slot, the reference count of a value that has been read, and what
/// the allocator adds to the entry's four allocations.
const ENTRY_OVERHEAD_BYTES: usize = 200;
const MAX_SHARDS: usize = 16;
/// A shard holds at least two values of the largest size.
const MIN_SHARD_BYTES: usize = 2 * MAX_VALUE_BYTES;

struct Entry {
    value: Bytes,
    expires: Option<Instant>,
    charge: usize,
}

impl Entry {
    fn is_live(&self) -> bool {
        self.expires.is_none_or(|expires| Instant::now() < expires)
    }
}

/// Entries in order of use, least recently used first.
struct Shard {
    entries: LinkedHashMap<Box<[u8]>, Entry>,
    used_bytes: usize,
    capacity_bytes: usize,
}

impl Shard {
    fn remove(&mut self, key: &[u8]) {
        if let Some(entry) = self.entries.remove(key) {
            self.used_bytes -= entry.charge;
        }
    }
}

struct Inner {
    name: String,
    capacity_bytes: usize,
    shards: Vec<Mutex<Shard>>,
    hasher: RandomState,
}

/// A named part of the cache with its own share of the memory. Clones share
/// the entries.
#[derive(Clone)]
pub struct LruCachePool {
    inner: Arc<Inner>,
}

impl LruCachePool {
    pub(crate) fn new(name: &str, capacity_bytes: usize) -> Self {
        let shard_count = (capacity_bytes / MIN_SHARD_BYTES).clamp(1, MAX_SHARDS);
        let shards = (0..shard_count)
            .map(|_| {
                Mutex::new(Shard {
                    entries: LinkedHashMap::new(),
                    used_bytes: 0,
                    capacity_bytes: capacity_bytes / shard_count,
                })
            })
            .collect();
        Self {
            inner: Arc::new(Inner {
                name: name.to_owned(),
                capacity_bytes,
                shards,
                hasher: RandomState::new(),
            }),
        }
    }

    pub fn name(&self) -> &str {
        &self.inner.name
    }

    pub(crate) fn capacity(&self) -> usize {
        self.inner.capacity_bytes
    }

    fn shard(&self, key: &[u8]) -> &Mutex<Shard> {
        let index = self.inner.hasher.hash_one(key) as usize % self.inner.shards.len();
        &self.inner.shards[index]
    }

    /// The value cached for a key, which becomes the most recently used.
    pub fn get<K>(&self, key: K) -> Result<Option<Bytes>>
    where
        K: AsRef<[u8]>,
    {
        let key = key.as_ref();
        let mut shard = self.shard(key).lock().expect("poisoned lock");
        let live = match shard.entries.get_refresh(key) {
            Some(entry) if entry.is_live() => return Ok(Some(entry.value.clone())),
            Some(_) => false,
            None => true,
        };
        if !live {
            shard.remove(key);
        }
        Ok(None)
    }

    /// Cache a value unless the key is cached already. Returns whether the
    /// value was stored; one too large for the pool is not.
    pub fn set<K, V>(&self, key: K, value: V) -> Result<bool>
    where
        K: AsRef<[u8]>,
        V: Buf,
    {
        self.insert(key.as_ref(), value, None, false)
    }

    /// Cache a value, replacing what the key had. Returns whether the value
    /// was stored.
    pub fn set_or_replace<K, V>(&self, key: K, value: V) -> Result<bool>
    where
        K: AsRef<[u8]>,
        V: Buf,
    {
        self.insert(key.as_ref(), value, None, true)
    }

    /// The memory this pool may use, in bytes.
    pub fn get_size(&self) -> Result<usize> {
        Ok(self.inner.capacity_bytes)
    }

    /// A lifetime of zero expires at once.
    fn insert<V: Buf>(
        &self,
        key: &[u8],
        mut value: V,
        ttl: Option<Duration>,
        replace: bool,
    ) -> Result<bool> {
        let len = value.remaining();
        let charge = key.len() + len + ENTRY_OVERHEAD_BYTES;
        let fits = len <= MAX_VALUE_BYTES;
        // A copy of exactly the value's size: the buffer handed in may be
        // larger than the value, or shared with other values, and the pool
        // would keep all of it alive while accounting for a part.
        let value = fits.then(|| {
            let mut copy = Vec::with_capacity(len);
            while value.has_remaining() {
                let chunk = value.chunk();
                copy.extend_from_slice(chunk);
                let copied = chunk.len();
                value.advance(copied);
            }
            Bytes::from(copy.into_boxed_slice())
        });

        let mut shard = self.shard(key).lock().expect("poisoned lock");
        let Some(value) = value.filter(|_| charge <= shard.capacity_bytes) else {
            // The key no longer has the value the caller wanted replaced.
            if replace {
                shard.remove(key);
            }
            return Ok(false);
        };
        if let Some(entry) = shard.entries.get(key) {
            if entry.is_live() && !replace {
                return Ok(false);
            }
            shard.remove(key);
        }
        while shard.used_bytes + charge > shard.capacity_bytes {
            match shard.entries.pop_front() {
                Some((_, evicted)) => shard.used_bytes -= evicted.charge,
                None => break,
            }
        }
        let entry = Entry {
            value,
            expires: ttl.map(|ttl| Instant::now() + ttl),
            charge,
        };
        shard.entries.insert(key.into(), entry);
        shard.used_bytes += charge;
        Ok(true)
    }

    #[cfg(test)]
    fn used_bytes(&self) -> usize {
        self.inner
            .shards
            .iter()
            .map(|shard| shard.lock().expect("poisoned lock").used_bytes)
            .sum()
    }
}

/// A pool whose entries do not outlive the process. All pools of this crate
/// are like that; the type exists because cachelib has both.
#[derive(Clone)]
pub struct VolatileLruCachePool {
    inner: LruCachePool,
}

impl VolatileLruCachePool {
    pub(crate) fn new(inner: LruCachePool) -> Self {
        Self { inner }
    }

    pub fn get<K>(&self, key: K) -> Result<Option<Bytes>>
    where
        K: AsRef<[u8]>,
    {
        self.inner.get(key)
    }

    pub fn set<K, V>(&self, key: K, value: V) -> Result<bool>
    where
        K: AsRef<[u8]>,
        V: Buf,
    {
        self.inner.set(key, value)
    }

    pub fn set_or_replace<K, V>(&self, key: K, value: V) -> Result<bool>
    where
        K: AsRef<[u8]>,
        V: Buf,
    {
        self.inner.set_or_replace(key, value)
    }

    pub fn get_size(&self) -> Result<usize> {
        self.inner.get_size()
    }

    /// As `set`; the entry stops being returned after `ttl`.
    pub(crate) fn set_with_ttl<K, V>(&self, key: K, value: V, ttl: Option<Duration>) -> Result<bool>
    where
        K: AsRef<[u8]>,
        V: Buf,
    {
        self.inner.insert(key.as_ref(), value, ttl, false)
    }

    /// As `set_or_replace`; the entry stops being returned after `ttl`.
    pub(crate) fn set_or_replace_with_ttl<K, V>(
        &self,
        key: K,
        value: V,
        ttl: Option<Duration>,
    ) -> Result<bool>
    where
        K: AsRef<[u8]>,
        V: Buf,
    {
        self.inner.insert(key.as_ref(), value, ttl, true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIB: usize = 1024 * 1024;

    fn value(len: usize, fill: u8) -> Bytes {
        Bytes::from(vec![fill; len])
    }

    #[test]
    fn set_does_not_overwrite_and_replace_does() -> Result<()> {
        let pool = LruCachePool::new("test", MIB);
        assert_eq!(pool.get("key")?, None);
        assert!(pool.set("key", value(10, 1))?);
        assert!(!pool.set("key", value(10, 2))?);
        assert_eq!(pool.get("key")?, Some(value(10, 1)));
        assert!(pool.set_or_replace("key", value(20, 3))?);
        assert_eq!(pool.get("key")?, Some(value(20, 3)));
        assert_eq!(pool.used_bytes(), 3 + 20 + ENTRY_OVERHEAD_BYTES);
        Ok(())
    }

    #[test]
    fn stays_within_its_size_and_evicts_the_least_recently_used() -> Result<()> {
        let pool = LruCachePool::new("test", MIB);
        let entry_bytes = 100 * 1024;
        for i in 0..10u8 {
            assert!(pool.set([i], value(entry_bytes, i))?);
        }
        // Ten fit. Reading the oldest makes the second oldest the next to go.
        assert_eq!(pool.get([0u8])?, Some(value(entry_bytes, 0)));
        for i in 10..100u8 {
            assert!(pool.set([i], value(entry_bytes, i))?);
            assert!(pool.used_bytes() <= MIB);
            if i == 10 {
                assert_eq!(pool.get([1u8])?, None);
                assert_eq!(pool.get([0u8])?, Some(value(entry_bytes, 0)));
            }
        }
        assert_eq!(pool.get([99u8])?, Some(value(entry_bytes, 99)));
        assert_eq!(pool.get([50u8])?, None);
        Ok(())
    }

    #[test]
    fn large_pools_stay_within_their_size_too() -> Result<()> {
        let size = 16 * MIN_SHARD_BYTES;
        let pool = LruCachePool::new("test", size);
        assert_eq!(pool.inner.shards.len(), MAX_SHARDS);
        let megabyte = value(MIB, 0);
        for i in 0..2000u32 {
            pool.set(i.to_be_bytes(), megabyte.clone())?;
            assert!(pool.used_bytes() <= size);
        }
        assert!(pool.used_bytes() > size / 2);
        Ok(())
    }

    #[test]
    fn refuses_values_that_are_too_large() -> Result<()> {
        let pool = LruCachePool::new("test", 64 * MIB);
        assert!(pool.set("fits", value(MAX_VALUE_BYTES, 0))?);
        assert!(!pool.set("too large", value(MAX_VALUE_BYTES + 1, 0))?);
        assert_eq!(pool.get("too large")?, None);

        let small = LruCachePool::new("small", 1024);
        assert!(!small.set("key", value(1024, 0))?);
        assert!(small.set("key", value(512, 0))?);
        Ok(())
    }

    #[test]
    fn a_refused_replacement_removes_the_old_value() -> Result<()> {
        let pool = LruCachePool::new("test", 64 * MIB);
        assert!(pool.set("key", value(10, 1))?);
        // A refused `set` leaves the key alone.
        assert!(!pool.set("key", value(MAX_VALUE_BYTES + 1, 2))?);
        assert_eq!(pool.get("key")?, Some(value(10, 1)));
        assert!(!pool.set_or_replace("key", value(MAX_VALUE_BYTES + 1, 2))?);
        assert_eq!(pool.get("key")?, None);
        assert_eq!(pool.used_bytes(), 0);
        Ok(())
    }

    #[test]
    fn values_are_kept_as_exact_copies() -> Result<()> {
        let pool = LruCachePool::new("test", 64 * MIB);
        let mut roomy = Vec::with_capacity(MIB);
        roomy.extend_from_slice(b"value");
        let roomy = Bytes::from(roomy);
        let slice = Bytes::from(vec![7u8; MIB]).slice(10..20);
        pool.set("roomy", roomy.clone())?;
        pool.set("slice", slice.clone())?;
        let cached = pool.get("roomy")?.unwrap();
        assert_eq!(cached, roomy);
        assert_ne!(cached.as_ptr(), roomy.as_ptr());
        let cached = pool.get("slice")?.unwrap();
        assert_eq!(cached, slice);
        assert_ne!(cached.as_ptr(), slice.as_ptr());
        Ok(())
    }

    #[test]
    fn entries_expire() -> Result<()> {
        let pool = VolatileLruCachePool::new(LruCachePool::new("test", MIB));
        assert!(pool.set_with_ttl("short", value(1, 1), Some(Duration::from_millis(20)))?);
        assert!(pool.set_with_ttl("long", value(1, 2), Some(Duration::from_secs(3600)))?);
        assert_eq!(pool.get("short")?, Some(value(1, 1)));
        std::thread::sleep(Duration::from_millis(40));
        assert_eq!(pool.get("short")?, None);
        assert_eq!(pool.get("long")?, Some(value(1, 2)));
        // An expired entry does not block a new one.
        assert!(pool.set_with_ttl("short", value(1, 3), Some(Duration::from_millis(20)))?);
        std::thread::sleep(Duration::from_millis(40));
        assert!(pool.set("short", value(1, 4))?);
        assert_eq!(pool.get("short")?, Some(value(1, 4)));
        Ok(())
    }
}
