//! # S3-FIFO Cache with Hill Climbing Self-Tuner
//!
//! Implementation of S3-FIFO (Yang et al., SOSP '23): three simple FIFO queues
//! (`Small` + `Main` + `Ghost`) with a saturating 2-bit frequency counter per entry.
//! Hits never mutate queue positions — only increment a tiny counter — delivering
//! strong scan resistance against browser/streaming churn with low overhead.
//!
//! A lightweight Hill Climbing tuner dynamically adjusts `small_ratio` in
//! `[0.05, 0.30]` based on rolling hit-rate feedback so the cache self-adapts
//! across game ↔ browser workload transitions.

use parking_lot::Mutex;
use rustc_hash::{FxHashMap, FxHashSet};
use std::collections::VecDeque;
use std::hash::Hash;

use crate::arc::ArcStats;

const MAX_FREQ: u8 = 3;
const MIN_SMALL_RATIO: f64 = 0.05;
const MAX_SMALL_RATIO: f64 = 0.30;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum QueueLoc {
    Small,
    Main,
}

#[derive(Debug, Clone)]
struct S3Entry<V> {
    value: V,
    freq: u8,
    queue: QueueLoc,
    cost_hint: u8,
}

#[derive(Debug)]
struct Inner<K: Clone, V> {
    capacity: usize,
    small_cap: usize,
    small_ratio: f64,
    hc_step: f64,
    hc_direction: f64,
    last_hit_rate: Option<f64>,
    last_hc_evictions: u64,

    small: VecDeque<K>,
    main: VecDeque<K>,
    ghost: VecDeque<K>,
    ghost_set: FxHashSet<K>,
    entries: FxHashMap<K, S3Entry<V>>,
    small_len: usize,
    stats: ArcStats,
}

impl<K: Hash + Eq + Clone, V: Clone> Inner<K, V> {
    fn compute_small_cap(capacity: usize, ratio: f64) -> usize {
        if capacity <= 1 {
            return capacity;
        }
        let raw = (capacity as f64 * ratio).round() as usize;
        raw.clamp(1, capacity - 1)
    }

    fn new(capacity: usize) -> Self {
        let small_ratio = 0.10;
        let small_cap = Self::compute_small_cap(capacity, small_ratio);
        Self {
            capacity,
            small_cap,
            small_ratio,
            hc_step: 0.02,
            hc_direction: 1.0,
            last_hit_rate: None,
            last_hc_evictions: 0,
            small: VecDeque::new(),
            main: VecDeque::new(),
            ghost: VecDeque::new(),
            ghost_set: FxHashSet::default(),
            entries: FxHashMap::default(),
            small_len: 0,
            stats: ArcStats::default(),
        }
    }

    fn push_ghost(&mut self, key: K) {
        if self.capacity == 0 || self.ghost_set.contains(&key) {
            return;
        }
        while self.ghost_set.len() >= self.capacity {
            let Some(old) = self.ghost.pop_front() else {
                break;
            };
            self.ghost_set.remove(&old);
        }
        self.ghost_set.insert(key.clone());
        self.ghost.push_back(key);
    }

    fn remove_ghost(&mut self, key: &K) -> bool {
        self.ghost_set.remove(key)
    }

    fn compact_queues_if_needed(&mut self) {
        let limit = self.capacity.saturating_mul(2).max(64);
        if self.small.len() > limit {
            let entries = &self.entries;
            self.small
                .retain(|k| matches!(entries.get(k), Some(e) if e.queue == QueueLoc::Small));
        }
        if self.main.len() > limit {
            let entries = &self.entries;
            self.main
                .retain(|k| matches!(entries.get(k), Some(e) if e.queue == QueueLoc::Main));
        }
        if self.ghost.len() > limit {
            let ghost_set = &self.ghost_set;
            self.ghost.retain(|k| ghost_set.contains(k));
        }
    }

