//! # Configuration Module
//!
//! Handles reading, writing, and validating Nova Cache configuration.
//!
//! Configuration is stored in TOML format and supports:
//! - Cache sizing (L1 RAM and L2 SSD)
//! - Block size selection
//! - Write policy (write-through or write-back)
//! - Game Mode settings (process priority, auto-detection)
//! - Prefetch settings (sequential detection, read-ahead)
//! - Native driver loader settings

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Configuration errors.
#[derive(Error, Debug)]
pub enum ConfigError {
    #[error("Failed to read config file: {0}")]
    ReadError(#[from] std::io::Error),

    #[error("Failed to parse config: {0}")]
    ParseError(#[from] toml::de::Error),

    #[error("Failed to serialize config: {0}")]
    SerializeError(#[from] toml::ser::Error),

    #[error("Validation error: {0}")]
    ValidationError(String),
}

/// Top-level Nova Cache configuration.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NovaCacheConfig {
    /// General settings.
    #[serde(default)]
    pub general: GeneralConfig,

    /// Cache settings.
    #[serde(default)]
    pub cache: CacheConfig,

    /// Game Mode settings.
    #[serde(default)]
    pub game_mode: GameModeConfig,

    /// Prefetch settings.
    #[serde(default)]
    pub prefetch: PrefetchConfig,

    /// Kernel driver loader settings.
    #[serde(default)]
    pub driver: DriverConfig,

    /// Optional smart seamless HDD background defragmentation settings.
    #[serde(default)]
    pub defrag: DefragConfig,

    /// Volumes to cache.
    #[serde(default)]
    pub volumes: Vec<VolumeConfig>,
}

/// General settings.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GeneralConfig {
    /// Log level: trace, debug, info, warn, error.
    #[serde(default = "default_log_level")]
    pub log_level: String,

    /// Automatically start caching on service startup.
    #[serde(default = "default_true")]
    pub auto_start: bool,

    /// Path to the log file.
    #[serde(default = "default_log_path")]
    pub log_path: PathBuf,
}

impl Default for GeneralConfig {
    fn default() -> Self {
        Self {
            log_level: default_log_level(),
            auto_start: true,
            log_path: default_log_path(),
        }
    }
}

/// Cache settings.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CacheConfig {
    /// L1 (RAM) cache size in megabytes.
    #[serde(default = "default_l1_size_mb")]
    pub l1_size_mb: u32,

    /// Block size in kilobytes. Must be a power of 2, between 4 and 1024.
    #[serde(default = "default_block_size_kb")]
    pub block_size_kb: u32,

    /// Cache replacement algorithm.
    #[serde(default = "default_algorithm")]
    pub algorithm: CacheAlgorithm,

    /// L2 (SSD) cache settings.
    #[serde(default)]
    pub l2: L2Config,

    /// Base flush interval in milliseconds (minimum).
    /// Actual interval adapts based on dirty block count.
    #[serde(default = "default_flush_interval_ms")]
    pub flush_interval_ms: u64,

    /// Maximum flush interval in milliseconds (when cache is idle).
    #[serde(default = "default_flush_interval_max_ms")]
    pub flush_interval_max_ms: u64,

    /// Dirty block count threshold to trigger aggressive flushing.
    #[serde(default = "default_flush_dirty_threshold")]
    pub flush_dirty_threshold: u32,

    /// Maximum number of dirty blocks allowed before backpressure kicks in.
    /// When exceeded, the flush thread flushes all dirty blocks immediately.
    #[serde(default = "default_max_dirty_blocks")]
    pub max_dirty_blocks: usize,
}

impl Default for CacheConfig {
    fn default() -> Self {
        Self {
            l1_size_mb: default_l1_size_mb(),
            block_size_kb: default_block_size_kb(),
            algorithm: CacheAlgorithm::S3Fifo,
            l2: L2Config::default(),
            flush_interval_ms: default_flush_interval_ms(),
            flush_interval_max_ms: default_flush_interval_max_ms(),
            flush_dirty_threshold: default_flush_dirty_threshold(),
            max_dirty_blocks: default_max_dirty_blocks(),
        }
    }
}

