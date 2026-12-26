use parking_lot::RwLock;
use rustc_hash::FxHashMap;
use std::collections::BTreeSet;
use std::sync::atomic::{AtomicU32, Ordering};

const MAX_BACKENDS: usize = 8;
const SCORE_MAX: u32 = 100_000;
const MAX_EPISODES: usize = 16_384;
const MAX_EPISODE_HITS: u32 = 1_000;
const BALEEN_RANDOM_DHT_BONUS: u32 = 30;
const BALEEN_EPISODE_BONUS_MAX_HITS: u32 = 20;
const BALEEN_EPISODE_BONUS_SCALE: u32 = 3;

#[derive(Clone, Copy)]
struct SlotEntry {
    block_id: u64,
    volume_id: u32,
    file_id: u64,
    score: u32,
}

impl SlotEntry {
    const EMPTY: Self = Self {
        block_id: u64::MAX,
        volume_id: 0,
        file_id: 0,
        score: 0,
    };
}

struct BackendHeap {
    slots: Vec<SlotEntry>,
    used: BTreeSet<(u32, u32, u64)>,
    max_slots: usize,
}

impl BackendHeap {
    fn new(max_slots: usize) -> Self {
        Self {
            slots: vec![SlotEntry::EMPTY; max_slots],
            used: BTreeSet::new(),
            max_slots,
        }
    }

    fn insert_score(&mut self, slot_id: u32, block_id: u64, volume_id: u32, file_id: u64, score: u32) {
        if (slot_id as usize) >= self.max_slots {
            return;
        }
        let score = score.min(SCORE_MAX);
        let old = self.slots[slot_id as usize];
        if old.block_id != u64::MAX {
            self.used.remove(&(old.score, slot_id, old.block_id));
        }
        self.slots[slot_id as usize] = SlotEntry {
            block_id,
            volume_id,
            file_id,
            score,
        };
        self.used.insert((score, slot_id, block_id));
    }

    fn clear_slot(&mut self, slot_id: u32) {
        if (slot_id as usize) >= self.max_slots {
            return;
        }
        let entry = self.slots[slot_id as usize];
        if entry.block_id != u64::MAX {
            self.used.remove(&(entry.score, slot_id, entry.block_id));
            self.slots[slot_id as usize] = SlotEntry::EMPTY;
        }
    }

    fn evict_worst(&mut self) -> Option<(u32, u64)> {
        let first = self.used.pop_first()?;
        self.slots[first.1 as usize] = SlotEntry::EMPTY;
        Some((first.1, first.2))
    }

    fn worst_score(&self) -> Option<u32> {
        self.used.first().map(|e| e.0)
    }

    fn top_blocks(&self, limit: usize) -> Vec<(u32, u64, u64, u32)> {
        self.used
            .iter()
            .rev()
            .take(limit)
            .map(|&(score, slot_id, block_id)| (slot_id, block_id, self.slots[slot_id as usize].file_id, score))
            .collect()
    }

    fn bottom_blocks(&self, limit: usize) -> Vec<(u32, u64, u64, u32)> {
        self.used
            .iter()
            .take(limit)
            .map(|&(score, slot_id, block_id)| (slot_id, block_id, self.slots[slot_id as usize].file_id, score))
            .collect()
    }

    fn sample_blocks(&self, max_count: usize) -> Vec<(u32, u64, u64, u32)> {
        let len = self.used.len();
        if len == 0 || max_count == 0 {
            return Vec::new();
        }
        let step = (len / max_count).max(1);
        self.used
            .iter()
            .step_by(step)
            .take(max_count)
            .map(|&(score, slot_id, block_id)| (slot_id, block_id, self.slots[slot_id as usize].file_id, score))
            .collect()
    }

    fn find_and_clear_block(&mut self, block_id: u64) -> Option<u32> {
        let found = self.used.iter().copied().find(|&(_, _, bid)| bid == block_id)?;
        self.used.remove(&found);
        self.slots[found.1 as usize] = SlotEntry::EMPTY;
        Some(found.1)
    }

    fn age_all(&mut self) {
        let old = std::mem::take(&mut self.used);
        let slots = &mut self.slots;
        self.used = old
            .into_iter()
            .map(|(score, slot_id, block_id)| {
                let new_score = score.saturating_sub(1);
                slots[slot_id as usize].score = new_score;
                (new_score, slot_id, block_id)
            })
            .collect();
    }
}

pub struct L2PriorityHeap {
    backends: [RwLock<Option<BackendHeap>>; MAX_BACKENDS],
    episodes: RwLock<FxHashMap<(u32, u64), u32>>,
    pub hit_bonus: AtomicU32,
    pub sequential_penalty: AtomicU32,
    pub initial_score: AtomicU32,
}

