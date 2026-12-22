use std::collections::hash_map::RandomState;
use std::hash::BuildHasher;
use std::net::IpAddr;
use std::num::NonZeroUsize;
use std::sync::Mutex;

use lru::LruCache;

use crate::lookup::LookupStatus;

/// Shards spread concurrent lookups over independent locks. Each holds at
/// least `MIN_SHARD_SIZE` entries, so a small cache is one exact LRU and the
/// eviction order of a large one stays close to it.
const MAX_SHARDS: usize = 16;
const MIN_SHARD_SIZE: usize = 1024;

type Key = (usize, IpAddr);
type Entry = (String, LookupStatus);

/// Bounded LRU cache of lookup results, keyed by lookup and input address.
///
/// A cache belongs to one plugin instance and so to one set of database
/// files: a reload, which a new database version always is, starts empty.
pub struct LookupCache {
    shards: Vec<Mutex<LruCache<Key, Entry>>>,
    hasher: RandomState,
}

impl LookupCache {
    /// A cache holding at most `capacity` results in total; `None` for 0.
    pub fn new(capacity: usize) -> Option<Self> {
        if capacity == 0 {
            return None;
        }
        let shard_count = (capacity / MIN_SHARD_SIZE).clamp(1, MAX_SHARDS);
        let shards = (0..shard_count)
            .map(|i| {
                let size = capacity / shard_count + usize::from(i < capacity % shard_count);
                let size = NonZeroUsize::new(size).expect("every shard holds at least one entry");
                Mutex::new(LruCache::new(size))
            })
            .collect();
        Some(Self {
            shards,
            hasher: RandomState::new(),
        })
    }

    pub fn get(&self, lookup: usize, ip: IpAddr) -> Option<Entry> {
        let key = (lookup, ip);
        self.shard(&key)
            .lock()
            .expect("lookup cache mutex poisoned")
            .get(&key)
            .cloned()
    }

    pub fn insert(&self, lookup: usize, ip: IpAddr, entry: Entry) {
        let key = (lookup, ip);
        self.shard(&key)
            .lock()
            .expect("lookup cache mutex poisoned")
            .put(key, entry);
    }

    /// Results held across all shards.
    pub fn len(&self) -> usize {
        self.shards
            .iter()
            .map(|s| s.lock().expect("lookup cache mutex poisoned").len())
            .sum()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn shard(&self, key: &Key) -> &Mutex<LruCache<Key, Entry>> {
        let index = self.hasher.hash_one(key) as usize % self.shards.len();
        &self.shards[index]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(n: u32) -> IpAddr {
        IpAddr::from(n.to_be_bytes())
    }

    #[test]
    fn zero_capacity_disables_the_cache() {
        assert!(LookupCache::new(0).is_none());
    }

    #[test]
    fn holds_at_most_its_capacity() {
        for capacity in [1, 7, 1000, 2500, 16 * 1024] {
            let cache = LookupCache::new(capacity).unwrap();
            for n in 0..32 * 1024 {
                cache.insert(0, ip(n), (n.to_string(), LookupStatus::Ok));
            }
            assert_eq!(cache.len(), capacity, "capacity {capacity}");
        }
    }

    #[test]
    fn keys_on_lookup_and_address() {
        let cache = LookupCache::new(8).unwrap();
        cache.insert(0, ip(1), ("a".into(), LookupStatus::Ok));
        cache.insert(1, ip(1), (String::new(), LookupStatus::NotFound));
        assert_eq!(cache.get(0, ip(1)), Some(("a".into(), LookupStatus::Ok)));
        assert_eq!(
            cache.get(1, ip(1)),
            Some((String::new(), LookupStatus::NotFound))
        );
        assert_eq!(cache.get(0, ip(2)), None);
    }

    #[test]
    fn evicts_the_least_recently_used_result() {
        let cache = LookupCache::new(1).unwrap();
        cache.insert(0, ip(1), ("a".into(), LookupStatus::Ok));
        cache.insert(0, ip(2), ("b".into(), LookupStatus::Ok));
        assert_eq!(cache.get(0, ip(1)), None);
        assert_eq!(cache.get(0, ip(2)), Some(("b".into(), LookupStatus::Ok)));
    }
}