    fn evict_one(&mut self) -> Option<(K, V)> {
        if self.entries.is_empty() {
            return None;
        }
        let use_small = self.small_len > self.small_cap;
        let evicted = if use_small {
            self.evict_s().or_else(|| self.evict_m())
        } else {
            self.evict_m().or_else(|| self.evict_s())
        };
        if evicted.is_some() {
            self.stats.evictions += 1;
        }
        evicted
    }

    fn peek_front_live_cost(&self, queue: QueueLoc) -> Option<(u8, u8)> {
        let q = match queue {
            QueueLoc::Small => &self.small,
            QueueLoc::Main => &self.main,
        };
        for k in q.iter() {
            if let Some(e) = self.entries.get(k) {
                if e.queue == queue {
                    return Some((e.freq, e.cost_hint));
                }
            }
        }
        None
    }

    fn evict_s(&mut self) -> Option<(K, V)> {
        while let Some(key) = self.small.pop_front() {
            let action = match self.entries.get_mut(&key) {
                Some(entry) if entry.queue == QueueLoc::Small => {
                    if entry.freq > 0 {
                        entry.queue = QueueLoc::Main;
                        entry.freq -= 1;
                        self.small_len = self.small_len.saturating_sub(1);
                        1u8 // promote to Main
                    } else if entry.cost_hint > 0 {
                        2u8 // candidate for HALP cost-aware spare
                    } else {
                        0u8 // evict
                    }
                }
                _ => continue,
            };
            if action == 1 {
                self.main.push_back(key);
            } else if action == 2 {
                let next_cheaper = self
                    .peek_front_live_cost(QueueLoc::Small)
                    .is_some_and(|(nf, nc)| {
                        nf == 0
                            && self
                                .entries
                                .get(&key)
                                .is_some_and(|cur| nc < cur.cost_hint)
                    });
                if next_cheaper {
                    if let Some(entry) = self.entries.get_mut(&key) {
                        entry.cost_hint = entry.cost_hint.saturating_sub(1);
                    }
                    self.small.push_back(key);
                } else if let Some(entry) = self.entries.remove(&key) {
                    self.small_len = self.small_len.saturating_sub(1);
                    self.push_ghost(key.clone());
                    return Some((key, entry.value));
                }
            } else if let Some(entry) = self.entries.remove(&key) {
                self.small_len = self.small_len.saturating_sub(1);
                self.push_ghost(key.clone());
                return Some((key, entry.value));
            }
        }
        None
    }

    fn evict_m(&mut self) -> Option<(K, V)> {
        while let Some(key) = self.main.pop_front() {
            let action = match self.entries.get_mut(&key) {
                Some(entry) if entry.queue == QueueLoc::Main => {
                    if entry.freq > 0 {
                        entry.freq -= 1;
                        1u8 // keep in Main
                    } else if entry.cost_hint > 0 {
                        2u8 // candidate for HALP cost-aware spare
                    } else {
                        0u8 // evict
                    }
                }
                _ => continue,
            };
            if action == 1 {
                self.main.push_back(key);
            } else if action == 2 {
                let next_cheaper = self
                    .peek_front_live_cost(QueueLoc::Main)
                    .is_some_and(|(nf, nc)| {
                        nf == 0
                            && self
                                .entries
                                .get(&key)
                                .is_some_and(|cur| nc < cur.cost_hint)
                    });
                if next_cheaper {
                    if let Some(entry) = self.entries.get_mut(&key) {
                        entry.cost_hint = entry.cost_hint.saturating_sub(1);
                    }
                    self.main.push_back(key);
                } else if let Some(entry) = self.entries.remove(&key) {
                    return Some((key, entry.value));
                }
            } else if let Some(entry) = self.entries.remove(&key) {
                return Some((key, entry.value));
            }
        }
        None
    }

    fn peek(&self, key: &K) -> Option<V> {
        self.entries.get(key).map(|e| e.value.clone())
    }