impl L2PriorityHeap {
    pub fn new(max_slots_backend0: usize) -> Self {
        let backends = std::array::from_fn(|i| {
            if i == 0 && max_slots_backend0 > 0 {
                RwLock::new(Some(BackendHeap::new(max_slots_backend0)))
            } else {
                RwLock::new(None)
            }
        });
        Self {
            backends,
            episodes: RwLock::new(FxHashMap::default()),
            hit_bonus: AtomicU32::new(50),
            sequential_penalty: AtomicU32::new(5),
            initial_score: AtomicU32::new(10),
        }
    }

    pub fn new_empty() -> Self {
        Self::new(0)
    }

    pub fn register_backend(&self, backend_id: u32, max_slots: usize) {
        if let Some(lock) = self.backends.get(backend_id as usize) {
            *lock.write() = Some(BackendHeap::new(max_slots));
        }
    }

    pub fn unregister_backend(&self, backend_id: u32) {
        if let Some(lock) = self.backends.get(backend_id as usize) {
            *lock.write() = None;
        }
    }

    pub fn set_hit_bonus(&self, val: u32) {
        self.hit_bonus.store(val, Ordering::Relaxed);
    }

    pub fn set_sequential_penalty(&self, val: u32) {
        self.sequential_penalty.store(val, Ordering::Relaxed);
    }

    pub fn insert_with_score_on(&self, backend_id: u32, l2_slot: u32, block_id: u64, score: u32) {
        if let Some(lock) = self.backends.get(backend_id as usize) {
            if let Some(bh) = lock.write().as_mut() {
                bh.insert_score(l2_slot, block_id, 0, 0, score);
            }
        }
    }

    pub fn insert_baleen_vol_on(
        &self,
        backend_id: u32,
        l2_slot: u32,
        block_id: u64,
        volume_id: u32,
        file_id: u64,
        base_class_score: u32,
        is_sequential: bool,
    ) {
        let Some(lock) = self.backends.get(backend_id as usize) else {
            return;
        };
        let dht_bonus = if is_sequential { 0 } else { BALEEN_RANDOM_DHT_BONUS };
        let ep_hits = if file_id != 0 {
            self.episodes.read().get(&(volume_id, file_id)).copied().unwrap_or(0)
        } else {
            0
        };
        let ep_bonus = ep_hits.min(BALEEN_EPISODE_BONUS_MAX_HITS) * BALEEN_EPISODE_BONUS_SCALE;
        let score = base_class_score
            .saturating_add(dht_bonus)
            .saturating_add(ep_bonus)
            .min(SCORE_MAX);
        if let Some(bh) = lock.write().as_mut() {
            bh.insert_score(l2_slot, block_id, volume_id, file_id, score);
        }
    }

    pub fn record_hit_on(&self, backend_id: u32, l2_slot: u32) {
        let Some(lock) = self.backends.get(backend_id as usize) else {
            return;
        };
        let bonus = self.hit_bonus.load(Ordering::Relaxed);
        let ep_key = {
            let mut guard = lock.write();
            let Some(bh) = guard.as_mut() else {
                return;
            };
            if (l2_slot as usize) >= bh.max_slots {
                return;
            }
            let old = bh.slots[l2_slot as usize];
            if old.block_id == u64::MAX {
                return;
            }
            let new_score = old.score.saturating_add(bonus).min(SCORE_MAX);
            bh.used.remove(&(old.score, l2_slot, old.block_id));
            bh.slots[l2_slot as usize].score = new_score;
            bh.used.insert((new_score, l2_slot, old.block_id));
            if old.file_id != 0 {
                Some((old.volume_id, old.file_id))
            } else {
                None
            }
        };
        if let Some(key) = ep_key {
            let mut episodes = self.episodes.write();
            if let Some(v) = episodes.get_mut(&key) {
                *v = (*v + 1).min(MAX_EPISODE_HITS);
            } else {
                if episodes.len() >= MAX_EPISODES {
                    episodes.retain(|_, v| {
                        *v >>= 1;
                        *v > 0
                    });
                    if episodes.len() >= MAX_EPISODES {
                        if let Some(evict_k) = episodes
                            .iter()
                            .min_by_key(|(_, v)| **v)
                            .map(|(k, _)| *k)
                        {
                            episodes.remove(&evict_k);
                        }
                    }
                }
                episodes.insert(key, 1);
            }
        }
    }

    pub fn evict_worst_on(&self, backend_id: u32) -> Option<(u32, u64)> {
        self.backends.get(backend_id as usize)?.write().as_mut()?.evict_worst()
    }