/// Configuration for a single heterogeneous L2 backend device.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct L2BackendConfig {
    /// Path to the backing cache file (e.g. `F:\l2_cache.dat`).
    pub path: PathBuf,

    /// Reserved cache capacity on this device in gigabytes.
    pub size_gb: u32,

    /// Whether this device is enabled for caching.
    #[serde(default = "default_true")]
    pub enabled: bool,

    /// Persistent random UUID assigned on first initialization to detect swapped/formatted drives.
    #[serde(default)]
    pub uuid: Option<u64>,
}

/// L2 (SSD) cache settings.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct L2Config {
    /// Whether L2 cache is enabled.
    #[serde(default = "default_true")]
    pub enable: bool,

    /// Path to the SSD cache file (primary backend — legacy field kept for compatibility).
    #[serde(default = "default_l2_path")]
    pub path: PathBuf,

    /// L2 cache size in gigabytes (total across all backends — legacy field kept for compatibility).
    #[serde(default = "default_l2_size_gb")]
    pub size_gb: u32,

    /// Additional L2 backend paths (legacy field kept for compatibility).
    #[serde(default)]
    pub backends: Vec<PathBuf>,

    /// Whether to cache sequential reads in L2.
    #[serde(default = "default_true")]
    pub cache_sequential: bool,

    /// Heterogeneous per-device L2 backend descriptors (must stay last for TOML serialization).
    #[serde(default)]
    pub devices: Vec<L2BackendConfig>,
}

impl Default for L2Config {
    fn default() -> Self {
        Self {
            enable: true,
            path: default_l2_path(),
            size_gb: default_l2_size_gb(),
            backends: Vec::new(),
            devices: Vec::new(),
            cache_sequential: true,
        }
    }
}

impl L2Config {
    /// Resolve active device list from `devices` when populated, or synthesize from legacy
    /// `path` / `backends` / `size_gb`.
    pub fn resolved_devices(&self) -> Vec<L2BackendConfig> {
        if !self.devices.is_empty() {
            return self.devices.clone();
        }
        let mut paths = Vec::new();
        if !self.path.as_os_str().is_empty() {
            paths.push(self.path.clone());
        }
        for b in &self.backends {
            if !b.as_os_str().is_empty() && !paths.iter().any(|p| p.eq_ignore_ascii_case_win(b)) {
                paths.push(b.clone());
            }
        }
        if paths.is_empty() {
            return Vec::new();
        }
        let per_gb = (self.size_gb / paths.len() as u32).max(if self.size_gb > 0 { 1 } else { 0 });
        paths
            .into_iter()
            .map(|path| L2BackendConfig {
                path,
                size_gb: per_gb,
                enabled: self.enable && per_gb > 0,
                uuid: None,
            })
            .collect()
    }

    /// Keep legacy `path`, `backends`, and `size_gb` fields aligned with `devices`.
    pub fn sync_legacy_fields(&mut self) {
        if self.devices.is_empty() {
            return;
        }
        let enabled_devs: Vec<&L2BackendConfig> = self.devices.iter().filter(|d| d.enabled).collect();
        self.enable = !enabled_devs.is_empty();
        self.size_gb = enabled_devs.iter().map(|d| d.size_gb).sum();
        if let Some(first) = enabled_devs.first() {
            self.path = first.path.clone();
            self.backends = enabled_devs.iter().map(|d| d.path.clone()).collect();
        } else if let Some(first) = self.devices.first() {
            self.path = first.path.clone();
            self.backends.clear();
        }
    }
}

trait PathEqIgnoreCase {
    fn eq_ignore_ascii_case_win(&self, other: &Path) -> bool;
}

