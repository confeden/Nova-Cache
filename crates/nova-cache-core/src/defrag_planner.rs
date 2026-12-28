//! Pure, unit-testable planning core for smart seamless HDD defragmentation.
//!
//! Provides:
//! - ZBR 3-zone layout (`OuterHot`, `MiddleActive`, `InnerCold`) avoiding NTFS `$MFT` zone.
//! - Free-space bitmap run index with 64 KB / 16-cluster alignment and partial-segment allocation.
//! - Seek-Penalty scoring so already-large contiguous runs are left untouched while shattered
//!   torrents and hot cold-miss files are prioritized.
//! - Trace-driven cold-start co-location packing into `OuterHot`.
//! - Micro-chunk splitting (1..=8 MB) so every `FSCTL_MOVE_FILE` yields promptly on external I/O.
//! - `VssPauseStateMachine` enforcing a hard <= 24 hour pause cap followed by a mandatory grace
//!   window for scheduled shadow copies.

use crate::config::DefragConfig;

/// Absolute hard cap on continuous VSS pause duration (24 hours in milliseconds).
pub const HARD_MAX_VSS_PAUSE_MS: u64 = 24 * 60 * 60 * 1_000;

/// Maximum total payload for a single cold-start co-location burst pack (256 MB).
pub const MAX_COLOCATION_GROUP_BYTES: u64 = 256 * 1024 * 1024;

/// Maximum individual file size eligible for `LaunchReplay` co-location packing (32 MB).
/// Prevents giant game archives (whose header alone was touched at startup) from
/// pushing apart neighboring launch files or consuming the whole group cap.
pub const MAX_COLOCATION_SINGLE_FILE_BYTES: u64 = 32 * 1024 * 1024;

/// Maximum single file size placed directly into `OuterHot` (2 GB); larger hot files
/// are kept in `MiddleActive` instead of being forced into slow `InnerCold`.
pub const MAX_OUTER_HOT_SINGLE_FILE_BYTES: u64 = 2 * 1024 * 1024 * 1024;

/// Wire constants matching `nova_cache_driver_comm::shared_mem::IoClass`.
pub const IO_CLASS_NORMAL: u8 = 0;
pub const IO_CLASS_SYSTEM_CODE: u8 = 1;
pub const IO_CLASS_GAME_AND_SHADER: u8 = 2;
pub const IO_CLASS_SMALL_RANDOM_META: u8 = 3;
pub const IO_CLASS_BYPASS_L2: u8 = 4;

/// A single virtual-to-logical extent run of an NTFS file.
/// `lcn == None` denotes a sparse/virtual hole (never passed to `FSCTL_MOVE_FILE`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExtentRun {
    pub vcn: u64,
    pub lcn: Option<u64>,
    pub len_clusters: u64,
}

/// Contiguous run of unallocated clusters on an NTFS volume.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FreeRun {
    pub start_lcn: u64,
    pub len_clusters: u64,
}

/// Logical LBA zone mirroring physical CAV HDD track speeds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiskZone {
    /// Outer tracks (0%..25%, skipping boot & `$MFT` zone) — highest MB/s.
    OuterHot,
    /// Middle tracks (25%..72%) — general active files + free gap band.
    MiddleActive,
    /// Inner tracks (72%..100%) — large static cold files / torrents.
    InnerCold,
}

/// Precomputed zone boundaries in LCN cluster coordinates.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ZoneLayout {
    pub total_clusters: u64,
    pub outer_start: u64,
    pub outer_end: u64,
    pub middle_start: u64,
    pub middle_end: u64,
    pub gap_start: u64,
    pub inner_start: u64,
    pub inner_end: u64,
    pub mft_reserved: Option<(u64, u64)>,
}

impl ZoneLayout {
    pub fn new(total_clusters: u64, mft_zone_start: u64, mft_zone_end: u64) -> Self {
        let boot_guard = 256u64.min(total_clusters / 20);
        let outer_end = (total_clusters / 4).max(boot_guard);
        let middle_end = ((total_clusters as u128 * 72) / 100) as u64;
        let gap_start = ((total_clusters as u128 * 55) / 100) as u64;
        let mft_reserved = if mft_zone_end > mft_zone_start && mft_zone_start < total_clusters {
            Some((mft_zone_start, mft_zone_end.min(total_clusters)))
        } else {
            None
        };
        Self {
            total_clusters,
            outer_start: boot_guard,
            outer_end,
            middle_start: outer_end,
            middle_end,
            gap_start: gap_start.max(outer_end).min(middle_end),
            inner_start: middle_end,
            inner_end: total_clusters,
            mft_reserved,
        }
    }

    pub fn zone_bounds(&self, zone: DiskZone) -> (u64, u64) {
        match zone {
            DiskZone::OuterHot => (self.outer_start, self.outer_end),
            DiskZone::MiddleActive => (self.middle_start, self.middle_end),
            DiskZone::InnerCold => (self.inner_start, self.inner_end),
        }
    }

    pub fn zone_of_lcn(&self, lcn: u64) -> DiskZone {
        if lcn < self.outer_end {
            DiskZone::OuterHot
        } else if lcn < self.middle_end {
            DiskZone::MiddleActive
        } else {
            DiskZone::InnerCold
        }
    }

    /// Reserved LCN intervals that allocator must never place data inside.
    pub fn reserved_ranges(&self) -> Vec<(u64, u64)> {
        let mut ranges = Vec::with_capacity(2);
        if self.outer_start > 0 {
            ranges.push((0, self.outer_start));
        }
        if let Some(mft) = self.mft_reserved {
            ranges.push(mft);
        }
        ranges
    }
}

/// Heat & placement class derived from Nova Cache `IoClass`, `LaunchReplay`, and file size.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileHeatClass {
    LaunchBurst,
    HotSystemOrGame,
    SmallRandomMeta,
    Normal,
    ColdSpacehog,
}

impl FileHeatClass {
    pub fn target_zone(self, enable_zbr_zoning: bool) -> DiskZone {
        if !enable_zbr_zoning {
            return DiskZone::MiddleActive;
        }
        match self {
            FileHeatClass::LaunchBurst
            | FileHeatClass::HotSystemOrGame
            | FileHeatClass::SmallRandomMeta => DiskZone::OuterHot,
            FileHeatClass::Normal => DiskZone::MiddleActive,
            FileHeatClass::ColdSpacehog => DiskZone::InnerCold,
        }
    }

    pub fn target_zone_for_size(self, enable_zbr_zoning: bool, file_bytes: u64) -> DiskZone {
        if !enable_zbr_zoning {
            return DiskZone::MiddleActive;
        }
        if self == FileHeatClass::HotSystemOrGame && file_bytes > MAX_OUTER_HOT_SINGLE_FILE_BYTES {
            return DiskZone::MiddleActive;
        }
        self.target_zone(enable_zbr_zoning)
    }

    pub fn heat_weight(self) -> f64 {
        match self {
            FileHeatClass::LaunchBurst => 4.0,
            FileHeatClass::HotSystemOrGame => 2.5,
            FileHeatClass::SmallRandomMeta => 2.0,
            FileHeatClass::Normal => 1.0,
            FileHeatClass::ColdSpacehog => 0.85,
        }
    }
}

/// Real per-file access telemetry collected by the service for ZBR heat classification.
#[derive(Debug, Clone, Copy, Default)]
pub struct FileHeatTelemetry {
    pub file_size_bytes: u64,
    pub hdd_misses: u32,
    pub read_hits: u32,
    pub seq_reads: u32,
    pub rand_reads: u32,
    pub io_class_code: u8,
    pub is_in_launch_burst: bool,
}

/// Classifies a file's placement heat class using real access telemetry and `IoClass`,
/// ensuring large hot game archives are not exiled to slow `InnerCold` tracks.
pub fn classify_file_heat(t: &FileHeatTelemetry) -> FileHeatClass {
    if t.is_in_launch_burst {
        return FileHeatClass::LaunchBurst;
    }
    if t.io_class_code == IO_CLASS_SYSTEM_CODE || t.io_class_code == IO_CLASS_GAME_AND_SHADER {
        return FileHeatClass::HotSystemOrGame;
    }
    if t.io_class_code == IO_CLASS_SMALL_RANDOM_META {
        return FileHeatClass::SmallRandomMeta;
    }
    let total_reads = t.seq_reads.saturating_add(t.rand_reads);
    if t.hdd_misses >= 16 && t.rand_reads.saturating_mul(3) >= total_reads {
        return FileHeatClass::HotSystemOrGame;
    }
    if t.file_size_bytes < 16 * 1024 * 1024
        && t.rand_reads > t.seq_reads
        && t.hdd_misses.saturating_add(t.read_hits) >= 4
    {
        return FileHeatClass::SmallRandomMeta;
    }
    if t.io_class_code == IO_CLASS_BYPASS_L2
        || (t.file_size_bytes >= 100 * 1024 * 1024 && t.hdd_misses < 16 && t.read_hits < 16)
        || (t.file_size_bytes >= 256 * 1024 * 1024 && t.seq_reads > t.rand_reads.saturating_mul(4))
    {
        return FileHeatClass::ColdSpacehog;
    }
    FileHeatClass::Normal
}

