//! # Markov Chain Correlation Predictor
//!
//! Tracks sequential access patterns (Block A -> Block B) to predict future reads.
//! Designed for high performance, no allocations during prediction, thread-safe.

use parking_lot::RwLock;

const NUM_SHARDS: usize = 64;
const SHARD_MASK: usize = NUM_SHARDS - 1;
const PREDICTOR_ENTRIES_PER_SHARD: usize = 8192;
const PREDICTOR_MASK: usize = PREDICTOR_ENTRIES_PER_SHARD - 1;

#[derive(Clone, Copy)]
struct PredictorEntry {
    block_a: u64,
    target_blocks: [u64; 2],
    target_confs: [u8; 2],
}

pub struct MarkovPredictor {
    shards: Vec<RwLock<Vec<PredictorEntry>>>,
}

impl MarkovPredictor {
    pub fn new() -> Self {
        let mut shards = Vec::with_capacity(NUM_SHARDS);
        for _ in 0..NUM_SHARDS {
            shards.push(RwLock::new(vec![
                PredictorEntry {
                    block_a: u64::MAX,
                    target_blocks: [u64::MAX, u64::MAX],
                    target_confs: [0, 0],
                };
                PREDICTOR_ENTRIES_PER_SHARD
            ]));
        }
        Self { shards }
    }

    #[inline]
    fn hash(block: u64) -> usize {
        let mut x = block;
        x ^= x >> 30;
        x = x.wrapping_mul(0xbf58476d1ce4e5b9);
        x ^= x >> 27;
        x = x.wrapping_mul(0x94d049bb133111eb);
        x ^= x >> 31;
        x as usize
    }

    /// Record a transition from block_a to block_b
    pub fn record_transition(&self, block_a: u64, block_b: u64) {
        if block_a == block_b || block_a == u64::MAX {
            return;
        }

        let h = Self::hash(block_a);
        let shard_idx = h & SHARD_MASK;
        let entry_idx = (h >> 6) & PREDICTOR_MASK;

        let mut shard = self.shards[shard_idx].write();
        let entry = &mut shard[entry_idx];

        if entry.block_a == block_a {
            if entry.target_blocks[0] == block_b {
                entry.target_confs[0] = entry.target_confs[0].saturating_add(1).min(10);
            } else if entry.target_blocks[1] == block_b {
                entry.target_confs[1] = entry.target_confs[1].saturating_add(1).min(10);
            } else if entry.target_blocks[0] == u64::MAX || entry.target_confs[0] == 0 {
                entry.target_blocks[0] = block_b;
                entry.target_confs[0] = 1;
            } else if entry.target_blocks[1] == u64::MAX || entry.target_confs[1] == 0 {
                entry.target_blocks[1] = block_b;
                entry.target_confs[1] = 1;
            } else {
                let victim = if entry.target_confs[0] <= entry.target_confs[1] {
                    0
                } else {
                    1
                };
                if entry.target_confs[victim] > 1 {
                    entry.target_confs[victim] -= 1;
                } else {
                    entry.target_blocks[victim] = block_b;
                    entry.target_confs[victim] = 1;
                }
            }
        } else {
            let max_conf = entry.target_confs[0].max(entry.target_confs[1]);
            if entry.block_a == u64::MAX || max_conf == 0 {
                entry.block_a = block_a;
                entry.target_blocks = [block_b, u64::MAX];
                entry.target_confs = [1, 0];
            } else {
                entry.target_confs[0] = entry.target_confs[0].saturating_sub(1);
                entry.target_confs[1] = entry.target_confs[1].saturating_sub(1);
                if entry.target_confs[0] == 0 && entry.target_confs[1] == 0 {
                    entry.block_a = block_a;
                    entry.target_blocks = [block_b, u64::MAX];
                    entry.target_confs = [1, 0];
                }
            }
        }
    }

    pub fn predict(&self, block_a: u64) -> Option<u64> {
        let h = Self::hash(block_a);
        let shard_idx = h & SHARD_MASK;
        let entry_idx = (h >> 6) & PREDICTOR_MASK;

        let shard = self.shards[shard_idx].read();
        let entry = &shard[entry_idx];

        if entry.block_a != block_a {
            return None;
        }
        let mut best: Option<(u64, u8)> = None;
        for i in 0..2 {
            let b = entry.target_blocks[i];
            let conf = entry.target_confs[i];
            if b != u64::MAX && b != block_a && conf >= 2 {
                if best.map(|(_, bc)| conf > bc).unwrap_or(true) {
                    best = Some((b, conf));
                }
            }
        }
        best.map(|(b, _)| b)
    }

    pub fn predict_chain_into(&self, block_a: u64, out: &mut [u64]) -> usize {
        let mut count = 0;
        let mut cur = block_a;
        while count < out.len() {
            let Some(next) = self.predict(cur) else {
                break;
            };
            if next == block_a || out[..count].contains(&next) {
                break;
            }
            out[count] = next;
            count += 1;
            cur = next;
        }
        count
    }

    pub fn predict_chain(&self, block_a: u64, max_depth: usize) -> Vec<u64> {
        let mut out = vec![0u64; max_depth];
        let n = self.predict_chain_into(block_a, &mut out);
        out.truncate(n);
        out
    }

