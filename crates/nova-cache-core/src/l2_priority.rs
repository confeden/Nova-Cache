use parking_lot::RwLock;
use std::collections::{BTreeSet, HashMap};
use std::sync::atomic::{AtomicU32, Ordering};

const SCORE_MAX: u32 = 100_000;
const MAX_EPISODES: usize = 16_384;
const MAX_EPISODE_HITS: u32 = 1_000;
const BALEEN_RANDOM_DHT_BONUS: u32 = 30;
const BALEEN_EPISODE_BONUS_MAX_HITS: u32 = 20;
const BALEEN_EPISODE_BONUS_SCALE: u32 = 3;

#[derive(Clone, Copy)]
struct SlotEntry {
    block_id: u64,
    file_id: u64,
    score: u32,
}

impl SlotEntry {
    const EMPTY: Self = Self {
        block_id: u64::MAX,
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

    fn insert_score(&mut self, slot_id: u32, block_id: u64, file_id: u64, score: u32) {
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
        let first = self.used.iter().next().copied()?;
        self.used.remove(&first);
        self.slots[first.1 as usize] = SlotEntry::EMPTY;
        Some((first.1, first.2))
    }

    fn worst_score(&self) -> Option<u32> {
        self.used.iter().next().map(|e| e.0)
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

    fn all_blocks(&self) -> Vec<(u32, u64, u64, u32)> {
        self.used
            .iter()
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
        let entries: Vec<(u32, u32, u64)> = self.used.iter().copied().collect();
        self.used.clear();
        for (score, slot_id, block_id) in entries {
            let new_score = score.saturating_sub(1);
            self.slots[slot_id as usize].score = new_score;
            self.used.insert((new_score, slot_id, block_id));
        }
    }
}

struct Inner {
    backends: HashMap<u32, BackendHeap>,
    episodes: HashMap<u64, u32>,
}

pub struct L2PriorityHeap {
    inner: RwLock<Inner>,
    pub hit_bonus: AtomicU32,
    pub sequential_penalty: AtomicU32,
    pub initial_score: AtomicU32,
}

impl L2PriorityHeap {
    pub fn new(max_slots_backend0: usize) -> Self {
        let mut backends = HashMap::new();
        if max_slots_backend0 > 0 {
            backends.insert(0, BackendHeap::new(max_slots_backend0));
        }
        Self {
            inner: RwLock::new(Inner {
                backends,
                episodes: HashMap::new(),
            }),
            hit_bonus: AtomicU32::new(50),
            sequential_penalty: AtomicU32::new(5),
            initial_score: AtomicU32::new(10),
        }
    }

    pub fn new_empty() -> Self {
        Self::new(0)
    }

    pub fn register_backend(&self, backend_id: u32, max_slots: usize) {
        let mut inner = self.inner.write();
        inner.backends.insert(backend_id, BackendHeap::new(max_slots));
    }

    pub fn unregister_backend(&self, backend_id: u32) {
        let mut inner = self.inner.write();
        inner.backends.remove(&backend_id);
    }

    pub fn set_hit_bonus(&self, val: u32) {
        self.hit_bonus.store(val, Ordering::Relaxed);
    }

    pub fn set_sequential_penalty(&self, val: u32) {
        self.sequential_penalty.store(val, Ordering::Relaxed);
    }

    pub fn set_initial_score(&self, val: u32) {
        self.initial_score.store(val, Ordering::Relaxed);
    }

    // === Per-backend API ===

    pub fn insert_with_score_on(&self, backend_id: u32, l2_slot: u32, block_id: u64, score: u32) {
        let mut inner = self.inner.write();
        if let Some(bh) = inner.backends.get_mut(&backend_id) {
            bh.insert_score(l2_slot, block_id, 0, score);
        }
    }

    /// Volume-scoped Baleen Disk-Head Time admission score so identical `file_id`
    /// values on different HDDs never share episode counters.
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
        let ep_key = if file_id != 0 {
            ((volume_id as u64) << 48) ^ file_id
        } else {
            0
        };
        self.insert_baleen_on(
            backend_id,
            l2_slot,
            block_id,
            ep_key,
            base_class_score,
            is_sequential,
        );
    }

    /// Baleen Disk-Head Time admission score with per-file episode grouping.
    /// Random reads receive +30 DHT bonus (avoiding full HDD seek latency), and
    /// sibling blocks of a previously hit file inherit up to +60 episode bonus.
    pub fn insert_baleen_on(
        &self,
        backend_id: u32,
        l2_slot: u32,
        block_id: u64,
        file_id: u64,
        base_class_score: u32,
        is_sequential: bool,
    ) {
        let mut inner = self.inner.write();
        let dht_bonus = if is_sequential { 0 } else { BALEEN_RANDOM_DHT_BONUS };
        let ep_hits = if file_id != 0 {
            inner.episodes.get(&file_id).copied().unwrap_or(0)
        } else {
            0
        };
        let ep_bonus = ep_hits.min(BALEEN_EPISODE_BONUS_MAX_HITS) * BALEEN_EPISODE_BONUS_SCALE;
        let score = base_class_score
            .saturating_add(dht_bonus)
            .saturating_add(ep_bonus)
            .min(SCORE_MAX);
        if let Some(bh) = inner.backends.get_mut(&backend_id) {
            bh.insert_score(l2_slot, block_id, file_id, score);
        }
    }

    pub fn record_hit_on(&self, backend_id: u32, l2_slot: u32) {
        let mut inner = self.inner.write();
        let bonus = self.hit_bonus.load(Ordering::Relaxed);
        let file_id = {
            let Some(bh) = inner.backends.get_mut(&backend_id) else {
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
            old.file_id
        };
        if file_id != 0 && (inner.episodes.len() < MAX_EPISODES || inner.episodes.contains_key(&file_id)) {
            let entry = inner.episodes.entry(file_id).or_insert(0);
            *entry = (*entry + 1).min(MAX_EPISODE_HITS);
        }
    }

    pub fn evict_worst_on(&self, backend_id: u32) -> Option<(u32, u64)> {
        let mut inner = self.inner.write();
        inner.backends.get_mut(&backend_id)?.evict_worst()
    }

    /// Evict the lowest-score entry strictly among `allowed_backends`.
    /// Prevents write-back eviction on fixed SSDs from displacing removable USB entries.
    pub fn evict_worst_among(&self, allowed_backends: &[u32]) -> Option<(u32, u32, u64)> {
        if allowed_backends.is_empty() {
            return None;
        }
        let mut inner = self.inner.write();
        let mut best_backend: Option<u32> = None;
        let mut best_score = u32::MAX;
        for &bid in allowed_backends {
            if let Some(bh) = inner.backends.get(&bid) {
                if let Some(sc) = bh.worst_score() {
                    if sc < best_score {
                        best_score = sc;
                        best_backend = Some(bid);
                    }
                }
            }
        }
        let bid = best_backend?;
        let (slot_id, block_id) = inner.backends.get_mut(&bid)?.evict_worst()?;
        Some((bid, slot_id, block_id))
    }

    pub fn evict_worst_any(&self) -> Option<(u32, u32, u64)> {
        let mut inner = self.inner.write();
        let mut best_backend: Option<u32> = None;
        let mut best_score = u32::MAX;
        for (&bid, bh) in &inner.backends {
            if let Some(sc) = bh.worst_score() {
                if sc < best_score {
                    best_score = sc;
                    best_backend = Some(bid);
                }
            }
        }
        let bid = best_backend?;
        let (slot_id, block_id) = inner.backends.get_mut(&bid)?.evict_worst()?;
        Some((bid, slot_id, block_id))
    }

    pub fn clear_slot_on(&self, backend_id: u32, l2_slot: u32) {
        let mut inner = self.inner.write();
        if let Some(bh) = inner.backends.get_mut(&backend_id) {
            bh.clear_slot(l2_slot);
        }
    }

    pub fn find_and_clear_block_any(&self, block_id: u64) -> Option<(u32, u32)> {
        let mut inner = self.inner.write();
        for (&bid, bh) in &mut inner.backends {
            if let Some(slot_id) = bh.find_and_clear_block(block_id) {
                return Some((bid, slot_id));
            }
        }
        None
    }

    pub fn worst_score_on(&self, backend_id: u32) -> Option<u32> {
        self.inner.read().backends.get(&backend_id)?.worst_score()
    }

    pub fn top_blocks_on(&self, backend_id: u32, limit: usize) -> Vec<(u32, u64, u64, u32)> {
        self.inner
            .read()
            .backends
            .get(&backend_id)
            .map(|bh| bh.top_blocks(limit))
            .unwrap_or_default()
    }

    pub fn bottom_blocks_on(&self, backend_id: u32, limit: usize) -> Vec<(u32, u64, u64, u32)> {
        self.inner
            .read()
            .backends
            .get(&backend_id)
            .map(|bh| bh.bottom_blocks(limit))
            .unwrap_or_default()
    }

    pub fn all_blocks_on(&self, backend_id: u32) -> Vec<(u32, u64, u64, u32)> {
        self.inner
            .read()
            .backends
            .get(&backend_id)
            .map(|bh| bh.all_blocks())
            .unwrap_or_default()
    }

    pub fn backend_len(&self, backend_id: u32) -> usize {
        self.inner
            .read()
            .backends
            .get(&backend_id)
            .map(|bh| bh.used.len())
            .unwrap_or(0)
    }

    // === Legacy backend-0 wrappers ===

    pub fn insert(&self, l2_slot: u32, block_id: u64, is_sequential: bool) {
        let score = if is_sequential {
            self.sequential_penalty.load(Ordering::Relaxed)
        } else {
            self.initial_score.load(Ordering::Relaxed)
        };
        self.insert_with_score_on(0, l2_slot, block_id, score);
    }

    pub fn insert_with_score(&self, l2_slot: u32, block_id: u64, score: u32) {
        self.insert_with_score_on(0, l2_slot, block_id, score);
    }

    pub fn insert_baleen(
        &self,
        l2_slot: u32,
        block_id: u64,
        file_id: u64,
        base_class_score: u32,
        is_sequential: bool,
    ) {
        self.insert_baleen_on(0, l2_slot, block_id, file_id, base_class_score, is_sequential);
    }

    pub fn record_hit(&self, l2_slot: u32) {
        self.record_hit_on(0, l2_slot);
    }

    pub fn evict_worst(&self) -> Option<(u32, u64)> {
        self.evict_worst_on(0)
    }

    pub fn clear_slot(&self, l2_slot: u32) {
        self.clear_slot_on(0, l2_slot);
    }

    pub fn find_and_clear_block(&self, block_id: u64) -> Option<u32> {
        let mut inner = self.inner.write();
        inner.backends.get_mut(&0)?.find_and_clear_block(block_id)
    }

    pub fn age_all(&self) {
        let mut inner = self.inner.write();
        for bh in inner.backends.values_mut() {
            bh.age_all();
        }
        inner.episodes.retain(|_, v| {
            *v >>= 1;
            *v > 0
        });
    }

    pub fn len(&self) -> usize {
        self.inner.read().backends.values().map(|bh| bh.used.len()).sum()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_record_hit_empty_slot_is_noop() {
        let heap = L2PriorityHeap::new(8);
        heap.record_hit(0);
        heap.record_hit(3);
        assert_eq!(heap.len(), 0);
        assert!(heap.evict_worst().is_none());
    }

    #[test]
    fn test_insert_and_evict_worst_order() {
        let heap = L2PriorityHeap::new(4);
        heap.insert(0, 100, true); // sequential_penalty = 5
        heap.insert(1, 200, false); // initial_score = 10
        heap.insert(2, 300, false); // initial_score = 10
        heap.record_hit(1); // 60
        assert_eq!(heap.len(), 3);
        assert_eq!(heap.evict_worst(), Some((0, 100)));
        assert_eq!(heap.evict_worst(), Some((2, 300)));
        assert_eq!(heap.evict_worst(), Some((1, 200)));
        assert_eq!(heap.evict_worst(), None);
    }

    #[test]
    fn test_clear_and_find_block() {
        let heap = L2PriorityHeap::new(4);
        heap.insert(1, 42, false);
        heap.insert(2, 99, false);
        heap.clear_slot(1);
        assert_eq!(heap.len(), 1);
        assert_eq!(heap.find_and_clear_block(42), None);
        assert_eq!(heap.find_and_clear_block(99), Some(2));
        assert_eq!(heap.len(), 0);
    }

    #[test]
    fn test_age_all_decrements_scores() {
        let heap = L2PriorityHeap::new(2);
        heap.insert(0, 1, false); // 10
        heap.age_all();
        heap.insert(1, 2, false); // 10
        assert_eq!(heap.evict_worst(), Some((0, 1)));
    }

    #[test]
    fn test_overwrite_existing_slot() {
        let heap = L2PriorityHeap::new(2);
        heap.insert(0, 10, false);
        heap.insert(0, 20, false);
        assert_eq!(heap.len(), 1);
        assert_eq!(heap.evict_worst(), Some((0, 20)));
    }

    #[test]
    fn test_insert_with_score_class_priority_order() {
        let heap = L2PriorityHeap::new(8);
        heap.insert_with_score(0, 1, 5);
        heap.insert_with_score(1, 2, 10);
        heap.insert_with_score(2, 3, 30);
        heap.insert_with_score(3, 4, 35);
        heap.insert_with_score(4, 5, 40);
        assert_eq!(heap.evict_worst(), Some((0, 1)));
        assert_eq!(heap.evict_worst(), Some((1, 2)));
        assert_eq!(heap.evict_worst(), Some((2, 3)));
        assert_eq!(heap.evict_worst(), Some((3, 4)));
        assert_eq!(heap.evict_worst(), Some((4, 5)));
    }

    #[test]
    fn test_baleen_dht_episode_boost_and_decay() {
        let heap = L2PriorityHeap::new(8);
        heap.insert_baleen(0, 100, 1, 10, true);
        heap.insert_baleen(1, 200, 2, 10, false);
        heap.insert_baleen(2, 300, 3, 10, true);
        heap.record_hit(2);
        heap.record_hit(2);
        heap.insert_baleen(3, 301, 3, 10, true);
        assert_eq!(heap.evict_worst(), Some((0, 100)));
        assert_eq!(heap.evict_worst(), Some((3, 301)));
        assert_eq!(heap.evict_worst(), Some((1, 200)));

        heap.age_all();
        heap.age_all();
        heap.insert_baleen(4, 302, 3, 10, true);
        heap.insert_baleen(5, 400, 4, 11, true);
        assert_eq!(heap.evict_worst(), Some((4, 302)));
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
        // Same file_id=42 on volume 3 (D:) vs volume 4 (E:)
        heap.insert_baleen_vol_on(0, 0, 100, 3, 42, 10, true);
        heap.insert_baleen_vol_on(0, 1, 200, 4, 42, 10, true);
        // Hit only D:'s block multiple times
        heap.record_hit_on(0, 0);
        heap.record_hit_on(0, 0);
        heap.record_hit_on(0, 0);

        // Next sibling block on D: inherits D:'s episode boost
        heap.insert_baleen_vol_on(0, 2, 101, 3, 42, 10, true);
        // Next sibling block on E: must NOT inherit D:'s episode boost
        heap.insert_baleen_vol_on(0, 3, 201, 4, 42, 10, true);

        // Worst score must be E:'s untouched block (slot 1, score 10), then E:'s sibling (slot 3, score 10),
        // ahead of D:'s boosted sibling (slot 2, score 19) and D:'s hot block (slot 0, score 160).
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
        heap.insert_with_score_on(1, 0, 2000, 1); // much lower score on USB backend 1

        // Evicting among fixed backend [0] must pick backend 0 and leave backend 1 intact.
        assert_eq!(heap.evict_worst_among(&[0]), Some((0, 0, 1000)));
        assert_eq!(heap.backend_len(0), 0);
        assert_eq!(heap.backend_len(1), 1);
        assert!(heap.evict_worst_among(&[0]).is_none());
    }

    #[test]
    fn test_bottom_blocks_on_returns_lowest_scores_first() {
        let heap = L2PriorityHeap::new(8);
        heap.insert_with_score_on(0, 0, 100, 40);
        heap.insert_with_score_on(0, 1, 101, 5);
        heap.insert_with_score_on(0, 2, 102, 15);
        heap.insert_with_score_on(0, 3, 103, 90);
        let bottom = heap.bottom_blocks_on(0, 2);
        assert_eq!(bottom.len(), 2);
        assert_eq!(bottom[0].1, 101);
        assert_eq!(bottom[0].3, 5);
        assert_eq!(bottom[1].1, 102);
        assert_eq!(bottom[1].3, 15);
    }
}
