//! Dynamic L1 memory ballooning backed by Win32 memory resource notifications.
//!
//! Monitors OS memory pressure via `CreateMemoryResourceNotification(LowMemoryResourceNotification)`
//! and `GlobalMemoryStatusEx`. Under pressure, shrinks the effective L1 block capacity (50% / 25%)
//! with hysteresis recovery so games and VMs reclaim physical RAM immediately without restarting
//! the service or unloading the minifilter.

use std::sync::atomic::{AtomicU64, AtomicU8, AtomicUsize, Ordering};

pub const PRESSURE_NORMAL: u8 = 0;
pub const PRESSURE_MODERATE: u8 = 1;
pub const PRESSURE_HIGH: u8 = 2;

/// Minimum effective L1 capacity floor (1024 × 64 KB = 64 MB).
const MIN_FLOOR_BLOCKS: usize = 1024;
/// Minimum interval between `EmptyWorkingSet` calls on shrink transitions.
pub const TRIM_COOLDOWN_MS: u64 = 60_000;
/// Minimum duration moderate pressure must persist before stepping L1 down.
pub const SHRINK_DEBOUNCE_MS: u64 = 15_000;
/// Minimum interval between consecutive moderate shrink steps.
pub const SHRINK_STEP_COOLDOWN_MS: u64 = 30_000;
/// Minimum interval between stepped recovery growths.
pub const GROW_COOLDOWN_MS: u64 = 60_000;

#[cfg(windows)]
struct LowMemHandle(windows::Win32::Foundation::HANDLE);

#[cfg(windows)]
unsafe impl Send for LowMemHandle {}
#[cfg(windows)]
unsafe impl Sync for LowMemHandle {}

#[cfg(windows)]
impl Drop for LowMemHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = windows::Win32::Foundation::CloseHandle(self.0);
            }
        }
    }
}

pub struct MemoryPressureBalloon {
    #[cfg(windows)]
    low_mem_handle: Option<LowMemHandle>,
    configured_capacity: usize,
    current_effective_capacity: AtomicUsize,
    pressure_level: AtomicU8,
    mod_pressure_since_ms: AtomicU64,
    last_shrink_ms: AtomicU64,
    last_trim_ms: AtomicU64,
    last_grow_ms: AtomicU64,
    shrink_events: AtomicU64,
}

impl MemoryPressureBalloon {
    pub fn new(configured_capacity: usize) -> Self {
        #[cfg(windows)]
        let low_mem_handle = unsafe {
            use windows::Win32::System::Memory::{
                CreateMemoryResourceNotification, LowMemoryResourceNotification,
            };
            CreateMemoryResourceNotification(LowMemoryResourceNotification)
                .ok()
                .map(LowMemHandle)
        };
        Self {
            #[cfg(windows)]
            low_mem_handle,
            configured_capacity,
            current_effective_capacity: AtomicUsize::new(configured_capacity),
            pressure_level: AtomicU8::new(PRESSURE_NORMAL),
            mod_pressure_since_ms: AtomicU64::new(0),
            last_shrink_ms: AtomicU64::new(0),
            last_trim_ms: AtomicU64::new(0),
            last_grow_ms: AtomicU64::new(0),
            shrink_events: AtomicU64::new(0),
        }
    }

    pub fn configured_capacity(&self) -> usize {
        self.configured_capacity
    }

    pub fn effective_capacity(&self) -> usize {
        self.current_effective_capacity.load(Ordering::Relaxed)
    }

    pub fn pressure_level(&self) -> u8 {
        self.pressure_level.load(Ordering::Relaxed)
    }

    pub fn shrink_events(&self) -> u64 {
        self.shrink_events.load(Ordering::Relaxed)
    }

