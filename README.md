**English** | [Русский](README.ru.md)

# Nova Cache

> A transparent, kernel-level three-tier disk cache for Windows that accelerates HDDs using your RAM and SSDs (NVMe, SATA, or even USB flash drives) — built for games, heavy apps, and everyday workloads.

Nova Cache sits transparently below the Windows filesystem via a native kernel minifilter (`Novacache.sys`), paired with a lightweight Rust service (`nova-cache-service.exe`) and a clean desktop dashboard (`nova-cache-gui.exe`). You keep using your existing drive letters, shortcuts, and game libraries — no symlinks, no copying folders, no manual tweaks.

```text
  App / Game Read
        │
        ▼
  ┌───────────────────┐   ~1 µs hit (shared memory, zero disk I/O)
  │  L1 Cache (RAM)   │──────────────────────────────────────────────► Done
  └─────────┬─────────┘
            │ miss
            ▼
  ┌───────────────────┐   sub-ms hit (parallel NVMe / SATA SSD stripe)
  │  L2 Cache (SSD)   │──────────────────────────────────────────────► Done
  └─────────┬─────────┘
            │ miss
            ▼
  ┌───────────────────┐
  │  Origin HDD       │   cold data read + automatic smart promotion
  └───────────────────┘
```

---

## Why Nova Cache Is Different

Most disk caches treat a single SSD as a dumb block buffer. Nova Cache combines kernel engineering with modern cache algorithms designed for real-world mixed hardware and modern games:

- **Kernel-Level Zero-Copy Hot Path**  
  Every cached read is served directly inside the Windows minifilter driver from shared memory (`L1`) or direct-I/O SSD pools (`L2`). Cache misses and writes flow asynchronously over a lock-free ring buffer to the Rust service, keeping latency tiny even under heavy load.

- **Heterogeneous Multi-Drive L2 Pooling**  
  Combine *different* SSDs and drives into one unified L2 cache — NVMe + SATA SSDs + USB flash drives. Nova Cache automatically benchmarks every drive (sequential speed + random latency) and uses a **water-filling makespan solver** to split drives into:
  - **`HotStripe`** — fast internal SSDs striped proportionally to real speed for parallel read throughput.
  - **`ColdOverflow`** — slower or removable drives (such as USB flash) reserved strictly for overflow and read-only safety.  
  Live latency EWMA automatically shifts weights when a drive gets busy, and you can **hot-add, resize, safe-eject, and auto-reattach** L2 drives without restarting.

- **Power-Loss & Virtual-Machine Safe Coherency**  
  Built for strict data integrity — including unbuffered and paging I/O, sparse files, and virtual machine disks (`.vhdx`):
  - **Kernel write-epoch fencing** prevents stale reads from racing with concurrent writes across `IRP_NOCACHE` and `IRP_PAGING_IO`.
  - **Full mutation invalidation** handles overwrites, appends, `SetEndOfFile` shrink/extend, `FileValidDataLengthInformation`, and mutating FSCTLs such as `FSCTL_SET_ZERO_DATA` (sparse TRIM/discard).
  - **Crash-safe write-back journal** (CRC32) pinned strictly to **fixed internal SSDs** — removable USB drives stay clean and read-only.
  - **NTFS USN Change Journal verification** on startup checks exactly which files changed during an unclean shutdown or power loss, keeping untouched cached data warm while discarding only stale files.

- **Warm Volume Pause & Resume**  
  Need to temporarily disable caching on an HDD? Nova Cache **keeps its L2 SSD blocks warm** instead of wiping gigabytes of cache. When you re-enable the drive, it verifies the **NTFS USN delta** since pause, invalidates only files that actually changed, and instantly restores everything else.

- **Intelligent Caching & Game-Oriented Prefetch**  
  - **S3-FIFO + TinyLFU admission** automatically learns what stays hot and protects the cache from one-off large downloads or file scans.
  - **Automatic file classification** prioritizes games, shaders, executables, and small random metadata while bypassing temporary files, logs, and huge streaming media.
  - **Exact `<64 KB` sub-block caching** persists small game headers, configs, and EOF tails directly in L1 and L2 (index v7) without wasting extra HDD reads.
  - **Adaptive LZ4 compression** compresses compressible assets on SSD to save space, while automatically skipping incompressible game archives/media after consecutive misses so CPU stays free.
  - **L2-first smart prefetching** (`BundleHead`, multi-hop `Markov`, and cluster-aware `Leap`) promotes predicted game assets from SSD to RAM before the game stalls, while yielding gracefully when the HDD is busy.

- **Clean Desktop GUI & Zero-Telemetry Installer**  
  Real-time dashboard built with `egui` featuring Light / Dark / System themes, live kernel hit rate, real speed boost multiplier, per-volume workload profiles (`Games / Hot Random`, `Media / Sequential`, etc.), live L2 backend cards, a **Settings** tab with a Windows Startup shortcut toggle (`Startup\Nova Cache.lnk`), built-in Test Mode controls, a **zero-telemetry Inno Setup installer**, and one-click clean uninstall (`Uninstall-NovaCache.cmd`). No analytics, no tracking, and no background disk profiling logs by default (`telemetry_jsonl = false`).

---

## Requirements & System Limitations

- **Operating System:** Windows 10 or Windows 11 (**64-bit / x64** only).
- **Privileges:** Administrator account (required to install and load the native SCM kernel minifilter `Novacache.sys`).
- **Boot & Driver Signing Mode:** Because `Novacache.sys` is signed with a self-signed certificate (not WHQL / EV kernel-signed), **UEFI Secure Boot must be disabled** in BIOS/UEFI and **Windows Test Mode** (`bcdedit /set testsigning on`) must be enabled.
- **Storage & RAM:** At least **512 MB** of free RAM for L1 (configurable). For L2, use a dedicated SSD/NVMe partition or USB drive — do not place the L2 cache file on the same HDD being accelerated (**NTFS with 64 KB clusters** is ideal).