/// Compact extent profile of a candidate file.
#[derive(Debug, Clone)]
pub struct FileFragmentProfile {
    pub file_id: u64,
    pub volume_id: u32,
    pub bytes_per_cluster: u32,
    pub total_clusters: u64,
    pub extents: Vec<ExtentRun>,
    pub heat: FileHeatClass,
    pub is_compressed_or_sparse: bool,
    pub hdd_misses: u32,
}

impl FileFragmentProfile {
    pub fn physical_extent_count(&self) -> usize {
        self.extents.iter().filter(|e| e.lcn.is_some()).count()
    }

    pub fn allocated_clusters(&self) -> u64 {
        self.extents
            .iter()
            .filter(|e| e.lcn.is_some())
            .map(|e| e.len_clusters)
            .sum()
    }

    pub fn first_lcn(&self) -> Option<u64> {
        self.extents.iter().find_map(|e| e.lcn)
    }
}

/// Single aligned micro-chunk ready for `FSCTL_MOVE_FILE`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MoveChunk {
    pub file_id: u64,
    pub start_vcn: u64,
    pub target_lcn: u64,
    pub cluster_count: u32,
}

/// Computed priority score for a defragmentation candidate.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CandidateScore {
    pub file_id: u64,
    pub priority: f64,
    pub effective_extra_seeks: u64,
    pub zone_mismatch: bool,
    pub move_bytes: u64,
    pub target_zone: DiskZone,
}

/// Alignment in clusters: at least 64 KB AND at least 16 clusters (satisfies both NTFS
/// compressed/sparse 16-cluster alignment and VSS 16 KB+ alignment).
#[inline]
pub fn safe_alignment_clusters(bytes_per_cluster: u32) -> u64 {
    let bpc = bytes_per_cluster.max(512) as u64;
    let for_64k = (65_536 + bpc - 1) / bpc;
    for_64k.max(16)
}

#[inline]
fn align_up(val: u64, align: u64) -> u64 {
    if align <= 1 {
        return val;
    }
    let rem = val % align;
    if rem == 0 {
        val
    } else {
        val.saturating_add(align - rem)
    }
}

#[inline]
fn subtract_reserved(start: u64, end: u64, reserved: &[(u64, u64)], out: &mut Vec<FreeRun>) {
    if end <= start {
        return;
    }
    let mut cur = start;
    for &(rs, re) in reserved {
        if re <= cur {
            continue;
        }
        if rs >= end {
            break;
        }
        if rs > cur {
            out.push(FreeRun {
                start_lcn: cur,
                len_clusters: rs - cur,
            });
        }
        cur = re.max(cur);
        if cur >= end {
            return;
        }
    }
    if cur < end {
        out.push(FreeRun {
            start_lcn: cur,
            len_clusters: end - cur,
        });
    }
}

/// Streaming multi-window accumulator that converts arbitrary-sized NTFS volume bitmaps
/// (including > 2 TB volumes) into sorted, reserved-filtered `FreeRun`s while coalescing
/// runs across chunk boundaries and handling NTFS 8-cluster round-down overlaps.
pub struct BitmapRunAccumulator {
    reserved: Vec<(u64, u64)>,
    min_run_clusters: u64,
    runs: Vec<FreeRun>,
    open_start: Option<u64>,
    cursor_lcn: u64,
    initialized: bool,
}

impl BitmapRunAccumulator {
    pub fn new(reserved_ranges: &[(u64, u64)], min_run_clusters: u64) -> Self {
        let mut reserved: Vec<(u64, u64)> = reserved_ranges
            .iter()
            .copied()
            .filter(|&(s, e)| e > s)
            .collect();
        reserved.sort_unstable_by_key(|&(s, _)| s);
        Self {
            reserved,
            min_run_clusters: min_run_clusters.max(1),
            runs: Vec::new(),
            open_start: None,
            cursor_lcn: 0,
            initialized: false,
        }
    }

    fn flush_run(&mut self, start: u64, end: u64) {
        if end <= start {
            return;
        }
        let mut tmp = Vec::new();
        subtract_reserved(start, end, &self.reserved, &mut tmp);
        for run in tmp {
            if run.len_clusters >= self.min_run_clusters {
                self.runs.push(run);
            }
        }
    }

    pub fn push_chunk(&mut self, starting_lcn: u64, bits_in_chunk: u64, bitmap: &[u8]) {
        let max_bits = bits_in_chunk.min((bitmap.len() as u64).saturating_mul(8));
        if max_bits == 0 {
            return;
        }

        let mut skip_bits = 0u64;
        if !self.initialized {
            self.cursor_lcn = starting_lcn;
            self.initialized = true;
        } else if starting_lcn > self.cursor_lcn {
            if let Some(s) = self.open_start.take() {
                self.flush_run(s, self.cursor_lcn);
            }
            self.cursor_lcn = starting_lcn;
        } else if starting_lcn < self.cursor_lcn {
            skip_bits = self.cursor_lcn - starting_lcn;
            if skip_bits >= max_bits {
                return;
            }
        }

        let mut idx = skip_bits;
        // Align up to a byte boundary before using whole-byte fast paths.
        while idx < max_bits && (idx & 7) != 0 {
            let byte = bitmap[(idx / 8) as usize];
            let allocated = ((byte >> (idx & 7)) & 1) != 0;
            let lcn = starting_lcn + idx;
            if !allocated {
                if self.open_start.is_none() {
                    self.open_start = Some(lcn);
                }
            } else if let Some(s) = self.open_start.take() {
                self.flush_run(s, lcn);
            }
            idx += 1;
        }

        while idx + 8 <= max_bits {
            let byte = bitmap[(idx / 8) as usize];
            let lcn = starting_lcn + idx;
            if byte == 0xFF {
                if let Some(s) = self.open_start.take() {
                    self.flush_run(s, lcn);
                }
            } else if byte == 0x00 {
                if self.open_start.is_none() {
                    self.open_start = Some(lcn);
                }
            } else {
                for bit in 0..8u64 {
                    let allocated = ((byte >> bit) & 1) != 0;
                    let blcn = lcn + bit;
                    if !allocated {
                        if self.open_start.is_none() {
                            self.open_start = Some(blcn);
                        }
                    } else if let Some(s) = self.open_start.take() {
                        self.flush_run(s, blcn);
                    }
                }
            }
            idx += 8;
        }

        while idx < max_bits {
            let byte = bitmap[(idx / 8) as usize];
            let allocated = ((byte >> (idx & 7)) & 1) != 0;
            let lcn = starting_lcn + idx;
            if !allocated {
                if self.open_start.is_none() {
                    self.open_start = Some(lcn);
                }
            } else if let Some(s) = self.open_start.take() {
                self.flush_run(s, lcn);
            }
            idx += 1;
        }

        self.cursor_lcn = starting_lcn.saturating_add(max_bits);
    }

    pub fn finish(mut self) -> FreeSpaceMap {
        if let Some(s) = self.open_start.take() {
            self.flush_run(s, self.cursor_lcn);
        }
        FreeSpaceMap { runs: self.runs }
    }
}

/// Sorted list of free cluster runs extracted from `FSCTL_GET_VOLUME_BITMAP`.
#[derive(Debug, Clone, Default)]
pub struct FreeSpaceMap {
    runs: Vec<FreeRun>,
}

impl FreeSpaceMap {
    /// Builds a `FreeSpaceMap` from an NTFS bitmap byte slice (bit 0 = free, bit 1 = allocated).
    /// Excludes any overlapping `reserved_ranges` (`[start, end)` LCN intervals).
    pub fn from_bitmap(
        starting_lcn: u64,
        total_clusters: u64,
        bitmap: &[u8],
        reserved_ranges: &[(u64, u64)],
    ) -> Self {
        let mut acc = BitmapRunAccumulator::new(reserved_ranges, 1);
        acc.push_chunk(starting_lcn, total_clusters, bitmap);
        acc.finish()
    }

    pub fn from_runs(mut runs: Vec<FreeRun>) -> Self {
        runs.retain(|r| r.len_clusters > 0);
        runs.sort_unstable_by_key(|r| r.start_lcn);
        Self { runs }
    }

    pub fn run_count(&self) -> usize {
        self.runs.len()
    }

    pub fn total_free_clusters(&self) -> u64 {
        self.runs.iter().map(|r| r.len_clusters).sum()
    }

