//! Latency- and bandwidth-aware L2 placement and makespan-optimal parallel striping.
//!
//! Models each L2 device (NVMe SSD, SATA SSD, USB Flash) with its setup latency `L_i` (µs)
//! and 64 KB chunk service time `s_i` (µs). Uses a water-filling makespan solver over a
//! reference multi-chunk read (`N` chunks) so a slower device is included in `HotStripe`
//! only when it strictly lowers parallel completion time by >= 3%; otherwise it serves
//! `ColdOverflow` (preserving capacity without dragging down faster tiers).

use serde::{Deserialize, Serialize};

pub const DEFAULT_REFERENCE_CHUNKS: usize = 16;
pub const CHUNK_BYTES: f64 = 65_536.0;
const MIN_SPEEDUP_FACTOR: f64 = 0.97; // require >= 3% makespan reduction to join HotStripe

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BackendTierRole {
    HotStripe,
    ColdOverflow,
    Offline,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlacementClass {
    /// Small random metadata or latency-sensitive first chunks — prefer single fastest device.
    LatencyCritical,
    /// Multi-chunk read/sequential/game/shader data — stripe smoothly across `HotStripe`.
    ParallelStripe,
    /// Lower-priority cold blocks — prefer `ColdOverflow` to protect fast-tier headroom.
    ColdOverflow,
}

#[derive(Debug, Clone)]
pub struct BackendMetrics {
    pub backend_id: u8,
    pub seq_read_mbps: f64,
    pub seq_write_mbps: f64,
    pub rand_read_latency_us: f64,
    pub live_read_latency_us: f64,
    pub free_slots: usize,
    pub total_slots: usize,
    pub online: bool,
    pub draining: bool,
    pub removable: bool,
}

impl BackendMetrics {
    /// Effective read setup latency in microseconds (blends benchmark with live EWMA).
    #[inline]
    pub fn effective_latency_us(&self) -> f64 {
        let base = if self.rand_read_latency_us > 0.0 {
            self.rand_read_latency_us
        } else {
            250.0
        };
        let eff = if self.live_read_latency_us > 0.0 {
            0.8 * base + 0.2 * self.live_read_latency_us
        } else {
            base
        };
        eff.max(10.0)
    }

    /// Time in microseconds to transfer one 64 KB chunk at sequential read speed.
    #[inline]
    pub fn chunk_service_us(&self) -> f64 {
        let mbps = self.seq_read_mbps.max(5.0);
        (CHUNK_BYTES / (mbps * 1_048_576.0)) * 1_000_000.0
    }

    /// Time in microseconds to fetch a single 64 KB chunk end-to-end (`L_i + s_i`).
    #[inline]
    pub fn single_chunk_us(&self) -> f64 {
        self.effective_latency_us() + self.chunk_service_us()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BackendWeight {
    pub backend_id: u8,
    pub role: BackendTierRole,
    pub weight: u32,
    pub share_pct: f64,
    pub single_chunk_us: f64,
}

#[derive(Debug, Clone, Default)]
pub struct PlacementPlan {
    pub weights: Vec<BackendWeight>,
    /// Ordered fastest -> slowest online non-draining `HotStripe` backend IDs.
    pub hot_order: Vec<u8>,
    /// Ordered fastest -> slowest online non-draining `ColdOverflow` backend IDs.
    pub overflow_order: Vec<u8>,
    /// Smooth weighted interleaved schedule of `HotStripe` backend IDs.
    pub stripe_schedule: Vec<u8>,
    /// Estimated completion time (µs) for `reference_chunks` on `HotStripe`.
    pub estimated_makespan_us: f64,
}

fn gcd_usize(mut a: usize, mut b: usize) -> usize {
    while b != 0 {
        let t = b;
        b = a % b;
        a = t;
    }
    a.max(1)
}

/// Greedy exact integer water-filling allocation of `n_chunks` across `group`:
/// assigns each next chunk to the device with the smallest projected finish time
/// `L_i + (k_i + 1) * s_i`. Returns `(makespan_us, counts)`.
fn solve_water_filling(group: &[&BackendMetrics], n_chunks: usize) -> (f64, Vec<usize>) {
    let mut counts = vec![0usize; group.len()];
    if group.is_empty() || n_chunks == 0 {
        return (f64::INFINITY, counts);
    }
    for _ in 0..n_chunks {
        let mut best_idx = 0usize;
        let mut best_finish = f64::INFINITY;
        for (i, m) in group.iter().enumerate() {
            let finish = m.effective_latency_us() + (counts[i] + 1) as f64 * m.chunk_service_us();
            if finish < best_finish {
                best_finish = finish;
                best_idx = i;
            }
        }
        counts[best_idx] += 1;
    }
    let mut makespan = 0.0f64;
    for (i, m) in group.iter().enumerate() {
        if counts[i] > 0 {
            let finish = m.effective_latency_us() + counts[i] as f64 * m.chunk_service_us();
            if finish > makespan {
                makespan = finish;
            }
        }
    }
    (makespan, counts)
}

/// Smooth weighted round-robin (Nginx SWRR) schedule so every consecutive window
/// distributes chunks proportionally instead of clustering onto one drive.
fn build_smooth_schedule(pairs: &[(u8, usize)]) -> Vec<u8> {
    let active: Vec<(u8, usize)> = pairs.iter().copied().filter(|&(_, w)| w > 0).collect();
    if active.is_empty() {
        return Vec::new();
    }
    let mut g = active[0].1;
    for &(_, w) in &active[1..] {
        g = gcd_usize(g, w);
    }
    let reduced: Vec<(u8, i64)> = active.iter().map(|&(id, w)| (id, (w / g) as i64)).collect();
    let total_weight: i64 = reduced.iter().map(|&(_, w)| w).sum();
    let mut current: Vec<i64> = vec![0; reduced.len()];
    let mut schedule = Vec::with_capacity(total_weight as usize);

    for _ in 0..total_weight {
        let mut best_idx = 0usize;
        let mut best_val = i64::MIN;
        for i in 0..reduced.len() {
            current[i] += reduced[i].1;
            if current[i] > best_val {
                best_val = current[i];
                best_idx = i;
            }
        }
        current[best_idx] -= total_weight;
        schedule.push(reduced[best_idx].0);
    }
    schedule
}

/// Compute a latency- and bandwidth-aware placement plan for all registered backends.
pub fn compute_placement_plan(
    metrics: &[BackendMetrics],
    reference_chunks: usize,
) -> PlacementPlan {
    let n_chunks = reference_chunks.max(1);
    let mut active: Vec<&BackendMetrics> = metrics
        .iter()
        .filter(|m| m.online && !m.draining)
        .collect();
    active.sort_by(|a, b| {
        a.single_chunk_us()
            .partial_cmp(&b.single_chunk_us())
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.backend_id.cmp(&b.backend_id))
    });

    let any_fixed = active.iter().any(|m| !m.removable);

    let mut hot_group: Vec<&BackendMetrics> = Vec::new();
    let mut overflow_group: Vec<&BackendMetrics> = Vec::new();
    let mut current_makespan = f64::INFINITY;
    let mut current_counts: Vec<usize> = Vec::new();

    for cand in active {
        if any_fixed && cand.removable {
            overflow_group.push(cand);
            continue;
        }
        if hot_group.is_empty() {
            let (ms, counts) = solve_water_filling(&[cand], n_chunks);
            hot_group.push(cand);
            current_makespan = ms;
            current_counts = counts;
            continue;
        }
        // Only admit candidate into HotStripe if its single-chunk time beats the
        // current group makespan AND lowers the makespan by at least 3%.
        if cand.single_chunk_us() < current_makespan {
            let mut trial = hot_group.clone();
            trial.push(cand);
            let (trial_ms, trial_counts) = solve_water_filling(&trial, n_chunks);
            let all_used = trial_counts.last().copied().unwrap_or(0) > 0;
            if all_used && trial_ms < current_makespan * MIN_SPEEDUP_FACTOR {
                hot_group = trial;
                current_makespan = trial_ms;
                current_counts = trial_counts;
                continue;
            }
        }
        overflow_group.push(cand);
    }

    let total_hot: usize = current_counts.iter().sum();
    let mut weights: Vec<BackendWeight> = Vec::with_capacity(metrics.len());
    let mut schedule_pairs: Vec<(u8, usize)> = Vec::with_capacity(hot_group.len());
    let mut hot_order: Vec<u8> = Vec::with_capacity(hot_group.len());
    let mut overflow_order: Vec<u8> = Vec::with_capacity(overflow_group.len());

    let mut g = 0usize;
    for &c in &current_counts {
        if c > 0 {
            g = if g == 0 { c } else { gcd_usize(g, c) };
        }
    }
    g = g.max(1);

    for (m, &cnt) in hot_group.iter().zip(current_counts.iter()) {
        hot_order.push(m.backend_id);
        schedule_pairs.push((m.backend_id, cnt));
        let share = if total_hot > 0 {
            (cnt as f64 / total_hot as f64) * 100.0
        } else {
            0.0
        };
        weights.push(BackendWeight {
            backend_id: m.backend_id,
            role: BackendTierRole::HotStripe,
            weight: (cnt / g) as u32,
            share_pct: share,
            single_chunk_us: m.single_chunk_us(),
        });
    }

    for m in &overflow_group {
        overflow_order.push(m.backend_id);
        weights.push(BackendWeight {
            backend_id: m.backend_id,
            role: BackendTierRole::ColdOverflow,
            weight: 0,
            share_pct: 0.0,
            single_chunk_us: m.single_chunk_us(),
        });
    }

    for m in metrics.iter().filter(|m| !m.online || m.draining) {
        weights.push(BackendWeight {
            backend_id: m.backend_id,
            role: BackendTierRole::Offline,
            weight: 0,
            share_pct: 0.0,
            single_chunk_us: m.single_chunk_us(),
        });
    }

    weights.sort_by_key(|w| w.backend_id);
    let stripe_schedule = build_smooth_schedule(&schedule_pairs);

    PlacementPlan {
        weights,
        hot_order,
        overflow_order,
        stripe_schedule,
        estimated_makespan_us: if current_makespan.is_finite() {
            current_makespan
        } else {
            0.0
        },
    }
}

impl PlacementPlan {
    pub fn role_of(&self, backend_id: u8) -> BackendTierRole {
        self.weights
            .iter()
            .find(|w| w.backend_id == backend_id)
            .map(|w| w.role)
            .unwrap_or(BackendTierRole::Offline)
    }

    pub fn weight_of(&self, backend_id: u8) -> Option<&BackendWeight> {
        self.weights.iter().find(|w| w.backend_id == backend_id)
    }

    /// Deterministic ideal target backend (ignoring current free space).
    pub fn ideal_stripe_backend(
        &self,
        file_object: u64,
        chunk_idx: u64,
        class: PlacementClass,
    ) -> Option<u8> {
        match class {
            PlacementClass::LatencyCritical => self
                .hot_order
                .first()
                .copied()
                .or_else(|| self.overflow_order.first().copied()),
            PlacementClass::ParallelStripe => {
                if chunk_idx < 2 || self.stripe_schedule.is_empty() {
                    return self
                        .hot_order
                        .first()
                        .copied()
                        .or_else(|| self.overflow_order.first().copied());
                }
                let h = file_object
                    .wrapping_mul(0x9E37_79B9_7F4A_7C15)
                    .wrapping_add(chunk_idx);
                let idx = (h as usize) % self.stripe_schedule.len();
                Some(self.stripe_schedule[idx])
            }
            PlacementClass::ColdOverflow => self
                .overflow_order
                .first()
                .copied()
                .or_else(|| self.hot_order.last().copied()),
        }
    }

    /// Select the fastest `ColdOverflow` backend that is genuinely faster than the
    /// backing storage (`single_chunk_us < hdd_read_lat_us * 0.75`, or `<= 4_000.0` us
    /// when `hdd_read_lat_us <= 0.0`) and satisfies `eligible(backend_id)`.
    pub fn best_warm_overflow_backend<F>(
        &self,
        hdd_read_lat_us: f64,
        mut eligible: F,
    ) -> Option<u8>
    where
        F: FnMut(u8) -> bool,
    {
        let max_allowed_us = if hdd_read_lat_us > 0.0 {
            hdd_read_lat_us * 0.75
        } else {
            4_000.0
        };
        for &id in &self.overflow_order {
            let chunk_us = self
                .weight_of(id)
                .map(|w| w.single_chunk_us)
                .unwrap_or(f64::INFINITY);
            if chunk_us < max_allowed_us && eligible(id) {
                return Some(id);
            }
        }
        None
    }

    /// Pick the best backend that currently satisfies `has_space(backend_id)`.
    pub fn choose_target_backend<F>(
        &self,
        file_object: u64,
        chunk_idx: u64,
        class: PlacementClass,
        mut has_space: F,
    ) -> Option<u8>
    where
        F: FnMut(u8) -> bool,
    {
        if let Some(ideal) = self.ideal_stripe_backend(file_object, chunk_idx, class) {
            if has_space(ideal) {
                return Some(ideal);
            }
        }

        match class {
            PlacementClass::LatencyCritical | PlacementClass::ParallelStripe => {
                for &id in &self.hot_order {
                    if has_space(id) {
                        return Some(id);
                    }
                }
                for &id in &self.overflow_order {
                    if has_space(id) {
                        return Some(id);
                    }
                }
            }
            PlacementClass::ColdOverflow => {
                for &id in &self.overflow_order {
                    if has_space(id) {
                        return Some(id);
                    }
                }
                for &id in self.hot_order.iter().rev() {
                    if has_space(id) {
                        return Some(id);
                    }
                }
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk(id: u8, seq_mbps: f64, rand_lat_us: f64) -> BackendMetrics {
        BackendMetrics {
            backend_id: id,
            seq_read_mbps: seq_mbps,
            seq_write_mbps: seq_mbps * 0.6,
            rand_read_latency_us: rand_lat_us,
            live_read_latency_us: 0.0,
            free_slots: 1000,
            total_slots: 1000,
            online: true,
            draining: false,
            removable: false,
        }
    }

    #[test]
    fn test_three_identical_usbs_stripe_evenly() {
        let m = vec![mk(0, 33.0, 500.0), mk(1, 33.0, 500.0), mk(2, 33.0, 500.0)];
        let plan = compute_placement_plan(&m, 16);
        assert_eq!(plan.hot_order.len(), 3);
        assert!(plan.overflow_order.is_empty());
        for id in 0..3 {
            let w = plan.weight_of(id).unwrap();
            assert_eq!(w.role, BackendTierRole::HotStripe);
            assert!(w.share_pct >= 25.0 && w.share_pct <= 40.0, "share={}", w.share_pct);
        }
        // Consecutive window interleaves all 3 drives
        let first3: std::collections::HashSet<u8> =
            plan.stripe_schedule.iter().take(3).copied().collect();
        assert_eq!(first3.len(), 3);
    }

    #[test]
    fn test_fast_usb_plus_two_slow_usbs_proportional() {
        let m = vec![mk(0, 100.0, 400.0), mk(1, 33.0, 600.0), mk(2, 33.0, 600.0)];
        let plan = compute_placement_plan(&m, 16);
        assert_eq!(plan.hot_order.len(), 3);
        let s0 = plan.weight_of(0).unwrap().share_pct;
        let s1 = plan.weight_of(1).unwrap().share_pct;
        let s2 = plan.weight_of(2).unwrap().share_pct;
        assert!(s0 > s1 * 2.0, "fast USB should get >2x share: {s0} vs {s1}");
        assert!((s1 - s2).abs() < 1e-6);
    }

    #[test]
    fn test_nvme_plus_usb_keeps_usb_in_cold_overflow() {
        let m = vec![mk(0, 3000.0, 50.0), mk(1, 33.0, 500.0)];
        let plan = compute_placement_plan(&m, 16);
        assert_eq!(plan.hot_order, vec![0]);
        assert_eq!(plan.overflow_order, vec![1]);
        assert_eq!(plan.role_of(0), BackendTierRole::HotStripe);
        assert_eq!(plan.role_of(1), BackendTierRole::ColdOverflow);
        // ParallelStripe never sends hot blocks to USB when NVMe is healthy
        for chunk in 0..32u64 {
            assert_eq!(
                plan.choose_target_backend(0x1234, chunk, PlacementClass::ParallelStripe, |_| true),
                Some(0)
            );
        }
        // ColdOverflow prefers USB
        assert_eq!(
            plan.choose_target_backend(0x1234, 5, PlacementClass::ColdOverflow, |_| true),
            Some(1)
        );
    }

    #[test]
    fn test_nvme_plus_sata_both_hot_stripe_smoothly() {
        let m = vec![mk(0, 3000.0, 50.0), mk(1, 500.0, 120.0)];
        let plan = compute_placement_plan(&m, 16);
        assert_eq!(plan.hot_order, vec![0, 1]);
        let s0 = plan.weight_of(0).unwrap().share_pct;
        let s1 = plan.weight_of(1).unwrap().share_pct;
        assert!(s0 > 75.0 && s0 < 95.0, "NVMe share={s0}");
        assert!(s1 > 5.0 && s1 < 25.0, "SATA share={s1}");
        // LatencyCritical always picks NVMe
        assert_eq!(
            plan.choose_target_backend(0x999, 10, PlacementClass::LatencyCritical, |_| true),
            Some(0)
        );
        // First 2 chunks stay on NVMe for fast TTFF
        assert_eq!(
            plan.choose_target_backend(0x999, 0, PlacementClass::ParallelStripe, |_| true),
            Some(0)
        );
        assert_eq!(
            plan.choose_target_backend(0x999, 1, PlacementClass::ParallelStripe, |_| true),
            Some(0)
        );
    }

    #[test]
    fn test_single_and_empty_or_draining() {
        let plan_empty = compute_placement_plan(&[], 16);
        assert!(plan_empty.hot_order.is_empty());
        assert_eq!(
            plan_empty.choose_target_backend(1, 2, PlacementClass::ParallelStripe, |_| true),
            None
        );

        let mut d = mk(0, 500.0, 100.0);
        d.draining = true;
        let plan_draining = compute_placement_plan(&[d], 16);
        assert_eq!(plan_draining.role_of(0), BackendTierRole::Offline);
        assert_eq!(
            plan_draining.choose_target_backend(1, 2, PlacementClass::ParallelStripe, |_| true),
            None
        );

        let plan_one = compute_placement_plan(&[mk(3, 40.0, 500.0)], 16);
        assert_eq!(plan_one.hot_order, vec![3]);
        assert_eq!(plan_one.weight_of(3).unwrap().share_pct, 100.0);
    }

    #[test]
    fn test_best_warm_overflow_backend_gates_against_hdd_latency() {
        let ssd0 = mk(0, 460.0, 257.0);
        let ssd1 = mk(3, 323.0, 429.0);
        let usb3 = mk(1, 101.0, 1257.0); // ~1876 us per 64 KB chunk -> overflow behind 2 SSDs
        let usb2 = mk(2, 20.0, 12_000.0); // ~15 ms per 64 KB chunk
        let plan = compute_placement_plan(&[ssd0, ssd1, usb3, usb2], 16);
        assert_eq!(plan.overflow_order, vec![1, 2]);

        // Against 6.8 ms HDD -> picks USB 3.0 (1.88 ms < 5.1 ms)
        assert_eq!(plan.best_warm_overflow_backend(6_800.0, |_| true), Some(1));
        // If USB 3.0 is ineligible, USB 2.0 (~15 ms) is rejected against 6.8 ms HDD
        assert_eq!(plan.best_warm_overflow_backend(6_800.0, |id| id != 1), None);
        // Against a fast 0.5 ms backing drive -> USB 3.0 is rejected
        assert_eq!(plan.best_warm_overflow_backend(500.0, |_| true), None);
    }

    #[test]
    fn test_removable_never_joins_hot_stripe_when_fixed_online() {
        let mut h = mk(0, 460.0, 257.0);
        h.live_read_latency_us = 6_000.0;
        let mut i = mk(3, 323.0, 429.0);
        i.live_read_latency_us = 8_000.0;
        let mut g = mk(1, 101.0, 1257.0);
        g.removable = true;

        let plan = compute_placement_plan(&[h, i, g], 16);
        assert_eq!(plan.role_of(0), BackendTierRole::HotStripe);
        assert_eq!(plan.role_of(3), BackendTierRole::HotStripe);
        assert_eq!(plan.role_of(1), BackendTierRole::ColdOverflow);
        assert_eq!(plan.weight_of(1).unwrap().share_pct, 0.0);
    }

    #[test]
    fn test_removable_only_pool_still_stripes() {
        let mut g = mk(1, 100.0, 1200.0);
        g.removable = true;
        let mut f = mk(2, 34.0, 2400.0);
        f.removable = true;

        let plan = compute_placement_plan(&[g, f], 16);
        assert_eq!(plan.role_of(1), BackendTierRole::HotStripe);
        assert_eq!(plan.role_of(2), BackendTierRole::HotStripe);
        assert!(plan.weight_of(1).unwrap().share_pct > 0.0);
        assert!(plan.weight_of(2).unwrap().share_pct > 0.0);
    }
}