    pub fn evict_worst_among(&self, allowed_backends: &[u32]) -> Option<(u32, u32, u64)> {
        let mut best: Option<(u32, u32)> = None;
        for &bid in allowed_backends {
            if let Some(lock) = self.backends.get(bid as usize) {
                if let Some(sc) = lock.read().as_ref().and_then(|bh| bh.worst_score()) {
                    if best.map(|(_, bs)| sc < bs).unwrap_or(true) {
                        best = Some((bid, sc));
                    }
                }
            }
        }
        let (bid, _) = best?;
        let (slot_id, block_id) = self.evict_worst_on(bid)?;
        Some((bid, slot_id, block_id))
    }

    pub fn evict_worst_any(&self) -> Option<(u32, u32, u64)> {
        let mut best: Option<(u32, u32)> = None;
        for bid in 0..MAX_BACKENDS as u32 {
            if let Some(sc) = self.backends[bid as usize].read().as_ref().and_then(|bh| bh.worst_score()) {
                if best.map(|(_, bs)| sc < bs).unwrap_or(true) {
                    best = Some((bid, sc));
                }
            }
        }
        let (bid, _) = best?;
        let (slot_id, block_id) = self.evict_worst_on(bid)?;
        Some((bid, slot_id, block_id))
    }

    pub fn clear_slot_on(&self, backend_id: u32, l2_slot: u32) {
        if let Some(lock) = self.backends.get(backend_id as usize) {
            if let Some(bh) = lock.write().as_mut() {
                bh.clear_slot(l2_slot);
            }
        }
    }

    pub fn find_and_clear_block_any(&self, block_id: u64) -> Option<(u32, u32)> {
        for bid in 0..MAX_BACKENDS as u32 {
            if let Some(slot_id) = self.backends[bid as usize]
                .write()
                .as_mut()
                .and_then(|bh| bh.find_and_clear_block(block_id))
            {
                return Some((bid, slot_id));
            }
        }
        None
    }

    pub fn worst_score_on(&self, backend_id: u32) -> Option<u32> {
        self.backends.get(backend_id as usize)?.read().as_ref()?.worst_score()
    }

    pub fn top_blocks_on(&self, backend_id: u32, limit: usize) -> Vec<(u32, u64, u64, u32)> {
        self.backends
            .get(backend_id as usize)
            .and_then(|l| l.read().as_ref().map(|bh| bh.top_blocks(limit)))
            .unwrap_or_default()
    }

    pub fn bottom_blocks_on(&self, backend_id: u32, limit: usize) -> Vec<(u32, u64, u64, u32)> {
        self.backends
            .get(backend_id as usize)
            .and_then(|l| l.read().as_ref().map(|bh| bh.bottom_blocks(limit)))
            .unwrap_or_default()
    }

    pub fn sample_blocks_on(&self, backend_id: u32, max_count: usize) -> Vec<(u32, u64, u64, u32)> {
        self.backends
            .get(backend_id as usize)
            .and_then(|l| l.read().as_ref().map(|bh| bh.sample_blocks(max_count)))
            .unwrap_or_default()
    }

    pub fn age_all(&self) {
        for lock in &self.backends {
            if let Some(bh) = lock.write().as_mut() {
                bh.age_all();
            }
        }
        self.episodes.write().retain(|_, v| {
            *v >>= 1;
            *v > 0
        });
    }

    pub fn len(&self) -> usize {
        self.backends
            .iter()
            .filter_map(|l| l.read().as_ref().map(|bh| bh.used.len()))
            .sum()
    }