impl PathEqIgnoreCase for PathBuf {
    fn eq_ignore_ascii_case_win(&self, other: &Path) -> bool {
        self.to_string_lossy()
            .eq_ignore_ascii_case(&other.to_string_lossy())
    }
}

/// Cache replacement algorithm.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CacheAlgorithm {
    /// S3-FIFO + Hill Climbing — default scan-resistant low-contention algorithm.
    #[serde(rename = "s3fifo")]
    S3Fifo,
    /// Adaptive Replacement Cache — classic recency/frequency balancer.
    Arc,
    /// Least Recently Used — simpler but less scan-resistant.
    Lru,
}

/// Game Mode configuration.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GameModeConfig {
    /// Enable Game Mode.
    #[serde(default = "default_true")]
    pub enabled: bool,

    /// Priority boost multiplier for game process I/O in cache.
    /// Values > 1.0 make game blocks harder to evict.
    #[serde(default = "default_priority_boost")]
    pub priority_boost: f64,

    /// Auto-detect game processes (by executable path patterns).
    #[serde(default = "default_true")]
    pub detect_games: bool,

    /// Custom game executable names to detect.
    #[serde(default)]
    pub custom_games: Vec<String>,

    /// Directories to watch for game I/O (e.g., Steam library paths).
    #[serde(default)]
    pub game_directories: Vec<PathBuf>,
}

impl Default for GameModeConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            priority_boost: default_priority_boost(),
            detect_games: true,
            custom_games: Vec::new(),
            game_directories: Vec::new(),
        }
    }
}

/// Prefetch configuration.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PrefetchConfig {
    /// Enable smart prefetching.
    #[serde(default = "default_true")]
    pub enabled: bool,

    /// Threshold in KB to detect a sequential read stream.
    #[serde(default = "default_sequential_threshold_kb")]
    pub sequential_threshold_kb: u32,

    /// How many MB to prefetch ahead for sequential streams.
    #[serde(default = "default_prefetch_ahead_mb")]
    pub prefetch_ahead_mb: u32,

    /// Enable fragmentation-aware prefetching.
    /// Reads the file's fragment map and prefetches in optimal order.
    #[serde(default = "default_true")]
    pub fragment_aware: bool,

    /// Number of parallel prefetch worker threads.
    /// Each worker independently fetches predicted blocks from L2/HDD into L1.
    #[serde(default = "default_prefetch_workers")]
    pub worker_threads: usize,

    /// Minimum prefetch window in MB (adaptive scaling).
    #[serde(default = "default_prefetch_min_window_mb")]
    pub prefetch_min_window_mb: u32,

    /// Maximum prefetch window in MB (adaptive scaling).
    #[serde(default = "default_prefetch_max_window_mb")]
    pub prefetch_max_window_mb: u32,

    /// Maximum entries in the block metadata map before cleanup.
    #[serde(default = "default_max_block_metadata")]
    pub max_block_metadata: usize,

    /// Optional local JSONL prefetch profiling log (off by default — zero disk telemetry).
    #[serde(default)]
    pub telemetry_jsonl: bool,
}

fn default_prefetch_workers() -> usize {
    4
}

fn default_prefetch_min_window_mb() -> u32 {
    1
}

fn default_prefetch_max_window_mb() -> u32 {
    64
}

fn default_max_block_metadata() -> usize {
    100_000
}

impl Default for PrefetchConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            sequential_threshold_kb: default_sequential_threshold_kb(),
            prefetch_ahead_mb: default_prefetch_ahead_mb(),
            fragment_aware: true,
            worker_threads: default_prefetch_workers(),
            prefetch_min_window_mb: default_prefetch_min_window_mb(),
            prefetch_max_window_mb: default_prefetch_max_window_mb(),
            max_block_metadata: default_max_block_metadata(),
            telemetry_jsonl: false,
        }
    }
}