    fn get(&mut self, key: &K) -> Option<V> {
        if let Some(entry) = self.entries.get_mut(key) {
            entry.freq = (entry.freq + 1).min(MAX_FREQ);
            match entry.queue {
                QueueLoc::Small => self.stats.hits_t1 += 1,
                QueueLoc::Main => self.stats.hits_t2 += 1,
            }
            Some(entry.value.clone())
        } else {
            self.stats.misses += 1;
            None
        }
    }

    fn insert_with_hint(&mut self, key: K, value: V, cost_hint: u8) -> Option<(K, V)> {
        if self.capacity == 0 {
            return None;
        }
        if let Some(entry) = self.entries.get_mut(&key) {
            entry.value = value;
            entry.freq = (entry.freq + 1).min(MAX_FREQ);
            entry.cost_hint = entry.cost_hint.max(cost_hint);
            return None;
        }

        self.stats.misses += 1;
        let in_ghost = self.remove_ghost(&key);
        if in_ghost {
            self.stats.ghost_hits_b1 += 1;
        }

        let evicted = if self.entries.len() >= self.capacity {
            self.evict_one()
        } else {
            None
        };

        let (queue, freq) = if in_ghost {
            (QueueLoc::Main, 1)
        } else {
            (QueueLoc::Small, 0)
        };
        self.entries.insert(
            key.clone(),
            S3Entry {
                value,
                freq,
                queue,
                cost_hint,
            },
        );
        match queue {
            QueueLoc::Small => {
                self.small.push_back(key);
                self.small_len += 1;
            }
            QueueLoc::Main => self.main.push_back(key),
        }
        self.compact_queues_if_needed();
        evicted
    }

    fn insert_t2_with_hint(&mut self, key: K, value: V, cost_hint: u8) -> Option<(K, V)> {
        if self.capacity == 0 {
            return None;
        }
        if let Some(entry) = self.entries.get_mut(&key) {
            entry.value = value;
            entry.freq = (entry.freq + 1).max(1).min(MAX_FREQ);
            entry.cost_hint = entry.cost_hint.max(cost_hint);
            if entry.queue == QueueLoc::Small {
                entry.queue = QueueLoc::Main;
                self.small_len = self.small_len.saturating_sub(1);
                self.main.push_back(key);
            }
            return None;
        }

        self.stats.misses += 1;
        self.remove_ghost(&key);

        let evicted = if self.entries.len() >= self.capacity {
            self.evict_one()
        } else {
            None
        };

        self.entries.insert(
            key.clone(),
            S3Entry {
                value,
                freq: 1,
                queue: QueueLoc::Main,
                cost_hint,
            },
        );
        self.main.push_back(key);
        self.compact_queues_if_needed();
        evicted
    }

    fn remove(&mut self, key: &K) -> Option<V> {
        self.ghost_set.remove(key);
        self.entries.remove(key).map(|e| {
            if e.queue == QueueLoc::Small {
                self.small_len = self.small_len.saturating_sub(1);
            }
            e.value
        })
    }

    fn clear(&mut self) {
        self.small.clear();
        self.main.clear();
        self.ghost.clear();
        self.ghost_set.clear();
        self.entries.clear();
        self.small_len = 0;
    }

    fn resize(&mut self, new_capacity: usize) {
        self.capacity = new_capacity;
        self.small_cap = Self::compute_small_cap(new_capacity, self.small_ratio);
        while self.entries.len() > new_capacity {
            if self.evict_one().is_none() {
                break;
            }
        }
        while self.ghost.len() > new_capacity {
            if let Some(old) = self.ghost.pop_front() {
                self.ghost_set.remove(&old);
            }
        }
        self.compact_queues_if_needed();
    }