    /// Sample OS physical memory load, available MB, and the kernel low-memory notification.
    pub fn sample_system_memory(&self) -> Option<(u32, u64, bool)> {
        #[cfg(windows)]
        {
            use windows::Win32::Foundation::BOOL;
            use windows::Win32::System::Memory::QueryMemoryResourceNotification;
            use windows::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};

            let mut status = MEMORYSTATUSEX {
                dwLength: std::mem::size_of::<MEMORYSTATUSEX>() as u32,
                ..Default::default()
            };
            unsafe {
                if GlobalMemoryStatusEx(&mut status).is_err() {
                    return None;
                }
            }
            let load_pct = status.dwMemoryLoad;
            let avail_mb = status.ullAvailPhys / (1024 * 1024);
            let mut low_signaled = false;
            if let Some(ref handle) = self.low_mem_handle {
                let mut signaled = BOOL(0);
                unsafe {
                    if QueryMemoryResourceNotification(handle.0, &mut signaled).is_ok() {
                        low_signaled = signaled.as_bool();
                    }
                }
            }
            Some((load_pct, avail_mb, low_signaled))
        }
        #[cfg(not(windows))]
        {
            None
        }
    }

    /// Evaluate system pressure and return `Some((new_capacity, new_level))` if capacity should change.
    pub fn poll(&self, now_ms: u64) -> Option<(usize, u8)> {
        let (load_pct, avail_mb, low_signaled) = self.sample_system_memory()?;
        let current = self.current_effective_capacity.load(Ordering::Relaxed);
        let last_grow = self.last_grow_ms.load(Ordering::Relaxed);
        let last_shrink = self.last_shrink_ms.load(Ordering::Relaxed);
        let can_grow = now_ms.saturating_sub(last_grow) >= GROW_COOLDOWN_MS;
        let is_mod_pressure = load_pct >= 85 || avail_mb < 2560;
        let can_shrink_mod = if is_mod_pressure {
            let since = self.mod_pressure_since_ms.load(Ordering::Relaxed);
            if since == 0 {
                self.mod_pressure_since_ms.store(now_ms.max(1), Ordering::Relaxed);
                false
            } else {
                let sustained = now_ms.saturating_sub(since) >= SHRINK_DEBOUNCE_MS;
                let step_ready = last_shrink == 0
                    || now_ms.saturating_sub(last_shrink) >= SHRINK_STEP_COOLDOWN_MS;
                sustained && step_ready
            }
        } else {
            self.mod_pressure_since_ms.store(0, Ordering::Relaxed);
            false
        };
        let (target, level) = compute_target_capacity_ex(
            self.configured_capacity,
            current,
            load_pct,
            avail_mb,
            low_signaled,
            can_shrink_mod,
            can_grow,
        );
        self.pressure_level.store(level, Ordering::Relaxed);
        if target != current {
            if target < current {
                self.shrink_events.fetch_add(1, Ordering::Relaxed);
                self.last_shrink_ms.store(now_ms.max(1), Ordering::Relaxed);
            } else {
                self.last_grow_ms.store(now_ms, Ordering::Relaxed);
            }
            self.current_effective_capacity.store(target, Ordering::Relaxed);
            Some((target, level))
        } else {
            None
        }
    }

    /// Rate-limited working set trim invoked only after a shrink transition released entries.
    pub fn maybe_trim_working_set(&self, now_ms: u64) -> bool {
        let last = self.last_trim_ms.load(Ordering::Relaxed);
        if last != 0 && now_ms.saturating_sub(last) < TRIM_COOLDOWN_MS {
            return false;
        }
        if self
            .last_trim_ms
            .compare_exchange(last, now_ms, Ordering::AcqRel, Ordering::Relaxed)
            .is_err()
        {
            return false;
        }
        trim_process_working_set()
    }
}

/// Pure hysteresis policy mapping OS memory pressure to effective L1 block capacity.
#[cfg(test)]
pub fn compute_target_capacity(
    configured: usize,
    current: usize,
    load_pct: u32,
    avail_mb: u64,
    low_signaled: bool,
    can_grow: bool,
) -> (usize, u8) {
    compute_target_capacity_ex(configured, current, load_pct, avail_mb, low_signaled, true, can_grow)
}

/// Pure hysteresis policy with explicit moderate-shrink debounce/step gating.
pub fn compute_target_capacity_ex(
    configured: usize,
    current: usize,
    load_pct: u32,
    avail_mb: u64,
    low_signaled: bool,
    can_shrink_mod: bool,
    can_grow: bool,
) -> (usize, u8) {
    if configured == 0 {
        return (0, PRESSURE_NORMAL);
    }
    let floor = MIN_FLOOR_BLOCKS.min(configured);

    if low_signaled || load_pct >= 90 || avail_mb < 1536 {
        let target = (configured / 4).max(floor).min(configured);
        return (target.min(current), PRESSURE_HIGH);
    }

    if load_pct >= 85 || avail_mb < 2560 {
        let min_mod_target = (configured / 2).max(floor).min(configured);
        if can_shrink_mod && current > min_mod_target {
            let step = (configured / 4).max(floor);
            let next = current.saturating_sub(step).max(min_mod_target);
            return (next, PRESSURE_MODERATE);
        }
        // Never grow while still in moderate pressure; hold current when debounced or already <= 50%.
        return (current, PRESSURE_MODERATE);
    }

    if !low_signaled && load_pct <= 70 && avail_mb >= 4096 {
        if current < configured && can_grow {
            let step = (configured / 4).max(floor);
            return (current.saturating_add(step).min(configured), PRESSURE_NORMAL);
        }
        return (current, PRESSURE_NORMAL);
    }

    // Hysteresis band (71..=84% load and >=2560 MB free): hold steady to prevent flapping.
    let level = if current < configured {
        PRESSURE_MODERATE
    } else {
        PRESSURE_NORMAL
    };
    (current, level)
}