/// Kernel driver loader configuration.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DriverConfig {
    /// Automatically load the kernel driver on service start.
    #[serde(default = "default_true")]
    pub auto_load_driver: bool,

    /// Optional explicit path to Novacache.sys. When None, defaults to
    /// `<project_root>/driver/novacache/Release/Novacache.sys`.
    #[serde(default)]
    pub driver_path: Option<PathBuf>,
}

impl Default for DriverConfig {
    fn default() -> Self {
        Self {
            auto_load_driver: true,
            driver_path: None,
        }
    }
}

/// Opt-in smart seamless background HDD defragmentation configuration.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DefragConfig {
    /// Master enable switch (opt-in; disabled by default).
    #[serde(default)]
    pub enabled: bool,

    /// Specific drive letters to optimize (empty = all enabled CMR NTFS cached HDDs).
    #[serde(default)]
    pub volumes: Vec<String>,

    /// Minimum continuous HDD silence (seconds) before moving the next micro-chunk.
    #[serde(default = "default_defrag_idle_cooldown_secs")]
    pub idle_cooldown_secs: u64,

    /// Micro-chunk size in MB for each `FSCTL_MOVE_FILE` call (1..=8 MB).
    #[serde(default = "default_defrag_chunk_size_mb")]
    pub chunk_size_mb: u32,

    /// Contiguous extents >= this size (MB) are already fast and left alone.
    #[serde(default = "default_defrag_min_fragment_size_mb")]
    pub min_fragment_size_mb: u32,

    /// Minimum number of extents required before a file becomes a defrag candidate.
    #[serde(default = "default_defrag_min_extents")]
    pub min_extents_to_defrag: u32,

    /// Maximum GB moved per rolling 24-hour window.
    #[serde(default = "default_defrag_daily_budget_gb")]
    pub daily_move_budget_gb: u32,

    /// Pause defragmentation if reported HDD temperature exceeds this threshold (°C).
    #[serde(default = "default_defrag_max_hdd_temp_c")]
    pub max_hdd_temp_c: u32,

    /// Pack cold-start `LaunchReplay` file sequences contiguously on outer tracks.
    #[serde(default = "default_true")]
    pub enable_colocation: bool,

    /// Place hot files on outer tracks and large cold/bypass files on inner tracks.
    #[serde(default = "default_true")]
    pub enable_zbr_zoning: bool,

    /// Pause the Windows `VSS` service while defrag actively moves clusters (capped <= 24h).
    #[serde(default = "default_true")]
    pub pause_vss_during_defrag: bool,

    /// Hard cap on continuous VSS pause duration in hours (1..=24).
    #[serde(default = "default_defrag_max_vss_pause_hours")]
    pub max_vss_pause_hours: u32,

    /// Grace window in minutes after `max_vss_pause_hours` so scheduled shadow copies run.
    #[serde(default = "default_defrag_vss_resume_window_mins")]
    pub vss_resume_window_mins: u32,

    /// Safety guard: allow defrag on volumes that already contain active VSS shadow copies.
    /// Default false prevents `volsnap.sys` Copy-on-Write bloat on existing snapshots.
    #[serde(default)]
    pub allow_with_existing_snapshots: bool,

    /// Optionally disable `\Microsoft\Windows\Defrag\ScheduledDefrag` while Nova Cache
    /// defrag is enabled, while running weekly TRIM-only (`defrag /L`) on fixed SSDs.
    #[serde(default)]
    pub disable_windows_scheduled_defrag: bool,

    /// Optional acoustic quiet-hours start hour (0..=23, local time).
    #[serde(default)]
    pub quiet_hours_start: Option<u8>,

    /// Optional acoustic quiet-hours end hour (0..=23, local time).
    #[serde(default)]
    pub quiet_hours_end: Option<u8>,
}