    fn hill_climb_step(&mut self, hit_rate: f64) -> f64 {
        if !hit_rate.is_finite() {
            return self.small_ratio;
        }
        if self.stats.evictions == self.last_hc_evictions {
            self.last_hit_rate = Some(hit_rate);
            return self.small_ratio;
        }
        self.last_hc_evictions = self.stats.evictions;
        if let Some(prev) = self.last_hit_rate {
            let delta = hit_rate - prev;
            if delta < -0.005 {
                self.hc_direction = -self.hc_direction;
                self.hc_step = (self.hc_step * 0.75).max(0.01);
            } else if delta > 0.005 {
                self.hc_step = (self.hc_step * 1.1).min(0.05);
            }
        }
        let next = self.small_ratio + self.hc_direction * self.hc_step;
        if next <= MIN_SMALL_RATIO {
            self.small_ratio = MIN_SMALL_RATIO;
            self.hc_direction = 1.0;
        } else if next >= MAX_SMALL_RATIO {
            self.small_ratio = MAX_SMALL_RATIO;
            self.hc_direction = -1.0;
        } else {
            self.small_ratio = next;
        }
        self.small_cap = Self::compute_small_cap(self.capacity, self.small_ratio);
        self.last_hit_rate = Some(hit_rate);
        self.small_ratio
    }
}

/// Thread-safe S3-FIFO cache with Hill Climbing `Small` ratio self-tuner.
#[derive(Debug)]
pub struct S3FifoCache<K: Clone, V> {
    inner: Mutex<Inner<K, V>>,
}

impl<K: Hash + Eq + Clone, V: Clone> S3FifoCache<K, V> {
    pub fn new(capacity: usize) -> Self {
        Self {
            inner: Mutex::new(Inner::new(capacity)),
        }
    }

    /// Read-only lookup: returns a clone of the value without mutating `freq` or hit/miss stats.
    pub fn peek(&self, key: &K) -> Option<V> {
        self.inner.lock().peek(key)
    }

    pub fn get(&self, key: &K) -> Option<V> {
        self.inner.lock().get(key)
    }

    /// Boost an entry's 2-bit frequency counter from kernel hit feedback (no value clone).
    pub fn boost_freq(&self, key: &K, extra_hits: u8) {
        if extra_hits == 0 {
            return;
        }
        let mut inner = self.inner.lock();
        if let Some(entry) = inner.entries.get_mut(key) {
            entry.freq = entry.freq.saturating_add(extra_hits).min(MAX_FREQ);
        }
    }

    pub fn insert(&self, key: K, value: V) -> Option<(K, V)> {
        self.inner.lock().insert_with_hint(key, value, 0)
    }

    pub fn insert_with_hint(&self, key: K, value: V, cost_hint: u8) -> Option<(K, V)> {
        self.inner.lock().insert_with_hint(key, value, cost_hint)
    }

    pub fn insert_t2(&self, key: K, value: V) -> Option<(K, V)> {
        self.inner.lock().insert_t2_with_hint(key, value, 0)
    }

    pub fn insert_t2_with_hint(&self, key: K, value: V, cost_hint: u8) -> Option<(K, V)> {
        self.inner.lock().insert_t2_with_hint(key, value, cost_hint)
    }

    /// Evict a single resident entry according to S3-FIFO policy (returns `None` if empty).
    pub fn evict_one(&self) -> Option<(K, V)> {
        self.inner.lock().evict_one()
    }

    /// Update an existing resident entry in place and bump its frequency counter.
    /// Returns `true` if `key` was present and updated, `false` otherwise.
    pub fn update_in_place<F>(&self, key: &K, f: F) -> bool
    where
        F: FnOnce(&mut V),
    {
        let mut inner = self.inner.lock();
        if let Some(entry) = inner.entries.get_mut(key) {
            f(&mut entry.value);
            entry.freq = (entry.freq + 1).min(MAX_FREQ);
            true
        } else {
            false
        }
    }

    pub fn remove(&self, key: &K) -> Option<V> {
        self.inner.lock().remove(key)
    }

    pub fn stats(&self) -> ArcStats {
        self.inner.lock().stats
    }

    pub fn len(&self) -> usize {
        self.inner.lock().entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.inner.lock().entries.is_empty()
    }

    pub fn clear(&self) {
        self.inner.lock().clear();
    }