    /// First-fit aligned allocation strictly within `[bound_start, bound_end)`.
    /// Picks the lowest-LCN hole to pack hot data tightly near outer tracks.
    fn allocate_first_fit_in_bounds(
        &mut self,
        bound_start: u64,
        bound_end: u64,
        needed_clusters: u64,
        align_clusters: u64,
    ) -> Option<u64> {
        if needed_clusters == 0 || bound_end <= bound_start {
            return None;
        }
        for i in 0..self.runs.len() {
            let run = self.runs[i];
            let run_end = run.start_lcn.saturating_add(run.len_clusters);
            if run_end <= bound_start {
                continue;
            }
            if run.start_lcn >= bound_end {
                break;
            }
            let win_start = run.start_lcn.max(bound_start);
            let win_end = run_end.min(bound_end);
            let aligned = align_up(win_start, align_clusters);
            if aligned >= win_end || win_end - aligned < needed_clusters {
                continue;
            }
            self.consume_slice(i, aligned, needed_clusters);
            return Some(aligned);
        }
        None
    }

    /// Best-fit aligned allocation strictly within `[bound_start, bound_end)`.
    /// Prefers exact fits or clean remainders over leaving tiny unusable slivers.
    fn allocate_in_bounds(
        &mut self,
        bound_start: u64,
        bound_end: u64,
        needed_clusters: u64,
        align_clusters: u64,
    ) -> Option<u64> {
        if needed_clusters == 0 || bound_end <= bound_start {
            return None;
        }
        let min_good_slack = align_clusters.saturating_mul(4);
        let mut best: Option<(usize, u64, bool, u64)> = None; // (run_idx, aligned_start, is_sliver, slack)
        for (i, run) in self.runs.iter().enumerate() {
            let run_end = run.start_lcn.saturating_add(run.len_clusters);
            if run_end <= bound_start {
                continue;
            }
            if run.start_lcn >= bound_end {
                break;
            }
            let win_start = run.start_lcn.max(bound_start);
            let win_end = run_end.min(bound_end);
            let aligned = align_up(win_start, align_clusters);
            if aligned >= win_end || win_end - aligned < needed_clusters {
                continue;
            }
            let slack = (win_end - aligned) - needed_clusters;
            let is_sliver = slack > 0 && slack < min_good_slack;
            match best {
                None => best = Some((i, aligned, is_sliver, slack)),
                Some((_, _, best_sliver, best_slack))
                    if (is_sliver, slack) < (best_sliver, best_slack) =>
                {
                    best = Some((i, aligned, is_sliver, slack));
                }
                _ => {}
            }
        }
        let (idx, alloc_start, _, _) = best?;
        self.consume_slice(idx, alloc_start, needed_clusters);
        Some(alloc_start)
    }

    fn consume_slice(&mut self, run_idx: usize, start: u64, len: u64) {
        let run = self.runs[run_idx];
        let run_end = run.start_lcn + run.len_clusters;
        let alloc_end = start + len;
        let left_len = start.saturating_sub(run.start_lcn);
        let right_len = run_end.saturating_sub(alloc_end);

        match (left_len > 0, right_len > 0) {
            (false, false) => {
                self.runs.remove(run_idx);
            }
            (true, false) => {
                self.runs[run_idx].len_clusters = left_len;
            }
            (false, true) => {
                self.runs[run_idx] = FreeRun {
                    start_lcn: alloc_end,
                    len_clusters: right_len,
                };
            }
            (true, true) => {
                self.runs[run_idx].len_clusters = left_len;
                self.runs.insert(
                    run_idx + 1,
                    FreeRun {
                        start_lcn: alloc_end,
                        len_clusters: right_len,
                    },
                );
            }
        }
    }

    /// Allocates a single contiguous aligned hole, preferring `zone` and falling back
    /// only to safe adjacent zones (never moving hot data into `InnerCold`).
    pub fn allocate_in_zone(
        &mut self,
        zone: DiskZone,
        layout: &ZoneLayout,
        needed_clusters: u64,
        align_clusters: u64,
    ) -> Option<u64> {
        let order: &[DiskZone] = match zone {
            DiskZone::OuterHot => &[DiskZone::OuterHot, DiskZone::MiddleActive],
            DiskZone::MiddleActive => &[
                DiskZone::MiddleActive,
                DiskZone::OuterHot,
                DiskZone::InnerCold,
            ],
            DiskZone::InnerCold => &[DiskZone::InnerCold, DiskZone::MiddleActive],
        };
        for &z in order {
            let (s, e) = layout.zone_bounds(z);
            let res = if zone == DiskZone::OuterHot && z == DiskZone::OuterHot {
                self.allocate_first_fit_in_bounds(s, e, needed_clusters, align_clusters)
            } else {
                self.allocate_in_bounds(s, e, needed_clusters, align_clusters)
            };
            if let Some(lcn) = res {
                return Some(lcn);
            }
        }
        None
    }

    /// Allocates largest contiguous segments (>= `min_segment_clusters`) covering up to
    /// `total_needed` clusters. Used when a multi-GB torrent has no single contiguous hole.
    pub fn allocate_partial_segments(
        &mut self,
        zone: DiskZone,
        layout: &ZoneLayout,
        total_needed: u64,
        min_segment_clusters: u64,
        align_clusters: u64,
    ) -> Vec<(u64, u64)> {
        let (bs, be) = layout.zone_bounds(zone);
        let fallback_bounds: &[(u64, u64)] = match zone {
            DiskZone::OuterHot => &[(bs, be), (layout.middle_start, layout.middle_end)],
            DiskZone::MiddleActive => &[
                (bs, be),
                (layout.outer_start, layout.outer_end),
                (layout.inner_start, layout.inner_end),
            ],
            DiskZone::InnerCold => &[(bs, be), (layout.middle_start, layout.middle_end)],
        };

        let mut out = Vec::new();
        let mut remaining = total_needed;

        while remaining >= min_segment_clusters {
            let mut best: Option<(usize, u64, u64)> = None;
            for &(zs, ze) in fallback_bounds {
                for (i, run) in self.runs.iter().enumerate() {
                    let run_end = run.start_lcn.saturating_add(run.len_clusters);
                    if run_end <= zs {
                        continue;
                    }
                    if run.start_lcn >= ze {
                        break;
                    }
                    let aligned = align_up(run.start_lcn.max(zs), align_clusters);
                    let win_end = run_end.min(ze);
                    if aligned >= win_end {
                        continue;
                    }
                    let avail = win_end - aligned;
                    let aligned_avail = (avail / align_clusters) * align_clusters;
                    if aligned_avail < min_segment_clusters {
                        continue;
                    }
                    match best {
                        None => best = Some((i, aligned, aligned_avail)),
                        Some((_, _, blen)) if aligned_avail > blen => {
                            best = Some((i, aligned, aligned_avail));
                        }
                        _ => {}
                    }
                }
                if best.is_some() {
                    break;
                }
            }
            let Some((idx, start, avail)) = best else {
                break;
            };
            let take = avail.min(remaining);
            let aligned_take = if take == remaining {
                take
            } else {
                (take / align_clusters) * align_clusters
            };
            if aligned_take == 0 {
                break;
            }
            self.consume_slice(idx, start, aligned_take);
            out.push((start, aligned_take));
            remaining -= aligned_take;
        }

        out
    }

    /// Returns a freed range back to the map and coalesces with neighbors.
    pub fn mark_freed(&mut self, start_lcn: u64, len_clusters: u64) {
        if len_clusters == 0 {
            return;
        }
        let end = start_lcn.saturating_add(len_clusters);
        let pos = self.runs.partition_point(|r| r.start_lcn < start_lcn);
        self.runs.insert(
            pos,
            FreeRun {
                start_lcn,
                len_clusters,
            },
        );
        // Merge with previous if adjacent/overlapping
        let mut idx = pos;
        if idx > 0 {
            let prev_end = self.runs[idx - 1].start_lcn + self.runs[idx - 1].len_clusters;
            if prev_end >= self.runs[idx].start_lcn {
                let merged_end = prev_end.max(end);
                self.runs[idx - 1].len_clusters = merged_end - self.runs[idx - 1].start_lcn;
                self.runs.remove(idx);
                idx -= 1;
            }
        }
        // Merge with following runs if adjacent/overlapping
        while idx + 1 < self.runs.len() {
            let cur_end = self.runs[idx].start_lcn + self.runs[idx].len_clusters;
            if cur_end >= self.runs[idx + 1].start_lcn {
                let next_end = self.runs[idx + 1].start_lcn + self.runs[idx + 1].len_clusters;
                self.runs[idx].len_clusters = cur_end.max(next_end) - self.runs[idx].start_lcn;
                self.runs.remove(idx + 1);
            } else {
                break;
            }
        }
    }
    /// Returns a freed range back to the map after subtracting reserved intervals
    /// (such as boot guard and `$MFT` zone) so reserved LCNs are never re-exposed.
    pub fn mark_freed_filtered(
        &mut self,
        start_lcn: u64,
        len_clusters: u64,
        reserved_ranges: &[(u64, u64)],
    ) {
        if len_clusters == 0 {
            return;
        }
        let mut sorted_res: Vec<(u64, u64)> = reserved_ranges
            .iter()
            .copied()
            .filter(|&(s, e)| e > s)
            .collect();
        sorted_res.sort_unstable_by_key(|&(s, _)| s);
        let mut pieces = Vec::new();
        subtract_reserved(
            start_lcn,
            start_lcn.saturating_add(len_clusters),
            &sorted_res,
            &mut pieces,
        );
        for p in pieces {
            self.mark_freed(p.start_lcn, p.len_clusters);
        }
    }
}

