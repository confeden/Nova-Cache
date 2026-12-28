/*=====================================================================
  Novacache.h  –  Shared definitions between driver and user-mode
=====================================================================*/

#ifndef _NOVACACHE_H_
#define _NOVACACHE_H_

#include <ntifs.h>
#include <fltKernel.h>
#include <ntstrsafe.h>

#define NOVACACHE_PORT_NAME      L"\\NovaCachePort"

/*=== Simple statistics structure ====================================*/
typedef struct _NOVACACHE_STATS
{
    ULONG64 ReadOperations;
    ULONG64 WriteOperations;
} NOVACACHE_STATS, *PNOVACACHE_STATS;

/*=== Connection Context =============================================*/
#pragma pack(push, 1)
typedef struct _NOVACACHE_CONNECTION_CONTEXT {
    ULONG64 SectionHandle;
    WCHAR EventName[64];
    WCHAR L2Path[260];
} NOVACACHE_CONNECTION_CONTEXT, *PNOVACACHE_CONNECTION_CONTEXT;
#pragma pack(pop)

/*=== Shared Memory Ring Buffer Definitions ===========================*/

typedef struct _SHARED_MEM_BLOCK_DESC {
    ULONG64 SequenceNum;
    ULONG32 VolumeId;
    ULONG32 Flags;
    ULONG64 Offset;
    ULONG32 Length;
    ULONG32 Status;
    ULONG64 PreOpTick;     /* KeQueryPerformanceCounter at IRP arrival */
    ULONG64 PostOpTick;    /* KeQueryPerformanceCounter at IRP completion */
    ULONG64 FileObject;    /* FileObject pointer for L1 cache key matching */
    ULONG32 Crc32;         /* CRC32 of block data (computed by service) */
    ULONG32 Padding;       /* alignment */
} SHARED_MEM_BLOCK_DESC, *PSHARED_MEM_BLOCK_DESC;

/* Shared memory block descriptor flags */
#define SHARED_MEM_FLAG_WRITE_THROUGH  0x00000001  /* Block is from a write operation */
#define SHARED_MEM_FLAG_WRITE_BACK     0x00000002  /* Block is write-back (dirty, not on disk yet) */
#define SHARED_MEM_FLAG_DIRTY          0x00000004  /* Block data is dirty (needs flush) */
#define SHARED_MEM_FLAG_INVALIDATE     0x00000008  /* File is truncated/deleted/renamed (invalidate L1/L2) */

/* I/O classification packed in bits 7:4 of SHARED_MEM_BLOCK_DESC.Flags */
#define SHARED_MEM_IO_CLASS_SHIFT      4
#define SHARED_MEM_IO_CLASS_MASK       0x000000F0

#define SHARED_MEM_FLAG_L2_HIT         0x00000100  /* Kernel served L2 hit; promote block into L1 RAM */
#define SHARED_MEM_FLAG_PAGING_WARM    0x00000200  /* Metadata-only cold IRP_PAGING_IO miss hint (Length=0, no ring payload; service warms via OpenFileById) */
#define SHARED_MEM_FLAG_PAGING_DATA_SECTION 0x00000400  /* Set on PAGING_WARM when FileObject->SectionObjectPointer->DataSectionObject != NULL */

#define IO_CLASS_NORMAL                0  /* Reject-First L2 admission */
#define IO_CLASS_SYSTEM_CODE           1  /* .exe, .dll, .sys, .mui, \Windows\System32\ */
#define IO_CLASS_GAME_AND_SHADER       2  /* Shader caches, game archives, Steam/Epic/GOG */
#define IO_CLASS_SMALL_RANDOM_META     3  /* .sqlite/.db/.ldb/.sst/.json/.ini/.cfg/.xml/... */
#define IO_CLASS_BYPASS_L2             4  /* Browser Cache_Data/Media Cache, .tmp/.log, >=100MB media */

typedef struct _SHARED_MEM_HEADER {
    volatile ULONG64 Head;
    volatile ULONG64 Tail;
    ULONG32 Capacity;       /* cache_capacity — number of cache directory slots */
    ULONG32 BlockSize;
    volatile ULONG32 VolumeBitmap;
    ULONG32 RingCapacity;   /* ring_capacity — number of ring buffer slots */
    ULONG64 PerfCounterFreq; /* KeQueryPerformanceCounter frequency (ticks/sec) */
    volatile ULONG64 CachedHits;  /* driver-side cache hit counter */
    volatile ULONG64 CachedReadsTotal; /* driver-side total read counter */
    volatile ULONG64 CachedWritesTotal; /* driver-side total write counter */
    volatile ULONG32 WriteBackEnabled;  /* 0=write-through, 1=write-back */
    volatile ULONG32 DirtyCount;        /* number of dirty blocks pending flush */
    ULONG32 L2Capacity;                 /* number of slots in L2CacheDirectory */
    ULONG32 Reserved[1];
} SHARED_MEM_HEADER, *PSHARED_MEM_HEADER;