    pub fn purge_ghosts(&self, _ttl_ticks: u64) -> u64 {
        let mut inner = self.inner.lock();
        let inner = &mut *inner;
        let before = inner.ghost.len();
        let ghost_set = &inner.ghost_set;
        inner.ghost.retain(|k| ghost_set.contains(k));
        (before.saturating_sub(inner.ghost.len())) as u64
    }

    pub fn resize(&self, new_capacity: usize) {
        self.inner.lock().resize(new_capacity);
    }

    pub fn capacity(&self) -> usize {
        self.inner.lock().capacity
    }

    pub fn p(&self) -> usize {
        self.inner.lock().small_cap
    }

    pub fn small_ratio(&self) -> f64 {
        self.inner.lock().small_ratio
    }

    pub fn small_cap(&self) -> usize {
        self.inner.lock().small_cap
    }

    pub fn hill_climb_step(&self, hit_rate: f64) -> f64 {
        self.inner.lock().hill_climb_step(hit_rate)
    }

    pub fn entries(&self) -> Vec<(K, V)> {
        let inner = self.inner.lock();
        inner
            .entries
            .iter()
            .map(|(k, e)| (k.clone(), e.value.clone()))
            .collect()
    }

    pub fn ghost_state(&self) -> (usize, Vec<K>, Vec<K>) {
        let inner = self.inner.lock();
        let ghost: Vec<K> = inner
            .ghost
            .iter()
            .filter(|k| inner.ghost_set.contains(*k))
            .cloned()
            .collect();
        (inner.small_cap, ghost, Vec::new())
    }

    pub fn restore_ghost_state(&self, p: usize, b1: Vec<K>, _b2: Vec<K>) {
        let mut inner = self.inner.lock();
        if inner.capacity == 0 {
            return;
        }
        if p > 0 && p < inner.capacity {
            inner.small_ratio = (p as f64 / inner.capacity as f64)
                .clamp(MIN_SMALL_RATIO, MAX_SMALL_RATIO);
            inner.small_cap = Inner::<K, V>::compute_small_cap(inner.capacity, inner.small_ratio);
        }
        for key in b1 {
            if inner.ghost.len() >= inner.capacity {
                break;
            }
            if !inner.entries.contains_key(&key) {
                inner.push_ghost(key);
            }
        }
    }

    pub fn restore_entries(&self, entries: Vec<(K, V)>) {
        let mut inner = self.inner.lock();
        inner.clear();
        for (key, value) in entries {
            if inner.entries.len() >= inner.capacity {
                break;
            }
            inner.entries.insert(
                key.clone(),
                S3Entry {
                    value,
                    freq: 1,
                    queue: QueueLoc::Main,
                    cost_hint: 0,
                },
            );
            inner.main.push_back(key);
        }
    }

    pub fn restore_or_merge<F>(&self, entries: Vec<(K, V)>, merge: F)
    where
        F: Fn(Option<&V>, V) -> V,
    {
        let mut inner = self.inner.lock();
        if inner.capacity == 0 {
            return;
        }
        for (key, value) in entries {
            if let Some(existing) = inner.entries.get(&key).map(|e| &e.value) {
                let merged = merge(Some(existing), value);
                if let Some(slot) = inner.entries.get_mut(&key) {
                    slot.value = merged;
                }
            } else if inner.entries.len() < inner.capacity {
                let merged = merge(None, value);
                inner.entries.insert(
                    key.clone(),
                    S3Entry {
                        value: merged,
                        freq: 1,
                        queue: QueueLoc::Main,
                        cost_hint: 0,
                    },
                );
                inner.main.push_back(key);
            }
        }
    }
}

unsafe impl<K: Clone + Send, V: Send> Send for S3FifoCache<K, V> {}
unsafe impl<K: Clone + Send, V: Send> Sync for S3FifoCache<K, V> {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn basic_insert_get_remove_update() {
        let cache = S3FifoCache::new(4);
        assert!(cache.is_empty());
        cache.insert(1, "a");
        cache.insert(2, "b");
        assert_eq!(cache.get(&1), Some("a"));
        assert_eq!(cache.get(&99), None);
        // Update in place
        cache.insert(1, "a2");
        assert_eq!(cache.get(&1), Some("a2"));
        assert_eq!(cache.remove(&2), Some("b"));
        assert_eq!(cache.len(), 1);
    }