/// Computes physical LBA-distance Seek-Penalty priority for a file.
/// Returns `None` if moving it is not worthwhile.
pub fn score_candidate(
    profile: &FileFragmentProfile,
    layout: &ZoneLayout,
    cfg: &DefragConfig,
) -> Option<CandidateScore> {
    if profile.is_compressed_or_sparse {
        return None;
    }
    let bpc = profile.bytes_per_cluster.max(512) as u64;
    let phys_extents: Vec<&ExtentRun> = profile.extents.iter().filter(|e| e.lcn.is_some()).collect();
    if phys_extents.is_empty() {
        return None;
    }

    let min_frag_clusters =
        ((cfg.min_fragment_size_mb as u64) * 1024 * 1024 / bpc).max(1);
    let total_cl = layout.total_clusters.max(1) as f64;

    let mut weighted_seek_cost = 0.0f64;
    let mut effective_extra_seeks = 0u64;
    for pair in phys_extents.windows(2) {
        let a = pair[0];
        let b = pair[1];
        let a_end = a.lcn.unwrap().saturating_add(a.len_clusters);
        let b_start = b.lcn.unwrap();
        let small_side = a.len_clusters < min_frag_clusters || b.len_clusters < min_frag_clusters;
        let is_backward = b_start < a_end;
        let medium_backward = is_backward
            && a.len_clusters < min_frag_clusters.saturating_mul(2)
            && b.len_clusters < min_frag_clusters.saturating_mul(2);

        if small_side || medium_backward {
            let cost = if !is_backward {
                let gap = b_start - a_end;
                if gap == 0 {
                    0.0
                } else if gap.saturating_mul(bpc) <= 262_144 {
                    // Small forward gap (<= 256 KB) is usually absorbed by HDD track buffer.
                    0.15
                } else {
                    0.5 + ((gap as f64) / total_cl).sqrt().min(1.0)
                }
            } else {
                let dist = a_end - b_start;
                let base = 1.0 + 0.75 * ((dist as f64) / total_cl).sqrt().min(1.0);
                if small_side {
                    base
                } else {
                    base * 0.5
                }
            };
            weighted_seek_cost += cost;
            if cost >= 0.35 {
                effective_extra_seeks += 1;
            }
        }
    }

    let alloc_clusters: u64 = phys_extents.iter().map(|e| e.len_clusters).sum();
    let move_bytes = alloc_clusters.saturating_mul(bpc);
    let target_zone = profile
        .heat
        .target_zone_for_size(cfg.enable_zbr_zoning, move_bytes);
    let zone_mismatch = if cfg.enable_zbr_zoning {
        let current_zone = layout.zone_of_lcn(phys_extents[0].lcn.unwrap_or(0));
        match profile.heat {
            FileHeatClass::LaunchBurst | FileHeatClass::HotSystemOrGame => {
                current_zone == DiskZone::InnerCold
            }
            FileHeatClass::ColdSpacehog => current_zone == DiskZone::OuterHot,
            _ => false,
        }
    } else {
        false
    };

    let enough_fragments = phys_extents.len() >= cfg.min_extents_to_defrag as usize
        && effective_extra_seeks > 0;
    if !enough_fragments && !zone_mismatch {
        return None;
    }

    let move_mb = (move_bytes as f64) / (1024.0 * 1024.0);
    let miss_boost = (1.0 + (profile.hdd_misses as f64).ln_1p() * 0.5).min(3.0);
    let seek_signal = weighted_seek_cost + if zone_mismatch { 4.0 } else { 0.0 };
    let priority =
        (seek_signal * profile.heat.heat_weight() * miss_boost) / move_mb.max(1.0).powf(0.65);

    Some(CandidateScore {
        file_id: profile.file_id,
        priority,
        effective_extra_seeks,
        zone_mismatch,
        move_bytes,
        target_zone,
    })
}

/// Detailed plan output including source extents that can be returned to `FreeSpaceMap`
/// after all chunks complete successfully.
#[derive(Debug, Clone, Default)]
pub struct PlannedFileMove {
    pub chunks: Vec<MoveChunk>,
    /// Original `(lcn, len_clusters)` extents freed once the move succeeds.
    pub moved_source_extents: Vec<(u64, u64)>,
    pub est_fragments_reduced: u64,
}

/// Splits a contiguous `(start_vcn -> target_lcn, len_clusters)` mapping into aligned micro-chunks.
fn emit_micro_chunks(
    file_id: u64,
    start_vcn: u64,
    target_lcn: u64,
    len_clusters: u64,
    max_chunk_clusters: u64,
    out: &mut Vec<MoveChunk>,
) {
    let chunk_cap = max_chunk_clusters.max(1).min(u32::MAX as u64);
    let mut done = 0u64;
    while done < len_clusters {
        let take = (len_clusters - done).min(chunk_cap);
        out.push(MoveChunk {
            file_id,
            start_vcn: start_vcn + done,
            target_lcn: target_lcn + done,
            cluster_count: take as u32,
        });
        done += take;
    }
}