impl Default for DefragConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            volumes: Vec::new(),
            idle_cooldown_secs: default_defrag_idle_cooldown_secs(),
            chunk_size_mb: default_defrag_chunk_size_mb(),
            min_fragment_size_mb: default_defrag_min_fragment_size_mb(),
            min_extents_to_defrag: default_defrag_min_extents(),
            daily_move_budget_gb: default_defrag_daily_budget_gb(),
            max_hdd_temp_c: default_defrag_max_hdd_temp_c(),
            enable_colocation: true,
            enable_zbr_zoning: true,
            pause_vss_during_defrag: true,
            max_vss_pause_hours: default_defrag_max_vss_pause_hours(),
            vss_resume_window_mins: default_defrag_vss_resume_window_mins(),
            allow_with_existing_snapshots: false,
            disable_windows_scheduled_defrag: false,
            quiet_hours_start: None,
            quiet_hours_end: None,
        }
    }
}

/// Per-volume caching configuration.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VolumeConfig {
    /// Drive letter (e.g., "D") or GUID path.
    pub volume: String,

    /// Whether caching is enabled for this volume.
    #[serde(default = "default_true")]
    pub enabled: bool,

    /// Optional custom L1 size override in MB. None = use global default.
    pub l1_size_mb_override: Option<u32>,

    /// Optional custom block size override in KB. None = use global default.
    pub block_size_kb_override: Option<u32>,

    /// Optional custom L2 size override in GB. None = use global default.
    pub l2_size_gb_override: Option<u32>,
}

// === Default value functions ===

fn default_log_level() -> String {
    "info".to_string()
}

fn default_log_path() -> PathBuf {
    PathBuf::from(r"C:\ProgramData\NovaCache\nova_cache.log")
}

fn default_l1_size_mb() -> u32 {
    2048 // 2 GB
}

fn default_block_size_kb() -> u32 {
    64 // 64 KB
}

fn default_algorithm() -> CacheAlgorithm {
    CacheAlgorithm::S3Fifo
}

fn default_l2_path() -> PathBuf {
    PathBuf::from("l2_cache.dat")
}

fn default_l2_size_gb() -> u32 {
    64 // 64 GB
}

fn default_flush_interval_ms() -> u64 {
    500 // 500ms base interval
}

fn default_flush_interval_max_ms() -> u64 {
    5000 // 5s max when idle
}

fn default_flush_dirty_threshold() -> u32 {
    128 // trigger aggressive flush at 128 dirty blocks
}

fn default_max_dirty_blocks() -> usize {
    4096 // hard cap: flush all if 4096 dirty blocks accumulate
}

fn default_priority_boost() -> f64 {
    2.0
}

fn default_sequential_threshold_kb() -> u32 {
    512 // 512 KB
}

fn default_prefetch_ahead_mb() -> u32 {
    16 // 16 MB
}

fn default_true() -> bool {
    true
}

fn default_defrag_idle_cooldown_secs() -> u64 {
    12
}

fn default_defrag_chunk_size_mb() -> u32 {
    2
}

fn default_defrag_min_fragment_size_mb() -> u32 {
    32
}

fn default_defrag_min_extents() -> u32 {
    4
}

fn default_defrag_daily_budget_gb() -> u32 {
    32
}

fn default_defrag_max_hdd_temp_c() -> u32 {
    48
}

fn default_defrag_max_vss_pause_hours() -> u32 {
    24
}

fn default_defrag_vss_resume_window_mins() -> u32 {
    30
}

// === Config loading/saving ===