    #[test]
    fn scan_resistance_protects_hot_set_in_main() {
        let cache = S3FifoCache::new(100);
        // Warm 50 hot items and hit them twice so they promote to Main
        for k in 0..50 {
            cache.insert(k, k);
            cache.get(&k);
        }
        // Stream 5,000 one-shot scan items
        for k in 1000..6000 {
            cache.insert(k, k);
        }
        let survived = (0..50).filter(|k| cache.get(k).is_some()).count();
        assert!(
            survived >= 45,
            "expected >=45 hot items to survive 5000-item scan, got {}",
            survived
        );
    }

    #[test]
    fn ghost_hit_promotes_directly_to_main() {
        let cache = S3FifoCache::new(10); // small_cap = 1
        cache.insert(1, "v1");
        for k in 2..=11 {
            cache.insert(k, "fill"); // fills capacity 10 and evicts 1 (freq=0) into Ghost
        }
        assert_eq!(cache.get(&1), None);
        cache.insert(1, "v1_again"); // ghost hit -> Main!
        assert_eq!(cache.stats().ghost_hits_b1, 1);
        // Stream cold items; 1 in Main should survive Small churn
        for k in 20..50 {
            cache.insert(k, "cold");
        }
        assert_eq!(cache.get(&1), Some("v1_again"));
    }

    #[test]
    fn boost_freq_protects_small_entry_from_eviction() {
        let cache = S3FifoCache::new(10); // small_cap = 1
        cache.insert(1, "hot_in_kernel");
        cache.boost_freq(&1, 2); // kernel hit feedback!
        // Inserting cold items evicts Small; 1 should promote to Main instead of being evicted
        for k in 10..20 {
            cache.insert(k, "cold");
        }
        assert_eq!(cache.get(&1), Some("hot_in_kernel"));
    }

    #[test]
    fn hill_climbing_adapts_and_reverses_direction() {
        let cache = S3FifoCache::<u64, u64>::new(100);
        let r0 = cache.small_ratio();
        // With zero evictions, hill climbing must be a no-op.
        assert_eq!(cache.hill_climb_step(0.50), r0);
        // Trigger at least one eviction between each step.
        for k in 0..105 {
            cache.insert(k, k);
        }
        let r1 = cache.hill_climb_step(0.50);
        assert!(r1 > r0 && r1 <= 0.30);
        // Improvement keeps direction
        cache.insert(200, 200);
        let r2 = cache.hill_climb_step(0.55);
        assert!(r2 > r1 && r2 <= 0.30);
        // Drop reverses direction
        cache.insert(201, 201);
        let r3 = cache.hill_climb_step(0.40);
        assert!(r3 < r2 && r3 >= 0.05);
        // Stays strictly within bounds
        for i in 0..30 {
            cache.insert(300 + i, i);
            let r = cache.hill_climb_step(0.90);
            assert!((0.05..=0.30).contains(&r));
        }
    }

    #[test]
    fn peek_does_not_mutate_stats_or_freq() {
        let cache = S3FifoCache::new(10);
        cache.insert(1, "v1");
        let stats_before = cache.stats();
        let freq_before = cache.inner.lock().entries.get(&1).unwrap().freq;
        assert_eq!(cache.peek(&1), Some("v1"));
        assert_eq!(cache.peek(&999), None);
        assert_eq!(cache.stats(), stats_before);
        assert_eq!(cache.inner.lock().entries.get(&1).unwrap().freq, freq_before);
    }