/// Plans micro-chunked `FSCTL_MOVE_FILE` moves for a single file, including:
/// - Tail / shattered-subrange fast path (moves only fragmented sub-runs when a large
///   majority of the file is already contiguous and in the right ZBR zone).
/// - Whole-file contiguous placement.
/// - Partial-segment consolidation when free space is split.
pub fn plan_file_defrag_detailed(
    profile: &FileFragmentProfile,
    free_map: &mut FreeSpaceMap,
    layout: &ZoneLayout,
    cfg: &DefragConfig,
    chunk_size_mb: u32,
) -> PlannedFileMove {
    if profile.is_compressed_or_sparse {
        return PlannedFileMove::default();
    }
    let has_sparse_hole = profile.extents.iter().any(|e| e.lcn.is_none());
    let phys_extents: Vec<&ExtentRun> = profile.extents.iter().filter(|e| e.lcn.is_some()).collect();
    if phys_extents.is_empty() {
        return PlannedFileMove::default();
    }

    let bpc = profile.bytes_per_cluster.max(512) as u64;
    let align = safe_alignment_clusters(profile.bytes_per_cluster);
    let max_chunk_clusters =
        ((chunk_size_mb.clamp(1, 8) as u64) * 1024 * 1024 / bpc).max(align);
    let min_frag_clusters =
        ((cfg.min_fragment_size_mb as u64) * 1024 * 1024 / bpc).max(1);
    let total_alloc: u64 = phys_extents.iter().map(|e| e.len_clusters).sum();
    let total_bytes = total_alloc.saturating_mul(bpc);
    let zone = profile
        .heat
        .target_zone_for_size(cfg.enable_zbr_zoning, total_bytes);

    let zone_mismatch = if cfg.enable_zbr_zoning {
        let current_zone = layout.zone_of_lcn(phys_extents[0].lcn.unwrap_or(0));
        match profile.heat {
            FileHeatClass::LaunchBurst | FileHeatClass::HotSystemOrGame => {
                current_zone == DiskZone::InnerCold
            }
            FileHeatClass::ColdSpacehog => current_zone == DiskZone::OuterHot,
            _ => false,
        }
    } else {
        false
    };

    // Shattered-subrange (tail) fast-path: avoid rewriting multi-GB contiguous prefixes.
    if !zone_mismatch && !has_sparse_hole {
        let mut runs: Vec<&[&ExtentRun]> = Vec::new();
        let mut i = 0usize;
        while i < phys_extents.len() {
            if phys_extents[i].len_clusters < min_frag_clusters {
                let start = i;
                while i < phys_extents.len() && phys_extents[i].len_clusters < min_frag_clusters {
                    i += 1;
                }
                if i - start >= 2 {
                    runs.push(&phys_extents[start..i]);
                }
            } else {
                i += 1;
            }
        }
        let shattered_clusters: u64 = runs
            .iter()
            .flat_map(|r| r.iter())
            .map(|e| e.len_clusters)
            .sum();
        let shattered_extents: usize = runs.iter().map(|r| r.len()).sum();
        let num_runs = runs.len();
        if num_runs > 0
            && shattered_clusters > 0
            && shattered_clusters.saturating_mul(100) < total_alloc.saturating_mul(60)
            && shattered_extents.saturating_sub(num_runs) >= 2
        {
            let mut chunks = Vec::new();
            let mut moved_source_extents = Vec::new();
            let mut est_fragments_reduced = 0u64;
            for run in runs {
                let run_clusters: u64 = run.iter().map(|e| e.len_clusters).sum();
                let Some(target_start) =
                    free_map.allocate_in_zone(zone, layout, run_clusters, align)
                else {
                    continue;
                };
                let mut cursor_lcn = target_start;
                for ext in run {
                    emit_micro_chunks(
                        profile.file_id,
                        ext.vcn,
                        cursor_lcn,
                        ext.len_clusters,
                        max_chunk_clusters,
                        &mut chunks,
                    );
                    if let Some(src_lcn) = ext.lcn {
                        moved_source_extents.push((src_lcn, ext.len_clusters));
                    }
                    cursor_lcn += ext.len_clusters;
                }
                est_fragments_reduced += run.len().saturating_sub(1) as u64;
            }
            if !chunks.is_empty() {
                return PlannedFileMove {
                    chunks,
                    moved_source_extents,
                    est_fragments_reduced,
                };
            }
        }
    }

    let mut chunks = Vec::new();

    if !has_sparse_hole {
        if let Some(target_start) = free_map.allocate_in_zone(zone, layout, total_alloc, align) {
            let mut cursor_lcn = target_start;
            let mut moved_source_extents = Vec::with_capacity(phys_extents.len());
            for ext in &phys_extents {
                emit_micro_chunks(
                    profile.file_id,
                    ext.vcn,
                    cursor_lcn,
                    ext.len_clusters,
                    max_chunk_clusters,
                    &mut chunks,
                );
                if let Some(src_lcn) = ext.lcn {
                    moved_source_extents.push((src_lcn, ext.len_clusters));
                }
                cursor_lcn += ext.len_clusters;
            }
            return PlannedFileMove {
                chunks,
                moved_source_extents,
                est_fragments_reduced: phys_extents.len().saturating_sub(1) as u64,
            };
        }
    }

    // Partial segment consolidation (ideal for huge shattered torrents when free space is split)
    let min_seg_clusters = (((cfg.min_fragment_size_mb as u64) * 1024 * 1024) / (2 * bpc))
        .max(align * 4);
    let segments = free_map.allocate_partial_segments(
        zone,
        layout,
        total_alloc,
        min_seg_clusters,
        align,
    );
    if segments.is_empty() || segments.len() >= phys_extents.len() {
        for (lcn, len) in segments {
            free_map.mark_freed(lcn, len);
        }
        return PlannedFileMove::default();
    }

    let mut seg_idx = 0usize;
    let mut seg_off = 0u64;
    let mut moved_source_extents = Vec::new();
    for ext in &phys_extents {
        let mut ext_off = 0u64;
        while ext_off < ext.len_clusters && seg_idx < segments.len() {
            let (seg_lcn, seg_len) = segments[seg_idx];
            let seg_rem = seg_len - seg_off;
            let take = (ext.len_clusters - ext_off).min(seg_rem);
            emit_micro_chunks(
                profile.file_id,
                ext.vcn + ext_off,
                seg_lcn + seg_off,
                take,
                max_chunk_clusters,
                &mut chunks,
            );
            ext_off += take;
            seg_off += take;
            if seg_off >= seg_len {
                seg_idx += 1;
                seg_off = 0;
            }
        }
        // Only mark source extent as freed when the entire extent was relocated.
        if ext_off == ext.len_clusters {
            if let Some(src_lcn) = ext.lcn {
                moved_source_extents.push((src_lcn, ext.len_clusters));
            }
        }
    }

    PlannedFileMove {
        chunks,
        moved_source_extents,
        est_fragments_reduced: phys_extents.len().saturating_sub(segments.len()) as u64,
    }
}

/// Plans micro-chunked `FSCTL_MOVE_FILE` moves for a single file.
/// Falls back to partial-segment consolidation when no single contiguous hole exists
/// (provided it strictly reduces extent count).
pub fn plan_file_defrag(
    profile: &FileFragmentProfile,
    free_map: &mut FreeSpaceMap,
    layout: &ZoneLayout,
    cfg: &DefragConfig,
) -> Vec<MoveChunk> {
    plan_file_defrag_detailed(profile, free_map, layout, cfg, cfg.chunk_size_mb).chunks
}

/// Packs an ordered sequence of cold-start `LaunchReplay` files back-to-back near the start
/// of `OuterHot`, skipping oversized individual files (`> 32 MB`) and compressed/sparse files.
pub fn plan_colocation_pack_detailed(
    ordered_profiles: &[FileFragmentProfile],
    free_map: &mut FreeSpaceMap,
    layout: &ZoneLayout,
    cfg: &DefragConfig,
    chunk_size_mb: u32,
) -> PlannedFileMove {
    if !cfg.enable_colocation || ordered_profiles.len() < 2 {
        return PlannedFileMove::default();
    }

    let mut packable: Vec<&FileFragmentProfile> = Vec::new();
    let mut total_bytes = 0u64;
    let mut total_clusters = 0u64;
    let mut bpc = 4096u64;
    for p in ordered_profiles {
        if p.is_compressed_or_sparse || p.extents.iter().any(|e| e.lcn.is_none()) {
            continue;
        }
        let alloc = p.allocated_clusters();
        if alloc == 0 {
            continue;
        }
        let pbpc = p.bytes_per_cluster.max(512) as u64;
        let fbytes = alloc.saturating_mul(pbpc);
        if fbytes > MAX_COLOCATION_SINGLE_FILE_BYTES {
            continue;
        }
        if total_bytes.saturating_add(fbytes) > MAX_COLOCATION_GROUP_BYTES {
            break;
        }
        bpc = pbpc;
        packable.push(p);
        total_bytes += fbytes;
        total_clusters += alloc;
    }

    if packable.len() < 2 {
        return PlannedFileMove::default();
    }

    // Check whether the group is already tightly packed in OuterHot (regardless of file order).
    let mut min_start = u64::MAX;
    let mut max_end = 0u64;
    let all_single_outer = packable.iter().all(|p| {
        if p.physical_extent_count() != 1 {
            return false;
        }
        let Some(ext) = p.extents.iter().find(|e| e.lcn.is_some()) else {
            return false;
        };
        let lcn = ext.lcn.unwrap();
        if layout.zone_of_lcn(lcn) != DiskZone::OuterHot {
            return false;
        }
        min_start = min_start.min(lcn);
        max_end = max_end.max(lcn.saturating_add(ext.len_clusters));
        true
    });
    if all_single_outer
        && max_end > min_start
        && (max_end - min_start) <= total_clusters.saturating_mul(2).saturating_add(512)
    {
        return PlannedFileMove::default();
    }

    let align = safe_alignment_clusters(bpc as u32);
    let max_chunk_clusters =
        ((chunk_size_mb.clamp(1, 8) as u64) * 1024 * 1024 / bpc).max(align);
    let Some(base_lcn) = free_map.allocate_in_zone(DiskZone::OuterHot, layout, total_clusters, align)
    else {
        return PlannedFileMove::default();
    };

    let mut chunks = Vec::new();
    let mut moved_source_extents = Vec::new();
    let mut est_fragments_reduced = 0u64;
    let mut cursor = base_lcn;
    for p in packable {
        let p_exts = p.physical_extent_count();
        if p_exts > 1 {
            est_fragments_reduced += (p_exts - 1) as u64;
        }
        for ext in &p.extents {
            emit_micro_chunks(
                p.file_id,
                ext.vcn,
                cursor,
                ext.len_clusters,
                max_chunk_clusters,
                &mut chunks,
            );
            if let Some(src_lcn) = ext.lcn {
                moved_source_extents.push((src_lcn, ext.len_clusters));
            }
            cursor += ext.len_clusters;
        }
    }
    PlannedFileMove {
        chunks,
        moved_source_extents,
        est_fragments_reduced,
    }
}

/// Packs an ordered sequence of cold-start `LaunchReplay` files back-to-back in `OuterHot`.
/// Skips files that are compressed/sparse or exceed the per-file / per-group caps.
pub fn plan_colocation_pack(
    ordered_profiles: &[FileFragmentProfile],
    free_map: &mut FreeSpaceMap,
    layout: &ZoneLayout,
    cfg: &DefragConfig,
) -> Vec<MoveChunk> {
    plan_colocation_pack_detailed(ordered_profiles, free_map, layout, cfg, cfg.chunk_size_mb).chunks
}

/// EWMA-driven micro-chunk size controller:
/// shrinks chunks to 1 MB under high latency or frequent yields, and expands up to 2x
/// (capped at 8 MB) only during deep sustained idle with fast chunk latencies.
#[derive(Debug, Clone)]
pub struct AdaptiveChunkController {
    base_mb: u32,
    ewma_ms: f64,
    recent_yields: u32,
}