    pub fn export_entries(&self, min_confidence: u8) -> Vec<(u64, u64, u8)> {
        let mut out = Vec::new();
        for shard_lock in &self.shards {
            let shard = shard_lock.read();
            for entry in shard.iter() {
                if entry.block_a == u64::MAX {
                    continue;
                }
                for i in 0..2 {
                    let b = entry.target_blocks[i];
                    let conf = entry.target_confs[i];
                    if b != u64::MAX && entry.block_a != b && conf >= min_confidence {
                        out.push((entry.block_a, b, conf));
                    }
                }
            }
        }
        out
    }

    pub fn import_entries(&self, entries: &[(u64, u64, u8)]) {
        for &(block_a, block_b, confidence) in entries {
            if block_a == u64::MAX || block_a == block_b || confidence == 0 {
                continue;
            }
            let h = Self::hash(block_a);
            let shard_idx = h & SHARD_MASK;
            let entry_idx = (h >> 6) & PREDICTOR_MASK;
            let clamped = confidence.min(10);

            let mut shard = self.shards[shard_idx].write();
            let entry = &mut shard[entry_idx];
            if entry.block_a == u64::MAX {
                entry.block_a = block_a;
                entry.target_blocks = [block_b, u64::MAX];
                entry.target_confs = [clamped, 0];
            } else if entry.block_a == block_a {
                if entry.target_blocks[0] == block_b {
                    entry.target_confs[0] = entry.target_confs[0].max(clamped);
                } else if entry.target_blocks[1] == block_b {
                    entry.target_confs[1] = entry.target_confs[1].max(clamped);
                } else if entry.target_blocks[0] == u64::MAX || entry.target_confs[0] == 0 {
                    entry.target_blocks[0] = block_b;
                    entry.target_confs[0] = clamped;
                } else if entry.target_blocks[1] == u64::MAX || entry.target_confs[1] == 0 {
                    entry.target_blocks[1] = block_b;
                    entry.target_confs[1] = clamped;
                } else {
                    let victim = if entry.target_confs[0] <= entry.target_confs[1] {
                        0
                    } else {
                        1
                    };
                    if clamped > entry.target_confs[victim] {
                        entry.target_blocks[victim] = block_b;
                        entry.target_confs[victim] = clamped;
                    }
                }
            } else {
                let existing_max = entry.target_confs[0].max(entry.target_confs[1]);
                if clamped > existing_max {
                    entry.block_a = block_a;
                    entry.target_blocks = [block_b, u64::MAX];
                    entry.target_confs = [clamped, 0];
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_predict_requires_confidence_two() {
        let p = MarkovPredictor::new();
        assert_eq!(p.predict(10), None);
        p.record_transition(10, 20);
        assert_eq!(p.predict(10), None);
        p.record_transition(10, 20);
        assert_eq!(p.predict(10), Some(20));
    }

    #[test]
    fn test_self_transition_ignored() {
        let p = MarkovPredictor::new();
        p.record_transition(5, 5);
        p.record_transition(5, 5);
        assert_eq!(p.predict(5), None);
    }

    #[test]
    fn test_conflict_reduces_confidence_and_replaces() {
        let p = MarkovPredictor::new();
        p.record_transition(1, 2);
        p.record_transition(1, 2); // slot 0: (2, 2)
        assert_eq!(p.predict(1), Some(2));
        // 2-way entry keeps second successor without destroying slot 0
        p.record_transition(1, 3); // slot 1: (3, 1)
        p.record_transition(1, 3); // slot 1: (3, 2)
        p.record_transition(1, 3); // slot 1: (3, 3) -> wins!
        assert_eq!(p.predict(1), Some(3));
        // A third distinct successor decays the weaker slot (2) and eventually replaces it
        p.record_transition(1, 4); // slot 0: (2, 1)
        p.record_transition(1, 4); // slot 0 replaced with (4, 1)
        let exported = p.export_entries(2);
        assert!(exported.contains(&(1, 3, 3)));
    }

    #[test]
    fn test_two_way_branching_and_predict_chain() {
        let p = MarkovPredictor::new();
        // Branching from 10 -> 20 and 10 -> 30 both retained
        p.record_transition(10, 20);
        p.record_transition(10, 20); // conf 2
        p.record_transition(10, 30);
        p.record_transition(10, 30);
        p.record_transition(10, 30); // conf 3
        let exported = p.export_entries(2);
        assert!(exported.contains(&(10, 20, 2)));
        assert!(exported.contains(&(10, 30, 3)));

        // Chain: 1 -> 2 -> 3 -> 4
        for (a, b) in [(1, 2), (2, 3), (3, 4)] {
            p.record_transition(a, b);
            p.record_transition(a, b);
        }
        assert_eq!(p.predict_chain(1, 3), vec![2, 3, 4]);

        // Cycle protection: 50 -> 51 -> 50
        for (a, b) in [(50, 51), (51, 50)] {
            p.record_transition(a, b);
            p.record_transition(a, b);
        }
        assert_eq!(p.predict_chain(50, 4), vec![51]);
    }

    #[test]
    fn test_export_and_import_roundtrip() {
        let p = MarkovPredictor::new();
        p.record_transition(100, 101);
        p.record_transition(100, 101);
        p.record_transition(100, 101); // conf = 3
        p.record_transition(200, 201); // conf = 1 (should be excluded by min_confidence=2)

        let exported = p.export_entries(2);
        assert_eq!(exported, vec![(100, 101, 3)]);

        let p2 = MarkovPredictor::new();
        p2.import_entries(&exported);
        assert_eq!(p2.predict(100), Some(101));
        assert_eq!(p2.predict(200), None);
    }
}