pub fn trim_process_working_set() -> bool {
    #[cfg(windows)]
    unsafe {
        use windows::Win32::System::ProcessStatus::EmptyWorkingSet;
        use windows::Win32::System::Threading::GetCurrentProcess;
        EmptyWorkingSet(GetCurrentProcess()).is_ok()
    }
    #[cfg(not(windows))]
    {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_balloon_normal_steady() {
        assert_eq!(
            compute_target_capacity(24_576, 24_576, 55, 16_000, false, true),
            (24_576, PRESSURE_NORMAL)
        );
    }

    #[test]
    fn test_balloon_moderate_and_high_shrink() {
        // Moderate pressure waits for debounce before stepping 100% -> 75% -> 50%
        assert_eq!(
            compute_target_capacity_ex(24_576, 24_576, 86, 5_000, false, false, true),
            (24_576, PRESSURE_MODERATE)
        );
        assert_eq!(
            compute_target_capacity_ex(24_576, 24_576, 86, 5_000, false, true, true),
            (18_432, PRESSURE_MODERATE)
        );
        assert_eq!(
            compute_target_capacity_ex(24_576, 18_432, 86, 5_000, false, true, true),
            (12_288, PRESSURE_MODERATE)
        );
        // Does not shrink past 50% in moderate band
        assert_eq!(
            compute_target_capacity_ex(24_576, 12_288, 86, 5_000, false, true, true),
            (12_288, PRESSURE_MODERATE)
        );
        // High pressure shrinks immediately even if can_shrink_mod=false
        assert_eq!(
            compute_target_capacity_ex(24_576, 12_288, 90, 2_000, false, false, true),
            (6_144, PRESSURE_HIGH)
        );
        // Low-memory notification forces high pressure even if load_pct looks modest.
        assert_eq!(
            compute_target_capacity_ex(24_576, 24_576, 70, 6_000, true, false, true),
            (6_144, PRESSURE_HIGH)
        );
    }

    #[test]
    fn test_balloon_hysteresis_prevents_flapping() {
        // After shrinking to 12_288, load dropping to 76% holds steady.
        assert_eq!(
            compute_target_capacity(24_576, 12_288, 76, 5_000, false, true),
            (12_288, PRESSURE_MODERATE)
        );
        // At 83% (previously triggered 50% shrink), holds steady in hysteresis band.
        assert_eq!(
            compute_target_capacity(24_576, 24_576, 83, 4_000, false, true),
            (24_576, PRESSURE_NORMAL)
        );
        // In moderate band, never grow from 6_144 back up to 12_288.
        assert_eq!(
            compute_target_capacity(24_576, 6_144, 86, 4_000, false, true),
            (6_144, PRESSURE_MODERATE)
        );
    }

    #[test]
    fn test_balloon_stepped_recovery_and_cooldown() {
        assert_eq!(GROW_COOLDOWN_MS, 60_000);
        assert_eq!(
            compute_target_capacity(24_576, 6_144, 65, 10_000, false, false),
            (6_144, PRESSURE_NORMAL)
        );
        assert_eq!(
            compute_target_capacity(24_576, 6_144, 65, 10_000, false, true),
            (12_288, PRESSURE_NORMAL)
        );
        assert_eq!(
            compute_target_capacity(24_576, 18_432, 60, 12_000, false, true),
            (24_576, PRESSURE_NORMAL)
        );
    }

    #[test]
    fn test_balloon_small_configured_floor() {
        assert_eq!(
            compute_target_capacity(512, 512, 95, 512, true, true),
            (512, PRESSURE_HIGH)
        );
        assert_eq!(
            compute_target_capacity(2_048, 2_048, 95, 512, true, true),
            (1_024, PRESSURE_HIGH)
        );
    }
}