impl NovaCacheConfig {
    /// Load configuration from a TOML file.
    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        let content = std::fs::read_to_string(path)?;
        let config: Self = toml::from_str(&content)?;
        config.validate()?;
        Ok(config)
    }

    /// Save configuration to a TOML file.
    pub fn save(&self, path: &Path) -> Result<(), ConfigError> {
        let content = toml::to_string_pretty(self)?;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(path, content)?;
        Ok(())
    }

    /// Validate configuration values.
    pub fn validate(&self) -> Result<(), ConfigError> {
        // Block size must be 64 KB (matches driver's hardcoded CACHE_BLOCK_SIZE)
        let bs = self.cache.block_size_kb;
        if bs != 64 {
            return Err(ConfigError::ValidationError(format!(
                "block_size_kb must be 64 (matches driver CACHE_BLOCK_SIZE), got {}",
                bs
            )));
        }

        // L1 size must be reasonable
        if self.cache.l1_size_mb < 64 {
            return Err(ConfigError::ValidationError(
                "l1_size_mb must be at least 64 MB".to_string(),
            ));
        }

        // Adaptive flush: max must be >= base
        if self.cache.flush_interval_max_ms < self.cache.flush_interval_ms {
            return Err(ConfigError::ValidationError(format!(
                "flush_interval_max_ms ({}) must be >= flush_interval_ms ({})",
                self.cache.flush_interval_max_ms, self.cache.flush_interval_ms
            )));
        }

        // Priority boost must be positive
        if self.game_mode.priority_boost <= 0.0 {
            return Err(ConfigError::ValidationError(
                "priority_boost must be positive".to_string(),
            ));
        }

        // Defrag bounds
        let d = &self.defrag;
        if d.idle_cooldown_secs < 3 {
            return Err(ConfigError::ValidationError(
                "defrag.idle_cooldown_secs must be >= 3".to_string(),
            ));
        }
        if !(1..=8).contains(&d.chunk_size_mb) {
            return Err(ConfigError::ValidationError(format!(
                "defrag.chunk_size_mb must be in 1..=8, got {}",
                d.chunk_size_mb
            )));
        }
        if !(4..=128).contains(&d.min_fragment_size_mb) {
            return Err(ConfigError::ValidationError(format!(
                "defrag.min_fragment_size_mb must be in 4..=128, got {}",
                d.min_fragment_size_mb
            )));
        }
        if d.min_extents_to_defrag < 2 {
            return Err(ConfigError::ValidationError(
                "defrag.min_extents_to_defrag must be >= 2".to_string(),
            ));
        }
        if !(1..=512).contains(&d.daily_move_budget_gb) {
            return Err(ConfigError::ValidationError(format!(
                "defrag.daily_move_budget_gb must be in 1..=512, got {}",
                d.daily_move_budget_gb
            )));
        }
        if !(35..=65).contains(&d.max_hdd_temp_c) {
            return Err(ConfigError::ValidationError(format!(
                "defrag.max_hdd_temp_c must be in 35..=65, got {}",
                d.max_hdd_temp_c
            )));
        }
        if !(1..=24).contains(&d.max_vss_pause_hours) {
            return Err(ConfigError::ValidationError(format!(
                "defrag.max_vss_pause_hours must be in 1..=24, got {}",
                d.max_vss_pause_hours
            )));
        }
        if !(5..=180).contains(&d.vss_resume_window_mins) {
            return Err(ConfigError::ValidationError(format!(
                "defrag.vss_resume_window_mins must be in 5..=180, got {}",
                d.vss_resume_window_mins
            )));
        }
        if let Some(h) = d.quiet_hours_start {
            if h >= 24 {
                return Err(ConfigError::ValidationError(
                    "defrag.quiet_hours_start must be < 24".to_string(),
                ));
            }
        }
        if let Some(h) = d.quiet_hours_end {
            if h >= 24 {
                return Err(ConfigError::ValidationError(
                    "defrag.quiet_hours_end must be < 24".to_string(),
                ));
            }
        }

        Ok(())
    }

    /// Calculate the number of blocks that fit in L1 cache.
    pub fn l1_block_count(&self) -> usize {
        let l1_bytes = self.cache.l1_size_mb as usize * 1024 * 1024;
        let block_bytes = self.cache.block_size_kb as usize * 1024;
        l1_bytes / block_bytes
    }

    /// Calculate the number of blocks that fit in L2 cache.
    pub fn l2_block_count(&self) -> usize {
        if !self.cache.l2.enable {
            return 0;
        }
        let l2_bytes = self.cache.l2.size_gb as usize * 1024 * 1024 * 1024;
        let block_bytes = self.cache.block_size_kb as usize * 1024;
        l2_bytes / block_bytes
    }

    /// Block size in bytes.
    pub fn block_size_bytes(&self) -> usize {
        self.cache.block_size_kb as usize * 1024
    }
}

