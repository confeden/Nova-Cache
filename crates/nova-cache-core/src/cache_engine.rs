//! Unified cache engine wrapper dispatching between `S3FifoCache` and `ArcCache`.

use std::hash::Hash;

use crate::arc::{ArcCache, ArcStats};
use crate::config::CacheAlgorithm;
use crate::s3fifo::S3FifoCache;

#[derive(Debug)]
pub enum CacheEngine<K: Hash + Eq + Clone, V> {
    Arc(ArcCache<K, V>),
    S3Fifo(S3FifoCache<K, V>),
}

impl<K: Hash + Eq + Clone + Send, V: Clone + Send> CacheEngine<K, V> {
    pub fn new(algorithm: CacheAlgorithm, capacity: usize) -> Self {
        match algorithm {
            CacheAlgorithm::S3Fifo => Self::S3Fifo(S3FifoCache::new(capacity)),
            CacheAlgorithm::Arc | CacheAlgorithm::Lru => Self::Arc(ArcCache::new(capacity)),
        }
    }

    pub fn algorithm_name(&self) -> &'static str {
        match self {
            Self::Arc(_) => "arc",
            Self::S3Fifo(_) => "s3fifo",
        }
    }

    pub fn peek(&self, key: &K) -> Option<V> {
        match self {
            Self::Arc(c) => c.peek(key),
            Self::S3Fifo(c) => c.peek(key),
        }
    }

    pub fn get(&self, key: &K) -> Option<V> {
        match self {
            Self::Arc(c) => c.get(key),
            Self::S3Fifo(c) => c.get(key),
        }
    }

    pub fn boost_freq(&self, key: &K, extra_hits: u8) {
        if let Self::S3Fifo(c) = self {
            c.boost_freq(key, extra_hits);
        }
    }

    pub fn hill_climb_step(&self, hit_rate: f64) -> Option<f64> {
        match self {
            Self::Arc(_) => None,
            Self::S3Fifo(c) => Some(c.hill_climb_step(hit_rate)),
        }
    }

    pub fn insert(&self, key: K, value: V) -> Option<(K, V)> {
        self.insert_with_hint(key, value, 0)
    }

    pub fn insert_with_hint(&self, key: K, value: V, cost_hint: u8) -> Option<(K, V)> {
        match self {
            Self::Arc(c) => c.insert(key, value),
            Self::S3Fifo(c) => c.insert_with_hint(key, value, cost_hint),
        }
    }

    pub fn insert_t2(&self, key: K, value: V) -> Option<(K, V)> {
        self.insert_t2_with_hint(key, value, 0)
    }

    pub fn insert_t2_with_hint(&self, key: K, value: V, cost_hint: u8) -> Option<(K, V)> {
        match self {
            Self::Arc(c) => c.insert_t2(key, value),
            Self::S3Fifo(c) => c.insert_t2_with_hint(key, value, cost_hint),
        }
    }

    pub fn evict_one(&self) -> Option<(K, V)> {
        match self {
            Self::Arc(c) => c.evict_one(),
            Self::S3Fifo(c) => c.evict_one(),
        }
    }

    pub fn update_in_place<F>(&self, key: &K, f: F) -> bool
    where
        F: FnOnce(&mut V),
    {
        match self {
            Self::Arc(c) => c.update_in_place(key, f),
            Self::S3Fifo(c) => c.update_in_place(key, f),
        }
    }

    pub fn remove(&self, key: &K) -> Option<V> {
        match self {
            Self::Arc(c) => c.remove(key),
            Self::S3Fifo(c) => c.remove(key),
        }
    }

    pub fn stats(&self) -> ArcStats {
        match self {
            Self::Arc(c) => c.stats(),
            Self::S3Fifo(c) => c.stats(),
        }
    }

    pub fn len(&self) -> usize {
        match self {
            Self::Arc(c) => c.len(),
            Self::S3Fifo(c) => c.len(),
        }
    }

    pub fn is_empty(&self) -> bool {
        match self {
            Self::Arc(c) => c.is_empty(),
            Self::S3Fifo(c) => c.is_empty(),
        }
    }

    pub fn clear(&self) {
        match self {
            Self::Arc(c) => c.clear(),
            Self::S3Fifo(c) => c.clear(),
        }
    }

    pub fn purge_ghosts(&self, ttl_ticks: u64) -> u64 {
        match self {
            Self::Arc(c) => c.purge_ghosts(ttl_ticks),
            Self::S3Fifo(c) => c.purge_ghosts(ttl_ticks),
        }
    }

    pub fn resize(&self, new_capacity: usize) {
        match self {
            Self::Arc(c) => c.resize(new_capacity),
            Self::S3Fifo(c) => c.resize(new_capacity),
        }
    }

    pub fn capacity(&self) -> usize {
        match self {
            Self::Arc(c) => c.capacity(),
            Self::S3Fifo(c) => c.capacity(),
        }
    }

    pub fn entries(&self) -> Vec<(K, V)> {
        match self {
            Self::Arc(c) => c.entries(),
            Self::S3Fifo(c) => c.entries(),
        }
    }

    pub fn ghost_state(&self) -> (usize, Vec<K>, Vec<K>) {
        match self {
            Self::Arc(c) => c.ghost_state(),
            Self::S3Fifo(c) => c.ghost_state(),
        }
    }

    pub fn restore_ghost_state(&self, p: usize, b1: Vec<K>, b2: Vec<K>) {
        match self {
            Self::Arc(c) => c.restore_ghost_state(p, b1, b2),
            Self::S3Fifo(c) => c.restore_ghost_state(p, b1, b2),
        }
    }

    pub fn restore_entries(&self, entries: Vec<(K, V)>) {
        match self {
            Self::Arc(c) => c.restore_entries(entries),
            Self::S3Fifo(c) => c.restore_entries(entries),
        }
    }

    pub fn restore_or_merge<F>(&self, entries: Vec<(K, V)>, merge: F)
    where
        F: Fn(Option<&V>, V) -> V,
    {
        match self {
            Self::Arc(c) => c.restore_or_merge(entries, merge),
            Self::S3Fifo(c) => c.restore_or_merge(entries, merge),
        }
    }
}

unsafe impl<K: Hash + Eq + Clone + Send, V: Send> Send for CacheEngine<K, V> {}
unsafe impl<K: Hash + Eq + Clone + Send, V: Send> Sync for CacheEngine<K, V> {}