impl AdaptiveChunkController {
    pub fn new(base_mb: u32) -> Self {
        Self {
            base_mb: base_mb.clamp(1, 8),
            ewma_ms: 30.0,
            recent_yields: 0,
        }
    }

    pub fn set_base_mb(&mut self, base_mb: u32) {
        self.base_mb = base_mb.clamp(1, 8);
    }

    pub fn record_chunk_latency(&mut self, elapsed_ms: f64) {
        let clamped = elapsed_ms.clamp(1.0, 2_000.0);
        self.ewma_ms = 0.7 * self.ewma_ms + 0.3 * clamped;
        self.recent_yields = self.recent_yields.saturating_sub(1);
    }

    pub fn record_yield(&mut self) {
        self.recent_yields = self.recent_yields.saturating_add(2).min(6);
    }

    pub fn ewma_ms(&self) -> f64 {
        self.ewma_ms
    }

    pub fn effective_chunk_mb(&self, quiet_elapsed_secs: u64) -> u32 {
        if self.ewma_ms > 55.0 || self.recent_yields >= 2 {
            1
        } else if self.ewma_ms < 22.0 && self.recent_yields == 0 && quiet_elapsed_secs >= 300 {
            self.base_mb.saturating_mul(2).clamp(1, 8)
        } else {
            self.base_mb.clamp(1, 8)
        }
    }
}

/// Decision returned by `VssPauseStateMachine::on_defrag_wants_work`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VssDecision {
    AllowWork { should_pause_vss: bool },
    WaitForGrace { remaining_ms: u64, should_resume_vss: bool },
}

/// Snapshot of the VSS pause state machine for IPC / GUI display.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct VssPauseStatus {
    pub paused: bool,
    pub paused_ms: u64,
    pub grace_remaining_ms: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VssState {
    Normal,
    Paused { paused_since_ms: u64 },
    GraceWindow { grace_until_ms: u64 },
}

/// Enforces the owner's VSS policy:
/// pause VSS while defragmentation runs, NEVER longer than 24 hours continuously,
/// then resume VSS for a mandatory grace window before defrag may pause it again.
#[derive(Debug, Clone)]
pub struct VssPauseStateMachine {
    state: VssState,
}

impl Default for VssPauseStateMachine {
    fn default() -> Self {
        Self::new()
    }
}

impl VssPauseStateMachine {
    pub fn new() -> Self {
        Self {
            state: VssState::Normal,
        }
    }

    pub fn is_paused(&self) -> bool {
        matches!(self.state, VssState::Paused { .. })
    }

    pub fn on_defrag_wants_work(
        &mut self,
        now_ms: u64,
        max_pause_ms: u64,
        grace_ms: u64,
    ) -> VssDecision {
        let cap_ms = max_pause_ms.clamp(1_000, HARD_MAX_VSS_PAUSE_MS);
        let grace = grace_ms.max(1_000);

        match self.state {
            VssState::Normal => {
                self.state = VssState::Paused {
                    paused_since_ms: now_ms,
                };
                VssDecision::AllowWork {
                    should_pause_vss: true,
                }
            }
            VssState::Paused { paused_since_ms } => {
                let elapsed = now_ms.saturating_sub(paused_since_ms);
                if elapsed >= cap_ms {
                    self.state = VssState::GraceWindow {
                        grace_until_ms: now_ms.saturating_add(grace),
                    };
                    VssDecision::WaitForGrace {
                        remaining_ms: grace,
                        should_resume_vss: true,
                    }
                } else {
                    VssDecision::AllowWork {
                        should_pause_vss: false,
                    }
                }
            }
            VssState::GraceWindow { grace_until_ms } => {
                if now_ms < grace_until_ms {
                    VssDecision::WaitForGrace {
                        remaining_ms: grace_until_ms - now_ms,
                        should_resume_vss: false,
                    }
                } else {
                    self.state = VssState::Paused {
                        paused_since_ms: now_ms,
                    };
                    VssDecision::AllowWork {
                        should_pause_vss: true,
                    }
                }
            }
        }
    }

    /// Transitions back to `Normal` when defrag finishes or becomes idle.
    /// Returns `true` if VSS should be resumed right now.
    pub fn on_defrag_idle(&mut self) -> bool {
        match self.state {
            VssState::Paused { .. } => {
                self.state = VssState::Normal;
                true
            }
            VssState::GraceWindow { .. } | VssState::Normal => false,
        }
    }

    pub fn status(&self, now_ms: u64) -> VssPauseStatus {
        match self.state {
            VssState::Normal => VssPauseStatus::default(),
            VssState::Paused { paused_since_ms } => VssPauseStatus {
                paused: true,
                paused_ms: now_ms.saturating_sub(paused_since_ms),
                grace_remaining_ms: 0,
            },
            VssState::GraceWindow { grace_until_ms } => VssPauseStatus {
                paused: false,
                paused_ms: 0,
                grace_remaining_ms: grace_until_ms.saturating_sub(now_ms),
            },
        }
    }
}