impl Default for NovaCacheConfig {
    fn default() -> Self {
        Self {
            general: GeneralConfig::default(),
            cache: CacheConfig::default(),
            game_mode: GameModeConfig::default(),
            prefetch: PrefetchConfig::default(),
            driver: DriverConfig::default(),
            defrag: DefragConfig::default(),
            volumes: Vec::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_default_config() {
        let config = NovaCacheConfig::default();
        assert_eq!(config.cache.l1_size_mb, 2048);
        assert_eq!(config.cache.block_size_kb, 64);
        assert_eq!(config.cache.algorithm, CacheAlgorithm::S3Fifo);
        assert_eq!(config.cache.flush_interval_ms, 500);
        assert_eq!(config.cache.flush_interval_max_ms, 5000);
        assert_eq!(config.cache.flush_dirty_threshold, 128);
        assert!(config.game_mode.enabled);
        assert!(config.prefetch.enabled);
    }

    #[test]
    fn test_block_count_calculation() {
        let config = NovaCacheConfig::default();
        // 2048 MB / 64 KB = 32,768 blocks
        assert_eq!(config.l1_block_count(), 32768);
        // 64 GB / 64 KB = 1,048,576 blocks
        assert_eq!(config.l2_block_count(), 1048576);
    }

    #[test]
    fn test_validation_valid() {
        let config = NovaCacheConfig::default();
        assert!(config.validate().is_ok());
    }

    #[test]
    fn test_validation_bad_block_size() {
        let mut config = NovaCacheConfig::default();
        config.cache.block_size_kb = 128; // Must be 64
        assert!(config.validate().is_err());
    }

    #[test]
    fn test_validation_block_size_too_small() {
        let mut config = NovaCacheConfig::default();
        config.cache.block_size_kb = 32; // Must be 64
        assert!(config.validate().is_err());
    }

    #[test]
    fn test_validation_flush_interval_max_too_small() {
        let mut config = NovaCacheConfig::default();
        config.cache.flush_interval_max_ms = 100; // < flush_interval_ms (500)
        assert!(config.validate().is_err());
    }

    #[test]
    fn test_validation_l1_too_small() {
        let mut config = NovaCacheConfig::default();
        config.cache.l1_size_mb = 32; // < 64 MB minimum
        assert!(config.validate().is_err());
    }

    #[test]
    fn test_serialization_roundtrip() {
        let config = NovaCacheConfig::default();
        let toml_str = toml::to_string_pretty(&config).unwrap();
        let parsed: NovaCacheConfig = toml::from_str(&toml_str).unwrap();
        assert_eq!(parsed.cache.l1_size_mb, config.cache.l1_size_mb);
        assert_eq!(parsed.cache.block_size_kb, config.cache.block_size_kb);
        assert_eq!(parsed.cache.algorithm, config.cache.algorithm);
    }

    #[test]
    fn test_parse_minimal_toml() {
        let toml_str = r#"
[general]
log_level = "debug"

[cache]
l1_size_mb = 4096
"#;
        let config: NovaCacheConfig = toml::from_str(toml_str).unwrap();
        assert_eq!(config.general.log_level, "debug");
        assert_eq!(config.cache.l1_size_mb, 4096);
        // Defaults should fill in
        assert_eq!(config.cache.block_size_kb, 64);
        assert!(config.game_mode.enabled);
    }

    #[test]
    fn test_legacy_kdu_section_ignored() {
        let toml_str = r#"
[cache]
l1_size_mb = 512

[kdu]
provider_id = 21
kdu_path = 'E:\Programs\KDU\kdu.exe'
auto_load_driver = true
fallback_providers = [16, 17, 22]
"#;
        let config: NovaCacheConfig = toml::from_str(toml_str).unwrap();
        assert_eq!(config.cache.l1_size_mb, 512);
        assert!(config.driver.auto_load_driver);
        assert!(config.driver.driver_path.is_none());
    }

    #[test]
    fn test_l2_devices_resolution_and_legacy_sync() {
        let mut legacy = L2Config {
            enable: true,
            path: PathBuf::from(r"F:\l2_cache.dat"),
            size_gb: 20,
            backends: vec![PathBuf::from(r"G:\l2_cache.dat")],
            devices: Vec::new(),
            cache_sequential: true,
        };
        let resolved = legacy.resolved_devices();
        assert_eq!(resolved.len(), 2);
        assert_eq!(resolved[0].size_gb, 10);
        assert_eq!(resolved[1].size_gb, 10);
        assert!(resolved[0].enabled && resolved[1].enabled);

        legacy.devices = vec![
            L2BackendConfig {
                path: PathBuf::from(r"N:\l2_cache.dat"),
                size_gb: 64,
                enabled: true,
                uuid: Some(0xAA),
            },
            L2BackendConfig {
                path: PathBuf::from(r"F:\l2_cache.dat"),
                size_gb: 16,
                enabled: true,
                uuid: Some(0xBB),
            },
        ];
        legacy.sync_legacy_fields();
        assert_eq!(legacy.size_gb, 80);
        assert_eq!(legacy.path, PathBuf::from(r"N:\l2_cache.dat"));
        assert_eq!(legacy.backends.len(), 2);

        let toml_str = toml::to_string_pretty(&legacy).unwrap();
        let parsed: L2Config = toml::from_str(&toml_str).unwrap();
        assert_eq!(parsed.devices, legacy.devices);

        // Full top-level NovaCacheConfig roundtrip with populated devices[] (prevents ValueAfterTable)
        let mut full = NovaCacheConfig::default();
        full.cache.l2 = legacy;
        let full_toml = toml::to_string_pretty(&full).unwrap();
        let full_parsed: NovaCacheConfig = toml::from_str(&full_toml).unwrap();
        assert_eq!(full_parsed.cache.l2.devices.len(), 2);
    }

    #[test]
    fn test_defrag_config_defaults_roundtrip_and_validation() {
        let mut cfg = NovaCacheConfig::default();
        assert!(!cfg.defrag.enabled);
        assert!(cfg.defrag.pause_vss_during_defrag);
        assert_eq!(cfg.defrag.max_vss_pause_hours, 24);
        assert_eq!(cfg.defrag.vss_resume_window_mins, 30);
        assert!(!cfg.defrag.allow_with_existing_snapshots);
        assert!(!cfg.defrag.disable_windows_scheduled_defrag);
        assert!(cfg.validate().is_ok());

        cfg.defrag.enabled = true;
        cfg.defrag.quiet_hours_start = Some(23);
        cfg.defrag.quiet_hours_end = Some(7);
        cfg.defrag.volumes = vec!["D".to_string()];
        let serialized = toml::to_string_pretty(&cfg).unwrap();
        let parsed: NovaCacheConfig = toml::from_str(&serialized).unwrap();
        assert_eq!(parsed.defrag, cfg.defrag);
        assert!(parsed.validate().is_ok());

        cfg.defrag.max_vss_pause_hours = 25;
        assert!(cfg.validate().is_err());

        cfg.defrag.max_vss_pause_hours = 24;
        cfg.defrag.chunk_size_mb = 16;
        assert!(cfg.validate().is_err());

        cfg.defrag.chunk_size_mb = 2;
        cfg.defrag.quiet_hours_start = Some(24);
        assert!(cfg.validate().is_err());
    }
}