    #[test]
    fn restore_or_merge_and_ghost_roundtrip() {
        let cache: S3FifoCache<u64, (Option<u32>, Option<u32>)> = S3FifoCache::new(10);
        cache.restore_entries(vec![(1, (None, Some(10))), (2, (None, Some(20)))]);
        cache.restore_or_merge(
            vec![(2, (Some(200), None)), (3, (Some(300), None))],
            |prev, inc| (inc.0, inc.1.or_else(|| prev.and_then(|p| p.1))),
        );
        assert_eq!(cache.len(), 3);
        assert_eq!(cache.get(&1), Some((None, Some(10))));
        assert_eq!(cache.get(&2), Some((Some(200), Some(20))));
        assert_eq!(cache.get(&3), Some((Some(300), None)));

        cache.restore_ghost_state(2, vec![50, 51], vec![]);
        let (p, b1, _) = cache.ghost_state();
        assert_eq!(p, 2);
        assert_eq!(b1, vec![50, 51]);
    }

    #[test]
    fn evict_one_and_update_in_place() {
        let cache = S3FifoCache::new(4);
        assert_eq!(cache.evict_one(), None);
        cache.insert(1, 10u32);
        cache.insert(2, 20u32);
        assert!(cache.update_in_place(&1, |v| *v = 100));
        assert!(!cache.update_in_place(&99, |v| *v = 999));
        assert_eq!(cache.len(), 2);
        // Key 1 got freq bumped by update_in_place, so evict_one should evict key 2 first.
        assert_eq!(cache.evict_one(), Some((2, 20)));
        assert_eq!(cache.get(&1), Some(100));
        assert_eq!(cache.evict_one(), Some((1, 100)));
        assert_eq!(cache.evict_one(), None);
    }

    #[test]
    fn small_len_tracks_live_count_and_nan_hill_climb_is_noop() {
        let cache = S3FifoCache::new(16);
        for k in 0..8 {
            cache.insert(k, k);
        }
        cache.get(&0);
        cache.insert_t2(1, 100);
        cache.remove(&2);
        cache.evict_one();
        let inner = cache.inner.lock();
        let live = inner
            .entries
            .values()
            .filter(|e| e.queue == QueueLoc::Small)
            .count();
        assert_eq!(inner.small_len, live);
        let ratio_before = inner.small_ratio;
        drop(inner);
        assert_eq!(cache.hill_climb_step(f64::NAN), ratio_before);
    }

    #[test]
    fn halp_cost_hint_spares_expensive_entry_over_cheaper_peer() {
        let cache = S3FifoCache::new(4); // small_cap = 1
        // Insert high-cost item first into Small, then a cheap item behind it.
        cache.insert_with_hint(1, "expensive_random", 2);
        cache.insert_with_hint(2, "cheap_seq", 0);
        // Set both Small items to freq=0 to isolate cost_hint tie-breaking.
        {
            let mut inner = cache.inner.lock();
            inner.small.clear();
            inner.main.clear();
            inner.entries.clear();
            inner.small_len = 2;
            inner.entries.insert(
                10,
                S3Entry { value: "expensive", freq: 0, queue: QueueLoc::Small, cost_hint: 2 },
            );
            inner.entries.insert(
                20,
                S3Entry { value: "cheap", freq: 0, queue: QueueLoc::Small, cost_hint: 0 },
            );
            inner.small.push_back(10);
            inner.small.push_back(20);
        }
        // Eviction must spare key 10 (cost_hint=2) and evict key 20 (cost_hint=0).
        let evicted = cache.evict_one();
        assert_eq!(evicted, Some((20, "cheap")));
        assert_eq!(cache.peek(&10), Some("expensive"));

        // Termination check when all remaining entries carry cost_hint=2.
        {
            let mut inner = cache.inner.lock();
            inner.entries.insert(
                30,
                S3Entry { value: "expensive2", freq: 0, queue: QueueLoc::Small, cost_hint: 2 },
            );
            inner.small.push_back(30);
            inner.small_len = 2;
            if let Some(e) = inner.entries.get_mut(&10) {
                e.cost_hint = 2;
            }
        }
        assert!(cache.evict_one().is_some());
        assert!(cache.evict_one().is_some());
        assert_eq!(cache.evict_one(), None);
    }
}