    pub fn backend_len(&self, backend_id: u32) -> usize {
        self.backends
            .get(backend_id as usize)
            .and_then(|l| l.read().as_ref().map(|bh| bh.used.len()))
            .unwrap_or(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_record_hit_empty_slot_is_noop() {
        let heap = L2PriorityHeap::new(8);
        heap.record_hit_on(0, 0);
        heap.record_hit_on(0, 3);
        assert_eq!(heap.len(), 0);
        assert!(heap.evict_worst_on(0).is_none());
    }

    #[test]
    fn test_insert_and_evict_worst_order() {
        let heap = L2PriorityHeap::new(4);
        heap.insert_with_score_on(0, 0, 100, 5);
        heap.insert_with_score_on(0, 1, 200, 10);
        heap.insert_with_score_on(0, 2, 300, 10);
        heap.record_hit_on(0, 1);
        assert_eq!(heap.len(), 3);
        assert_eq!(heap.evict_worst_on(0), Some((0, 100)));
        assert_eq!(heap.evict_worst_on(0), Some((2, 300)));
        assert_eq!(heap.evict_worst_on(0), Some((1, 200)));
        assert_eq!(heap.evict_worst_on(0), None);
    }

    #[test]
    fn test_clear_and_find_block() {
        let heap = L2PriorityHeap::new(4);
        heap.insert_with_score_on(0, 1, 42, 10);
        heap.insert_with_score_on(0, 2, 99, 10);
        heap.clear_slot_on(0, 1);
        assert_eq!(heap.len(), 1);
        assert_eq!(heap.find_and_clear_block_any(42), None);
        assert_eq!(heap.find_and_clear_block_any(99), Some((0, 2)));
        assert_eq!(heap.len(), 0);
    }

    #[test]
    fn test_age_all_decrements_scores() {
        let heap = L2PriorityHeap::new(2);
        heap.insert_with_score_on(0, 0, 1, 10);
        heap.age_all();
        heap.insert_with_score_on(0, 1, 2, 10);
        assert_eq!(heap.evict_worst_on(0), Some((0, 1)));
    }

    #[test]
    fn test_overwrite_existing_slot() {
        let heap = L2PriorityHeap::new(2);
        heap.insert_with_score_on(0, 0, 10, 10);
        heap.insert_with_score_on(0, 0, 20, 10);
        assert_eq!(heap.len(), 1);
        assert_eq!(heap.evict_worst_on(0), Some((0, 20)));
    }

    #[test]
    fn test_multi_backend_isolation_and_top_blocks() {
        let heap = L2PriorityHeap::new_empty();
        heap.register_backend(0, 4);
        heap.register_backend(2, 4);
        heap.insert_with_score_on(0, 0, 1000, 100);
        heap.insert_with_score_on(2, 1, 2000, 5);
        heap.insert_with_score_on(2, 2, 2001, 90);
        heap.insert_with_score_on(2, 3, 2002, 50);

        assert_eq!(heap.len(), 4);
        assert_eq!(heap.backend_len(2), 3);

        let top = heap.top_blocks_on(2, 2);
        assert_eq!(top.len(), 2);
        assert_eq!(top[0].1, 2001);
        assert_eq!(top[1].1, 2002);

        assert_eq!(heap.evict_worst_any(), Some((2, 1, 2000)));
        assert_eq!(heap.find_and_clear_block_any(2002), Some((2, 3)));
        heap.unregister_backend(2);
        assert_eq!(heap.len(), 1);
        assert_eq!(heap.backend_len(0), 1);
    }

    #[test]
    fn test_volume_scoped_episodes_do_not_collide() {
        let heap = L2PriorityHeap::new(8);
        heap.insert_baleen_vol_on(0, 0, 100, 3, 42, 10, true);
        heap.insert_baleen_vol_on(0, 1, 200, 4, 42, 10, true);
        heap.record_hit_on(0, 0);
        heap.record_hit_on(0, 0);
        heap.record_hit_on(0, 0);

        heap.insert_baleen_vol_on(0, 2, 101, 3, 42, 10, true);
        heap.insert_baleen_vol_on(0, 3, 201, 4, 42, 10, true);

        assert_eq!(heap.evict_worst_on(0), Some((1, 200)));
        assert_eq!(heap.evict_worst_on(0), Some((3, 201)));
        assert_eq!(heap.evict_worst_on(0), Some((2, 101)));
        assert_eq!(heap.evict_worst_on(0), Some((0, 100)));
    }

    #[test]
    fn test_evict_worst_among_ignores_other_backends() {
        let heap = L2PriorityHeap::new_empty();
        heap.register_backend(0, 4);
        heap.register_backend(1, 4);
        heap.insert_with_score_on(0, 0, 1000, 50);
        heap.insert_with_score_on(1, 0, 2000, 1);

        assert_eq!(heap.evict_worst_among(&[0]), Some((0, 0, 1000)));
        assert_eq!(heap.backend_len(0), 0);
        assert_eq!(heap.backend_len(1), 1);
        assert!(heap.evict_worst_among(&[0]).is_none());
    }

    #[test]
    fn test_bottom_and_sample_blocks_on() {
        let heap = L2PriorityHeap::new(8);
        heap.insert_with_score_on(0, 0, 100, 40);
        heap.insert_with_score_on(0, 1, 101, 5);
        heap.insert_with_score_on(0, 2, 102, 15);
        heap.insert_with_score_on(0, 3, 103, 90);
        let bottom = heap.bottom_blocks_on(0, 2);
        assert_eq!(bottom.len(), 2);
        assert_eq!(bottom[0].1, 101);
        assert_eq!(bottom[1].1, 102);
        let sample = heap.sample_blocks_on(0, 2);
        assert_eq!(sample.len(), 2);
    }
}