/// Checks whether `hour` (0..=23) falls inside an optional `[start, end)` quiet window,
/// properly handling midnight wrap (e.g. `start=23, end=7`).
pub fn is_in_quiet_hours(hour: u8, start: Option<u8>, end: Option<u8>) -> bool {
    let (Some(s), Some(e)) = (start, end) else {
        return false;
    };
    if s >= 24 || e >= 24 || s == e {
        return false;
    }
    if s < e {
        hour >= s && hour < e
    } else {
        hour >= s || hour < e
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_cfg() -> DefragConfig {
        DefragConfig {
            enabled: true,
            chunk_size_mb: 2,
            min_fragment_size_mb: 32,
            min_extents_to_defrag: 4,
            enable_colocation: true,
            enable_zbr_zoning: true,
            ..DefragConfig::default()
        }
    }

    #[test]
    fn bitmap_skips_allocated_and_mft_reserved_ranges() {
        // 32 clusters: bits 0..8 free, 8..16 allocated, 16..32 free
        let bitmap = [0x00u8, 0xFF, 0x00, 0x00];
        let reserved = [(100, 104), (120, 124)];
        let map = FreeSpaceMap::from_bitmap(100, 32, &bitmap, &reserved);
        // Should yield: [104..108), [116..120), [124..132)
        assert_eq!(map.runs.len(), 3);
        assert_eq!(map.runs[0], FreeRun { start_lcn: 104, len_clusters: 4 });
        assert_eq!(map.runs[1], FreeRun { start_lcn: 116, len_clusters: 4 });
        assert_eq!(map.runs[2], FreeRun { start_lcn: 124, len_clusters: 8 });
    }

    #[test]
    fn zone_allocation_respects_outer_hot_and_alignment() {
        let layout = ZoneLayout::new(10_000, 500, 1_000);
        let mut map = FreeSpaceMap::from_runs(vec![
            FreeRun { start_lcn: 1_005, len_clusters: 200 }, // OuterHot (misaligned start)
            FreeRun { start_lcn: 4_000, len_clusters: 500 }, // MiddleActive
            FreeRun { start_lcn: 8_000, len_clusters: 500 }, // InnerCold
        ]);
        let align = safe_alignment_clusters(4096);
        assert_eq!(align, 16);

        let hot_lcn = map.allocate_in_zone(DiskZone::OuterHot, &layout, 64, align).unwrap();
        assert_eq!(hot_lcn, 1_008); // aligned up to 16
        assert_eq!(layout.zone_of_lcn(hot_lcn), DiskZone::OuterHot);

        let cold_lcn = map.allocate_in_zone(DiskZone::InnerCold, &layout, 128, align).unwrap();
        assert_eq!(cold_lcn, 8_000);
        assert_eq!(layout.zone_of_lcn(cold_lcn), DiskZone::InnerCold);
    }

    #[test]
    fn score_skips_large_contiguous_runs_and_prioritizes_shattered_files() {
        let layout = ZoneLayout::new(1_000_000, 10_000, 20_000);
        let cfg = test_cfg();

        // 4 extents each 64 MB (16384 * 4KB clusters) -> zero seek penalty
        let large_ok = FileFragmentProfile {
            file_id: 1,
            volume_id: 1,
            bytes_per_cluster: 4096,
            total_clusters: 16_384 * 4,
            extents: vec![
                ExtentRun { vcn: 0, lcn: Some(300_000), len_clusters: 16_384 },
                ExtentRun { vcn: 16_384, lcn: Some(350_000), len_clusters: 16_384 },
                ExtentRun { vcn: 32_768, lcn: Some(400_000), len_clusters: 16_384 },
                ExtentRun { vcn: 49_152, lcn: Some(450_000), len_clusters: 16_384 },
            ],
            heat: FileHeatClass::Normal,
            is_compressed_or_sparse: false,
            hdd_misses: 0,
        };
        assert!(score_candidate(&large_ok, &layout, &cfg).is_none());

        // Shattered torrent: 100 extents of 256 clusters (1 MB each)
        let shattered = FileFragmentProfile {
            file_id: 2,
            volume_id: 1,
            bytes_per_cluster: 4096,
            total_clusters: 25_600,
            extents: (0..100u64)
                .map(|i| ExtentRun {
                    vcn: i * 256,
                    lcn: Some(800_000 + i * 512),
                    len_clusters: 256,
                })
                .collect(),
            heat: FileHeatClass::ColdSpacehog,
            is_compressed_or_sparse: false,
            hdd_misses: 0,
        };
        let sc = score_candidate(&shattered, &layout, &cfg).unwrap();
        assert_eq!(sc.effective_extra_seeks, 99);
        assert_eq!(sc.target_zone, DiskZone::InnerCold);
        assert!(sc.priority > 1.0);
    }

    #[test]
    fn micro_chunk_planner_and_partial_segments() {
        let layout = ZoneLayout::new(1_000_000, 10_000, 20_000);
        let cfg = test_cfg(); // chunk_size_mb = 2 -> 512 clusters @ 4KB
        let mut map = FreeSpaceMap::from_runs(vec![FreeRun {
            start_lcn: 300_000,
            len_clusters: 2_000,
        }]);
        let profile = FileFragmentProfile {
            file_id: 42,
            volume_id: 1,
            bytes_per_cluster: 4096,
            total_clusters: 1_200,
            extents: vec![
                ExtentRun { vcn: 0, lcn: Some(500_000), len_clusters: 600 },
                ExtentRun { vcn: 600, lcn: Some(600_000), len_clusters: 600 },
            ],
            heat: FileHeatClass::Normal,
            is_compressed_or_sparse: false,
            hdd_misses: 0,
        };
        let chunks = plan_file_defrag(&profile, &mut map, &layout, &cfg);
        assert!(!chunks.is_empty());
        assert!(chunks.iter().all(|c| c.cluster_count <= 512));
        let total_moved: u64 = chunks.iter().map(|c| c.cluster_count as u64).sum();
        assert_eq!(total_moved, 1_200);
        // Contiguous destination LCNs starting at 300_000
        let mut expected_lcn = 300_000u64;
        for c in &chunks {
            assert_eq!(c.target_lcn, expected_lcn);
            expected_lcn += c.cluster_count as u64;
        }
    }

    #[test]
    fn partial_segment_fallback_reduces_extents_without_single_big_hole() {
        let layout = ZoneLayout::new(1_000_000, 10_000, 20_000);
        let cfg = test_cfg(); // min_seg = 16 MB = 4096 clusters @ 4KB
        let mut map = FreeSpaceMap::from_runs(vec![
            FreeRun { start_lcn: 800_000, len_clusters: 5_000 },
            FreeRun { start_lcn: 810_000, len_clusters: 5_000 },
        ]);
        let extents: Vec<ExtentRun> = (0..100u64)
            .map(|i| ExtentRun {
                vcn: i * 100,
                lcn: Some(750_000 + i * 200),
                len_clusters: 100,
            })
            .collect();
        let profile = FileFragmentProfile {
            file_id: 99,
            volume_id: 1,
            bytes_per_cluster: 4096,
            total_clusters: 10_000,
            extents,
            heat: FileHeatClass::ColdSpacehog,
            is_compressed_or_sparse: false,
            hdd_misses: 0,
        };
        let chunks = plan_file_defrag(&profile, &mut map, &layout, &cfg);
        assert!(!chunks.is_empty());
        // Each 5000-cluster run aligns down to 4992 (multiple of 16) -> 9984 moved into 2 runs
        let moved: u64 = chunks.iter().map(|c| c.cluster_count as u64).sum();
        assert_eq!(moved, 9_984);
    }

    #[test]
    fn colocation_packs_ordered_files_back_to_back_in_outer_hot() {
        let layout = ZoneLayout::new(100_000, 1_000, 2_000);
        let cfg = test_cfg();
        let mut map = FreeSpaceMap::from_runs(vec![FreeRun {
            start_lcn: 5_000,
            len_clusters: 2_000,
        }]);
        let files = vec![
            FileFragmentProfile {
                file_id: 10,
                volume_id: 1,
                bytes_per_cluster: 4096,
                total_clusters: 100,
                extents: vec![ExtentRun { vcn: 0, lcn: Some(80_000), len_clusters: 100 }],
                heat: FileHeatClass::LaunchBurst,
                is_compressed_or_sparse: false,
                hdd_misses: 0,
            },
            FileFragmentProfile {
                file_id: 20,
                volume_id: 1,
                bytes_per_cluster: 4096,
                total_clusters: 150,
                extents: vec![ExtentRun { vcn: 0, lcn: Some(90_000), len_clusters: 150 }],
                heat: FileHeatClass::LaunchBurst,
                is_compressed_or_sparse: false,
                hdd_misses: 0,
            },
        ];
        let chunks = plan_colocation_pack(&files, &mut map, &layout, &cfg);
        assert_eq!(chunks.len(), 2);
        assert_eq!(chunks[0].file_id, 10);
        assert_eq!(chunks[0].target_lcn, 5_008); // aligned up from 5000 to 16-cluster boundary
        assert_eq!(chunks[1].file_id, 20);
        assert_eq!(chunks[1].target_lcn, 5_108);
    }

    #[test]
    fn vss_state_machine_enforces_24h_cap_and_grace_window() {
        let mut sm = VssPauseStateMachine::new();
        let grace = 30 * 60 * 1_000;
        // Even if caller passes >24h, state machine hard-clamps to 24h
        let over_cap = HARD_MAX_VSS_PAUSE_MS * 2;

        assert_eq!(
            sm.on_defrag_wants_work(0, over_cap, grace),
            VssDecision::AllowWork { should_pause_vss: true }
        );
        assert!(sm.is_paused());

        // Still inside 24h window
        assert_eq!(
            sm.on_defrag_wants_work(HARD_MAX_VSS_PAUSE_MS - 1, over_cap, grace),
            VssDecision::AllowWork { should_pause_vss: false }
        );

        // Hits 24h cap -> enters grace window and resumes VSS
        assert_eq!(
            sm.on_defrag_wants_work(HARD_MAX_VSS_PAUSE_MS, over_cap, grace),
            VssDecision::WaitForGrace {
                remaining_ms: grace,
                should_resume_vss: true,
            }
        );
        assert!(!sm.is_paused());

        // Inside grace window -> stays paused
        assert_eq!(
            sm.on_defrag_wants_work(HARD_MAX_VSS_PAUSE_MS + 10_000, over_cap, grace),
            VssDecision::WaitForGrace {
                remaining_ms: grace - 10_000,
                should_resume_vss: false,
            }
        );

        // After grace window expires -> can pause VSS again
        assert_eq!(
            sm.on_defrag_wants_work(HARD_MAX_VSS_PAUSE_MS + grace, over_cap, grace),
            VssDecision::AllowWork { should_pause_vss: true }
        );
        assert!(sm.on_defrag_idle());
        assert!(!sm.is_paused());
    }

    #[test]
    fn quiet_hours_handles_midnight_wrap() {
        assert!(is_in_quiet_hours(23, Some(23), Some(7)));
        assert!(is_in_quiet_hours(3, Some(23), Some(7)));
        assert!(!is_in_quiet_hours(7, Some(23), Some(7)));
        assert!(!is_in_quiet_hours(14, Some(23), Some(7)));
        assert!(is_in_quiet_hours(10, Some(9), Some(17)));
        assert!(!is_in_quiet_hours(18, Some(9), Some(17)));
        assert!(!is_in_quiet_hours(10, None, Some(17)));
    }

    #[test]
    fn multi_window_bitmap_handles_4tb_and_cross_boundary_runs() {
        // Simulate a 4 TB volume (~1 billion 4 KB clusters) with a run crossing chunk boundary
        // and an overlapping NTFS 8-cluster round-down chunk start.
        let reserved = [(1_000_000_000, 1_000_000_004)];
        let mut acc = BitmapRunAccumulator::new(&reserved, 4);
        // Chunk 1: LCN 999_999_984, 16 bits all free
        acc.push_chunk(999_999_984, 16, &[0x00, 0x00]);
        // Chunk 2 overlaps by 8 bits: starts at 999_999_992, 24 bits:
        //   999_999_992..1_000_000_000 free (overlap)
        //   1_000_000_000..1_000_000_008 free (0..4 reserved!)
        //   1_000_000_008..1_000_000_016 free
        acc.push_chunk(999_999_992, 24, &[0x00, 0x00, 0x00]);
        let map = acc.finish();
        assert_eq!(map.runs.len(), 2);
        assert_eq!(
            map.runs[0],
            FreeRun {
                start_lcn: 999_999_984,
                len_clusters: 16
            }
        );
        assert_eq!(
            map.runs[1],
            FreeRun {
                start_lcn: 1_000_000_004,
                len_clusters: 12
            }
        );
    }

    #[test]
    fn classify_file_heat_keeps_hot_large_games_out_of_inner_cold() {
        // Large game archive with active misses -> HotSystemOrGame
        let game = FileHeatTelemetry {
            file_size_bytes: 512 * 1024 * 1024,
            hdd_misses: 40,
            read_hits: 20,
            seq_reads: 30,
            rand_reads: 30,
            io_class_code: IO_CLASS_GAME_AND_SHADER,
            is_in_launch_burst: false,
        };
        assert_eq!(classify_file_heat(&game), FileHeatClass::HotSystemOrGame);
        assert_eq!(
            classify_file_heat(&game).target_zone_for_size(true, game.file_size_bytes),
            DiskZone::OuterHot
        );
        // Very large (4 GB) hot game archive -> MiddleActive (never InnerCold)
        assert_eq!(
            FileHeatClass::HotSystemOrGame.target_zone_for_size(true, 4 * 1024 * 1024 * 1024),
            DiskZone::MiddleActive
        );
        // Large cold sequential file with negligible hits/misses -> ColdSpacehog
        let cold = FileHeatTelemetry {
            file_size_bytes: 500 * 1024 * 1024,
            hdd_misses: 2,
            read_hits: 0,
            seq_reads: 2,
            rand_reads: 0,
            io_class_code: IO_CLASS_NORMAL,
            is_in_launch_burst: false,
        };
        assert_eq!(classify_file_heat(&cold), FileHeatClass::ColdSpacehog);
    }

    #[test]
    fn lba_distance_seek_model_penalizes_backward_and_ignores_tiny_forward_gap() {
        let layout = ZoneLayout::new(10_000_000, 10_000, 20_000);
        let cfg = test_cfg();

        // 4 extents separated by tiny 32 KB forward gaps (8 clusters @ 4 KB) -> absorbed by track buffer
        let tiny_fwd = FileFragmentProfile {
            file_id: 1,
            volume_id: 1,
            bytes_per_cluster: 4096,
            total_clusters: 1_024,
            extents: (0..4u64)
                .map(|i| ExtentRun {
                    vcn: i * 256,
                    lcn: Some(3_000_000 + i * (256 + 8)),
                    len_clusters: 256,
                })
                .collect(),
            heat: FileHeatClass::Normal,
            is_compressed_or_sparse: false,
            hdd_misses: 0,
        };
        assert!(score_candidate(&tiny_fwd, &layout, &cfg).is_none());

        // Same file size with huge backward seeks -> high priority
        let huge_back = FileFragmentProfile {
            file_id: 2,
            volume_id: 1,
            bytes_per_cluster: 4096,
            total_clusters: 1_024,
            extents: (0..4u64)
                .map(|i| ExtentRun {
                    vcn: i * 256,
                    lcn: Some(5_000_000 - i * 800_000),
                    len_clusters: 256,
                })
                .collect(),
            heat: FileHeatClass::Normal,
            is_compressed_or_sparse: false,
            hdd_misses: 50,
        };
        let sc = score_candidate(&huge_back, &layout, &cfg).unwrap();
        assert_eq!(sc.effective_extra_seeks, 3);
        assert!(sc.priority > 4.0);

        // Equivalent forward hops with smaller gap must score strictly lower than backward seeks.
        let small_fwd_jump = FileFragmentProfile {
            file_id: 3,
            volume_id: 1,
            bytes_per_cluster: 4096,
            total_clusters: 1_024,
            extents: (0..4u64)
                .map(|i| ExtentRun {
                    vcn: i * 256,
                    lcn: Some(3_000_000 + i * (256 + 10_000)),
                    len_clusters: 256,
                })
                .collect(),
            heat: FileHeatClass::Normal,
            is_compressed_or_sparse: false,
            hdd_misses: 50,
        };
        let sc_fwd = score_candidate(&small_fwd_jump, &layout, &cfg).unwrap();
        assert!(sc.priority > sc_fwd.priority);
    }

    #[test]
    fn tail_defrag_moves_only_shattered_subrange_leaving_huge_extent_intact() {
        let layout = ZoneLayout::new(1_000_000, 10_000, 20_000);
        let cfg = test_cfg(); // min_frag = 32 MB = 8192 clusters @ 4 KB
        let mut map = FreeSpaceMap::from_runs(vec![FreeRun {
            start_lcn: 400_000,
            len_clusters: 10_000,
        }]);
        // 1 huge contiguous prefix (64 MB = 16384 clusters) + 10 tiny tail extents (100 clusters each)
        let mut extents = vec![ExtentRun {
            vcn: 0,
            lcn: Some(300_000),
            len_clusters: 16_384,
        }];
        for i in 0..10u64 {
            extents.push(ExtentRun {
                vcn: 16_384 + i * 100,
                lcn: Some(500_000 + i * 500),
                len_clusters: 100,
            });
        }
        let profile = FileFragmentProfile {
            file_id: 77,
            volume_id: 1,
            bytes_per_cluster: 4096,
            total_clusters: 17_384,
            extents,
            heat: FileHeatClass::Normal,
            is_compressed_or_sparse: false,
            hdd_misses: 10,
        };
        let plan = plan_file_defrag_detailed(&profile, &mut map, &layout, &cfg, 2);
        let moved_clusters: u64 = plan.chunks.iter().map(|c| c.cluster_count as u64).sum();
        assert_eq!(moved_clusters, 1_000); // ONLY the shattered tail, not the 16384-cluster prefix!
        assert_eq!(plan.moved_source_extents.len(), 10);
        assert_eq!(plan.est_fragments_reduced, 9);
    }

    #[test]
    fn colocation_skips_oversized_single_file_and_packs_outer_first_fit() {
        let layout = ZoneLayout::new(100_000, 1_000, 2_000);
        let cfg = test_cfg();
        let mut map = FreeSpaceMap::from_runs(vec![
            FreeRun { start_lcn: 3_000, len_clusters: 2_000 }, // lowest LCN in OuterHot
            FreeRun { start_lcn: 10_000, len_clusters: 500 },  // tighter fit, higher LCN
        ]);
        let files = vec![
            FileFragmentProfile {
                file_id: 1,
                volume_id: 1,
                bytes_per_cluster: 4096,
                total_clusters: 10_000, // 40 MB > 32 MB cap -> skipped
                extents: vec![ExtentRun { vcn: 0, lcn: Some(80_000), len_clusters: 10_000 }],
                heat: FileHeatClass::LaunchBurst,
                is_compressed_or_sparse: false,
                hdd_misses: 0,
            },
            FileFragmentProfile {
                file_id: 10,
                volume_id: 1,
                bytes_per_cluster: 4096,
                total_clusters: 100,
                extents: vec![ExtentRun { vcn: 0, lcn: Some(85_000), len_clusters: 100 }],
                heat: FileHeatClass::LaunchBurst,
                is_compressed_or_sparse: false,
                hdd_misses: 0,
            },
            FileFragmentProfile {
                file_id: 20,
                volume_id: 1,
                bytes_per_cluster: 4096,
                total_clusters: 150,
                extents: vec![ExtentRun { vcn: 0, lcn: Some(90_000), len_clusters: 150 }],
                heat: FileHeatClass::LaunchBurst,
                is_compressed_or_sparse: false,
                hdd_misses: 0,
            },
        ];
        let plan = plan_colocation_pack_detailed(&files, &mut map, &layout, &cfg, 2);
        assert_eq!(plan.chunks.len(), 2);
        assert_eq!(plan.chunks[0].file_id, 10);
        // First-fit picks lowest LCN run at 3000 (aligned up to 3008) instead of 10000.
        assert_eq!(plan.chunks[0].target_lcn, 3_008);
        assert_eq!(plan.chunks[1].file_id, 20);
        assert_eq!(plan.chunks[1].target_lcn, 3_108);
        assert_eq!(plan.moved_source_extents.len(), 2);
    }

    #[test]
    fn adaptive_chunk_controller_shrinks_on_high_latency_and_grows_in_deep_idle() {
        let mut ctrl = AdaptiveChunkController::new(2);
        assert_eq!(ctrl.effective_chunk_mb(30), 2);
        for _ in 0..8 {
            ctrl.record_chunk_latency(120.0);
        }
        assert_eq!(ctrl.effective_chunk_mb(600), 1);

        let mut fast = AdaptiveChunkController::new(2);
        for _ in 0..10 {
            fast.record_chunk_latency(10.0);
        }
        assert_eq!(fast.effective_chunk_mb(60), 2);
        assert_eq!(fast.effective_chunk_mb(300), 4);
        fast.record_yield();
        assert_eq!(fast.effective_chunk_mb(300), 1);
    }
}