> **⚠️ Anti-Cheat Compatibility Warning**  
> Strict kernel-level anti-cheats that reject Windows Test Mode or require UEFI Secure Boot — including **Riot Vanguard** (*Valorant*, *League of Legends*), **FACEIT Anti-Cheat**, **EA AntiCheat (EAAC)**, and **Easy Anti-Cheat (EAC) / BattlEye / Ricochet** titles that enforce Test Mode or Secure Boot checks — **will refuse to launch while Test Mode is enabled or Secure Boot is disabled**.  
> Single-player games and titles without Test Mode / Secure Boot enforcement (such as *Path of Exile 2*) work normally. You can return to standard signed boot mode at any time via **Settings → System & Driver Mode → Disable Test Mode & Reboot** or by running **`Uninstall-NovaCache.cmd`** as Administrator.

---

## Quick Start (Prebuilt Release)

1. Download **`NovaCache-v1.1.0-Setup.exe`** (recommended zero-telemetry installer) or the portable **`NovaCache-v1.1.0-win64.zip`** from **[Releases](https://github.com/confeden/Nova-Cache/releases)**.
2. Run the installer (or extract the ZIP to a permanent folder such as `C:\Program Files\NovaCache`). You can optionally enable auto-start via the installer or later in **Settings → Launch Nova Cache on Windows startup**.
3. Launch **`nova-cache-gui.exe`**. Nova Cache checks your boot configuration automatically:
   - If **UEFI Secure Boot** is enabled, it displays step-by-step BIOS/UEFI instructions and a **Reboot into BIOS / UEFI Setup** button (software cannot turn off Secure Boot automatically).
   - Once Secure Boot is disabled, click **Enable Test Mode & Restart PC** directly inside Nova Cache — after confirmation, it installs the signing certificate, enables Test Mode in BCD, **automatically restarts your PC in 5 seconds**, and reopens Nova Cache after boot. *(Optional manual alternative: run `bcdedit /set testsigning on` in an Administrator Command Prompt and reboot.)*
4. Once Test Mode is active, Nova Cache starts `nova-cache-service.exe` and loads the driver automatically.
5. In the GUI:
   - Open **Storage & Cache** to attach one or more SSDs (avoid placing the L2 cache file on the same HDD you are accelerating).
   - Open **Volumes** to enable caching on your HDD drive(s) — takes effect live with no reboot.

> **Tip:** Uninstall cleanly via Windows *Apps & Features*, or run **`Uninstall-NovaCache.cmd`** as Administrator. Managed Test Mode is disabled automatically on uninstall.

---

## Build from Source

Open **Command Prompt as Administrator** in the repository root and run:

```cmd
dev.bat
```

`dev.bat` is idempotent and automatically:
1. Installs the **Rust toolchain** if missing (via [rustup](https://rustup.rs))
2. Detects or installs **Visual Studio Build Tools** (C++ workload) and **WDK**
3. Builds the kernel driver (`Novacache.sys`) via MSBuild
4. Builds the Rust workspace via `cargo`
5. Generates a local self-signed test certificate and signs the driver
6. Starts `nova-cache-service.exe` and `nova-cache-gui.exe`

Use `dev.bat --force` to force a full rebuild.

---

## Configuration

Settings live in `config/nova_cache.toml` (and can be edited live from the GUI):

```toml
[cache]
l1_size_mb = 512           # RAM cache size in MB (increase if you have spare RAM)
block_size_kb = 64         # Fixed 64 KB block size (required by driver)
algorithm = "s3fifo"

[cache.l2]
enable = true
cache_sequential = true
# Single-drive legacy fields (path/size_gb) are supported, or list multiple drives in `backends`:
# backends = [
#   { path = 'X:\l2_cache.dat', size_gb = 100, enabled = true },
#   { path = 'Y:\l2_cache.dat', size_gb = 50, enabled = true },
# ]

[[volumes]]
volume = "D"               # Drive letter to accelerate (no colon)
enabled = true

[game_mode]
enabled = true
priority_boost = 2.0
detect_games = true
```

---

## Repository Structure

```text
crates/
├── nova-cache-core         — S3-FIFO/ARC, TinyLFU, LZ4 codec, L2 pool & placement solver, persistence (index v7 + WAL)
├── nova-cache-service      — Tokio service: ring consumer, flush/journal, L2 writer & rebalancer, USN tracker, IPC
├── nova-cache-gui          — egui desktop dashboard (metrics, volumes, multi-drive L2 management, diagnostics)
├── nova-cache-monitor      — ETW I/O monitor & Leap prefetch pattern detector
├── nova-cache-driver-comm  — Shared-memory protocol mirroring Novacache.h
├── nova-bench              — Benchmarking utility
└── nova-stress             — Stress-testing utility
driver/
└── novacache               — Windows kernel minifilter driver (C, WDK)
config/                     — Default TOML configuration
scripts/                    — Service launch, test, and clean uninstall scripts
.github/workflows/          — Automated CI test, build, online signing & release packaging
```

---

## License

Copyright (c) 2025-2026 **confeden**. All Rights Reserved.

Nova Cache is distributed under a **Proprietary Source-Available License** — you may view, compile, and run unmodified copies strictly for personal, private, non-commercial use. Commercial use, modification, redistribution, reuse in other projects, and AI/ML training are prohibited without prior written permission. See [LICENSE](LICENSE) for full terms.