typedef struct _CACHE_DIRECTORY_ENTRY {
    ULONG64 Offset;
    ULONG32 VolumeId;
    ULONG32 SlotIndex;
    volatile ULONG32 Valid;
    ULONG32 Length;
    volatile ULONG64 SequenceNum;  /* generation counter — incremented on every update */
    PVOID FileObject;              /* FileObject pointer — disambiguates same-offset writes from different files */
} CACHE_DIRECTORY_ENTRY, *PCACHE_DIRECTORY_ENTRY;

#define NOVACACHE_MAX_L2_BACKENDS      8

/* CACHE_DIRECTORY_ENTRY.Valid bit layout (zero ABI change):
 *   bit 0:      valid flag (1 = occupied, 0 = empty)
 *   bits 2:1:   saturating 2-bit kernel hit counter (0..3)
 *   bit 3:      LZ4 compressed flag (L2 only: 1 = compressed payload at slot start)
 *   bits 19:4:  compressed byte length (0..65535, L2 only)
 *   bits 22:20: backend ID (0..7, L2 only)
 *   bit 23:     same-byte uniform block flag (1 = entire range filled with FillByte, skip data read)
 *   bits 31:24: fill byte value (0..255, valid when bit 23 is set) */
#define CACHE_DIR_VALID_BIT            0x00000001
#define CACHE_DIR_FREQ_SHIFT           1
#define CACHE_DIR_FREQ_MASK            0x00000006
#define CACHE_DIR_COMPRESSED_BIT       0x00000008
#define CACHE_DIR_COMP_LEN_SHIFT       4
#define CACHE_DIR_COMP_LEN_MASK        0x000FFFF0
#define CACHE_DIR_BACKEND_SHIFT        20
#define CACHE_DIR_BACKEND_MASK         0x00700000
#define CACHE_DIR_SAME_BYTE_BIT        0x00800000u
#define CACHE_DIR_FILL_BYTE_SHIFT      24
#define CACHE_DIR_FILL_BYTE_MASK       0xFF000000u
#define CACHE_DIR_IS_VALID(v)          (((v) & CACHE_DIR_VALID_BIT) != 0)
#define CACHE_DIR_GET_FREQ(v)          (((ULONG32)(v) & CACHE_DIR_FREQ_MASK) >> CACHE_DIR_FREQ_SHIFT)
#define CACHE_DIR_IS_COMPRESSED(v)     (((v) & CACHE_DIR_COMPRESSED_BIT) != 0)
#define CACHE_DIR_GET_COMP_LEN(v)      (((ULONG32)(v) & CACHE_DIR_COMP_LEN_MASK) >> CACHE_DIR_COMP_LEN_SHIFT)
#define CACHE_DIR_GET_BACKEND(v)       (((ULONG32)(v) & CACHE_DIR_BACKEND_MASK) >> CACHE_DIR_BACKEND_SHIFT)
#define CACHE_DIR_IS_SAME_BYTE(v)      (((ULONG32)(v) & CACHE_DIR_SAME_BYTE_BIT) != 0)
#define CACHE_DIR_GET_FILL_BYTE(v)     ((UCHAR)(((ULONG32)(v) & CACHE_DIR_FILL_BYTE_MASK) >> CACHE_DIR_FILL_BYTE_SHIFT))

/*=== Shared-memory telemetry tail (appended after CacheData, 64B-aligned) ===*/
#define NOVACACHE_TELEMETRY_MAGIC   0x4E43544Du
#define NOVACACHE_TELEMETRY_VERSION 3u

typedef struct _SHARED_MEM_TELEMETRY_TAIL {
    volatile ULONG32 Magic;
    ULONG32 Version;
    volatile ULONG64 L1HitIrps;
    volatile ULONG64 L1HitBytes;
    volatile ULONG64 L1HitTicks;
    volatile ULONG64 L2HitIrps;
    volatile ULONG64 L2HitBytes;
    volatile ULONG64 L2HitTicks;
    volatile ULONG64 MissIrps;
    volatile ULONG64 MissBytes;
    volatile ULONG64 MissTicks;
    volatile ULONG64 PhysMissIrps;
    volatile ULONG64 PhysMissBytes;
    volatile ULONG64 PhysMissTicks;
    volatile ULONG64 LargePhysMissBytes;
    volatile ULONG64 LargePhysMissTicks;
    volatile ULONG64 ExternalDiskIoSeq;
    volatile ULONG64 LastExternalIoTick;
    volatile ULONG64 PagingReadIrps;
    volatile ULONG64 PagingReadBytes;
    volatile ULONG64 OversizedReadIrps;
    volatile ULONG64 OversizedReadBytes;
    volatile ULONG64 PagingL1HitIrps;
    volatile ULONG64 PagingL1HitBytes;
    volatile ULONG64 PagingL2HitIrps;
    volatile ULONG64 PagingL2HitBytes;
    volatile ULONG64 PagingWarmChunks;
    volatile ULONG64 PagingBypassIrps;
} SHARED_MEM_TELEMETRY_TAIL, *PSHARED_MEM_TELEMETRY_TAIL;

/*=== Helper macro to get the filter’s instance context ===============*/
#define GET_INSTANCE_CONTEXT(Instance) \
    (PNOVACACHE_INSTANCE_CONTEXT)FltGetInstanceContext(Instance)

#endif // _NOVACACHE_H_
