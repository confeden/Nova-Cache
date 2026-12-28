/*=====================================================================
  Novacache.c  –  Mini-filter driver skeleton
=====================================================================*/

#include "Novacache.h"

/*-------------------------------------------------
   Instance context – we keep simple counters per
   filter instance (i.e. per mounted volume)
-------------------------------------------------*/
typedef struct _NOVACACHE_INSTANCE_CONTEXT {
    ULONG64 ReadOps;
    ULONG64 WriteOps;
    ULONG32 VolumeId;
    WCHAR DriveLetter;
} NOVACACHE_INSTANCE_CONTEXT, *PNOVACACHE_INSTANCE_CONTEXT;

/*-------------------------------------------------
   Global data
-------------------------------------------------*/
PFLT_FILTER gFilterHandle = NULL;
PFLT_PORT gServerPort     = NULL;    // The user-mode communication server port

// Shared Memory State
PVOID gSharedMemSectionObject = NULL;

typedef struct _NOVACACHE_L2_BACKEND {
    HANDLE FileHandle;
    PFILE_OBJECT FileObject;
    FAST_MUTEX Lock;
    volatile LONG RefAndState;        // Bit 31 (0x80000000) = ACTIVE, bits 30:0 = active L2 I/O readers
    volatile PVOID FsContext;         // Cached FsContext (never dereferenced) for self-recursion check
    volatile ULONG32 VolumeId;        // Drive index 0..25 parsed from L2Path (\??\X:\...)
    volatile LONG DetachedByDriver;   // 1 if surprise removal or I/O error tripped auto-detach
    volatile ULONG32 MaxBatchChunks;  // Max chunks per IRP allowed to hit this L2 backend (default 64; slow USB = 2)
    volatile ULONG32 MaxInflight;     // Max concurrent kernel L2 reads on this backend (default 16; slow USB = 4)
    volatile ULONG32 EwmaReadUs;      // Live EWMA L2 read latency in microseconds
    volatile LONGLONG BypassUntilTick; // QPC deadline for temporary HDD fallback when backend stalls
    volatile LONG ConsecutiveSpikes;  // Consecutive >25 ms read spikes before tripping fallback
} NOVACACHE_L2_BACKEND, *PNOVACACHE_L2_BACKEND;

static NOVACACHE_L2_BACKEND gL2Backends[NOVACACHE_MAX_L2_BACKENDS];
static volatile LONG gActiveL2Mask = 0;
volatile PVOID gServiceProcessId = NULL;

volatile PVOID gSharedMemView = NULL;
volatile PSHARED_MEM_HEADER gSharedMemHeader = NULL;
volatile PSHARED_MEM_BLOCK_DESC gSharedMemDescriptors = NULL;
volatile PUCHAR gSharedMemData = NULL;
volatile PCACHE_DIRECTORY_ENTRY gCacheDirectory = NULL;
volatile PCACHE_DIRECTORY_ENTRY gL2CacheDirectory = NULL;
volatile PUCHAR gCacheData = NULL;
volatile PSHARED_MEM_TELEMETRY_TAIL gTelemetryTail = NULL;
static __forceinline VOID NovacacheNoteExternalDiskIo(VOID) {
    PSHARED_MEM_TELEMETRY_TAIL tel = gTelemetryTail;
    if (tel != NULL) {
        InterlockedIncrement64((volatile LONG64 *)&tel->ExternalDiskIoSeq);
        WriteRelease64((volatile LONG64 *)&tel->LastExternalIoTick,
                       KeQueryPerformanceCounter(NULL).QuadPart);
    }
}
ULONG64 gPerfFreq = 0;
ULONG64 gPerfMinPhysTicks = 0;
ULONG64 gPerfMaxIrpTicks = 0;
ULONG64 gPerfMaxL1Ticks = 0;
PKEVENT gSharedMemEvent = NULL;
LONG gSharedMemRefAndState = 0;
SIZE_T gSharedMemViewSize = 0;
#define NOVACACHE_FILE_FENCE_BUCKETS    256
#define NOVACACHE_FILE_FENCE_WAYS       4
#define NOVACACHE_FILE_FENCE_SLOTS      (NOVACACHE_FILE_FENCE_BUCKETS * NOVACACHE_FILE_FENCE_WAYS)
#define NOVACACHE_FAST_INVAL_MAX_BLOCKS 4096

#define NOVACACHE_WRITE_BUCKETS         1024
#define NOVACACHE_MAX_TRACKED_CHUNKS    64

#ifndef FSCTL_SET_ZERO_DATA
#define FSCTL_SET_ZERO_DATA             0x000980C8
#endif
#ifndef FSCTL_DUPLICATE_EXTENTS_TO_FILE
#define FSCTL_DUPLICATE_EXTENTS_TO_FILE 0x00098344
#endif
#ifndef FSCTL_DUPLICATE_EXTENTS_TO_FILE_EX
#define FSCTL_DUPLICATE_EXTENTS_TO_FILE_EX 0x000983E8
#endif
#ifndef FSCTL_OFFLOAD_WRITE
#define FSCTL_OFFLOAD_WRITE             0x0009826C
#endif
#ifndef FSCTL_SET_COMPRESSION
#define FSCTL_SET_COMPRESSION           0x0009C040
#endif
#ifndef FSCTL_FILE_LEVEL_TRIM
#define FSCTL_FILE_LEVEL_TRIM           0x00098208
#endif

typedef struct _NOVACACHE_ZERO_DATA_INFO {
    LARGE_INTEGER FileOffset;
    LARGE_INTEGER BeyondFinalZero;
} NOVACACHE_ZERO_DATA_INFO, *PNOVACACHE_ZERO_DATA_INFO;

static volatile LONG gInflightWriteCount[NOVACACHE_WRITE_BUCKETS];
static volatile LONG gBlockWriteEpoch[NOVACACHE_WRITE_BUCKETS];
static volatile LONG64 gWriteBucketFenceHead[NOVACACHE_WRITE_BUCKETS];

typedef struct _NOVACACHE_FILE_FENCE_ENTRY {
    ULONG64 FileId;
    ULONG32 VolumeId;
    ULONG32 Active;
} NOVACACHE_FILE_FENCE_ENTRY, *PNOVACACHE_FILE_FENCE_ENTRY;

static NOVACACHE_FILE_FENCE_ENTRY gFileFence[NOVACACHE_FILE_FENCE_SLOTS];
EX_PUSH_LOCK gFileFenceLock;
volatile LONG gActiveFileFences = 0;
volatile LONG gFileFenceOverflow = 0;

EX_PUSH_LOCK gRingBufferLock;
FAST_MUTEX gConnectionLock;
#define NOVACACHE_PAGING_L2_WORKERS      4
#define NOVACACHE_PAGING_L2_MAX_QUEUE    16
#define NOVACACHE_PAGING_WARM_MAX_CHUNKS 64

NPAGED_LOOKASIDE_LIST gL2ReadLookaside;
BOOLEAN gL2LookasideInitialized = FALSE;
NPAGED_LOOKASIDE_LIST gReadCtxLookaside;
BOOLEAN gReadCtxLookasideInitialized = FALSE;
NPAGED_LOOKASIDE_LIST gWriteCtxLookaside;
BOOLEAN gWriteCtxLookasideInitialized = FALSE;
NPAGED_LOOKASIDE_LIST gL2AsyncSlotsLookaside;
BOOLEAN gL2AsyncSlotsLookasideInitialized = FALSE;
NPAGED_LOOKASIDE_LIST gPagingL2WorkLookaside;
BOOLEAN gPagingL2WorkLookasideInitialized = FALSE;
NPAGED_LOOKASIDE_LIST gPagingWarmLookaside;
BOOLEAN gPagingWarmLookasideInitialized = FALSE;

KSPIN_LOCK gPagingL2QueueLock;
LIST_ENTRY gPagingL2Queue;
KSEMAPHORE gPagingL2Sem;
volatile LONG gPagingL2Queued = 0;
PETHREAD gPagingL2Threads[NOVACACHE_PAGING_L2_WORKERS];
ULONG32 gPagingL2ThreadCount = 0;

KSPIN_LOCK gPagingWarmQueueLock;
LIST_ENTRY gPagingWarmQueue;
KSEMAPHORE gPagingWarmSem;
volatile LONG gPagingWarmQueuedChunks = 0;
PETHREAD gPagingWarmThread = NULL;
BOOLEAN gPagingWarmThreadStarted = FALSE;

volatile LONG gPagingWorkersStop = 0;
extern POBJECT_TYPE *MmSectionObjectType;

static __forceinline ULONG32
NovacacheHashBucket(ULONG32 VolumeId, ULONG64 FileId, ULONG64 BlockIdx, ULONG32 NumBuckets) {
    ULONG64 h = ((ULONG64)VolumeId << 56) ^ (FileId * 0x9E3779B97F4A7C15ULL) ^ BlockIdx;
    h ^= h >> 30;
    h *= 0xBF58476D1CE4E5B9ULL;
    h ^= h >> 27;
    h *= 0x94D049BB133111EBULL;
    h ^= h >> 31;
    if ((NumBuckets & (NumBuckets - 1)) == 0) {
        return (ULONG32)(h & ((ULONG64)NumBuckets - 1));
    }
    return (ULONG32)(h % (ULONG64)NumBuckets);
}

static __forceinline ULONG64
NovacacheBlockIdx(ULONG64 Offset, ULONG32 BlockSize) {
    return (BlockSize == 65536) ? (Offset >> 16) : (Offset / BlockSize);
}

static __forceinline ULONG64
NovacacheBlockOffset(ULONG64 Offset, ULONG32 BlockSize) {
    return (BlockSize == 65536) ? (Offset & 0xFFFFULL) : (Offset % BlockSize);
}

#ifndef NOVACACHE_TAG
#define NOVACACHE_TAG 'CvoN'
#endif

#define CACHE_BLOCK_SIZE (gSharedMemHeader->BlockSize)

NTSTATUS DriverEntry(PDRIVER_OBJECT DriverObject, PUNICODE_STRING RegistryPath);
NTSTATUS NovacacheInstanceSetup(PCFLT_RELATED_OBJECTS FltObjects, FLT_INSTANCE_SETUP_FLAGS Flags, DEVICE_TYPE VolumeDeviceType, FLT_FILESYSTEM_TYPE VolumeFilesystemType);
VOID NovacacheInstanceTeardownStart(PCFLT_RELATED_OBJECTS FltObjects, FLT_INSTANCE_TEARDOWN_FLAGS Flags);
VOID NovacacheInstanceTeardownComplete(PCFLT_RELATED_OBJECTS FltObjects, FLT_INSTANCE_TEARDOWN_FLAGS Flags);
NTSTATUS NovacacheUnload(FLT_FILTER_UNLOAD_FLAGS Flags);
VOID NovacacheInstanceContextCleanup(PFLT_CONTEXT Context, FLT_CONTEXT_TYPE ContextType);
VOID NovacacheStreamContextCleanup(PFLT_CONTEXT Context, FLT_CONTEXT_TYPE ContextType);
FLT_POSTOP_CALLBACK_STATUS NovacachePostOperationCreate(PFLT_CALLBACK_DATA Data, PCFLT_RELATED_OBJECTS FltObjects, PVOID CompletionContext, FLT_POST_OPERATION_FLAGS Flags);
FLT_PREOP_CALLBACK_STATUS NovacachePreOperationReadWrite(PFLT_CALLBACK_DATA Data, PCFLT_RELATED_OBJECTS FltObjects, PVOID *CompletionContext);
FLT_POSTOP_CALLBACK_STATUS NovacachePostOperationReadWrite(PFLT_CALLBACK_DATA Data, PCFLT_RELATED_OBJECTS FltObjects, PVOID CompletionContext, FLT_POST_OPERATION_FLAGS Flags);
FLT_POSTOP_CALLBACK_STATUS NovacacheSafePostOperationReadWrite(PFLT_CALLBACK_DATA Data, PCFLT_RELATED_OBJECTS FltObjects, PVOID CompletionContext, FLT_POST_OPERATION_FLAGS Flags);
FLT_PREOP_CALLBACK_STATUS NovacachePreOperationWrite(PFLT_CALLBACK_DATA Data, PCFLT_RELATED_OBJECTS FltObjects, PVOID *CompletionContext);
FLT_POSTOP_CALLBACK_STATUS NovacachePostOperationWrite(PFLT_CALLBACK_DATA Data, PCFLT_RELATED_OBJECTS FltObjects, PVOID CompletionContext, FLT_POST_OPERATION_FLAGS Flags);
FLT_POSTOP_CALLBACK_STATUS NovacacheSafePostOperationWrite(PFLT_CALLBACK_DATA Data, PCFLT_RELATED_OBJECTS FltObjects, PVOID CompletionContext, FLT_POST_OPERATION_FLAGS Flags);
FLT_PREOP_CALLBACK_STATUS NovacachePreOperationSetInfo(PFLT_CALLBACK_DATA Data, PCFLT_RELATED_OBJECTS FltObjects, PVOID *CompletionContext);
NTSTATUS NovacachePortConnect(PFLT_PORT ClientPort, PVOID ServerPortCookie, PVOID ConnectionContext, ULONG SizeOfContext, PVOID *ConnectionPortCookie);
VOID NovacachePortDisconnect(PVOID ConnectionCookie);
NTSTATUS NovacachePortMessage(PVOID PortCookie, PVOID InputBuffer, ULONG InputBufferLength, PVOID OutputBuffer, ULONG OutputBufferLength, PULONG ReturnOutputBufferLength);

NTSTATUS
NovacacheGetFileId(
    _In_ PFLT_INSTANCE Instance,
    _In_ PFILE_OBJECT FileObject,
    _In_ BOOLEAN QueryIfMissing,
    _Out_ PULONG64 FileId
    );

typedef struct _NOVACACHE_STREAM_CONTEXT {
    ULONG64 FileId;
    ULONG32 VolumeId;
    BOOLEAN DeleteOnClose;
    UCHAR IoClass;
    UCHAR IoClassSet;
    UCHAR CacheableChecked;
    volatile LONG StreamEpoch;
    volatile LONG StreamModified;
    volatile LONGLONG CachedEof;
    volatile LONG EofValid;
    volatile LONG WholeFileActiveWrites;
} NOVACACHE_STREAM_CONTEXT, *PNOVACACHE_STREAM_CONTEXT;

typedef struct _NOVACACHE_READ_CTX {
    ULONG64 PreOpTick;
    ULONG64 FileId;
    ULONG64 StartChunk;
    PNOVACACHE_STREAM_CONTEXT StreamCtx;
    LONGLONG CachedEof;
    ULONG32 VolumeId;
    ULONG32 NumChunks;
    ULONG32 BlockSize;
    ULONG32 StreamEpochBefore;
    UCHAR IoClass;
    BOOLEAN EofValid;
    BOOLEAN IsPagingIo;
    BOOLEAN IsNestedOuterRead;
    ULONG32 ChunkEpochs[NOVACACHE_MAX_TRACKED_CHUNKS];
} NOVACACHE_READ_CTX, *PNOVACACHE_READ_CTX;

typedef struct _NOVACACHE_PAGING_L2_WORK {
    LIST_ENTRY ListEntry;
    PFLT_CALLBACK_DATA Data;
    PNOVACACHE_STREAM_CONTEXT StreamCtx;
    ULONG64 PreOpTick;
    ULONG64 FileId;
    ULONG64 Offset;
    ULONG64 StartChunk;
    ULONG32 VolumeId;
    ULONG32 Length;
    ULONG32 NumChunks;
    ULONG32 BlockSize;
    ULONG32 StreamEpochBefore;
    UCHAR IoClass;
    ULONG32 ChunkSlots[NOVACACHE_MAX_TRACKED_CHUNKS];
    ULONG32 ChunkWbs[NOVACACHE_MAX_TRACKED_CHUNKS];
    ULONG32 ChunkEpochs[NOVACACHE_MAX_TRACKED_CHUNKS];
} NOVACACHE_PAGING_L2_WORK, *PNOVACACHE_PAGING_L2_WORK;

typedef struct _NOVACACHE_PAGING_WARM_CHUNK {
    LIST_ENTRY ListEntry;
    PNOVACACHE_STREAM_CONTEXT StreamCtx;
    PVOID DataBuf;
    ULONG64 PreOpTick;
    ULONG64 PostOpTick;
    ULONG64 FileId;
    ULONG64 ExactOffset;
    ULONG32 VolumeId;
    ULONG32 CopyLen;
    ULONG32 TotalIrpLen;
    ULONG32 WriteBucket;
    ULONG32 ExpectedBlockEpoch;
    ULONG32 StreamEpochBefore;
    UCHAR IoClass;
    BOOLEAN FromLookaside;
    BOOLEAN RecordMissTelemetry;
} NOVACACHE_PAGING_WARM_CHUNK, *PNOVACACHE_PAGING_WARM_CHUNK;

typedef struct _NOVACACHE_WRITE_CTX {
    ULONG64 PreOpTick;
    ULONG64 FileId;
    ULONG64 StartChunk;
    ULONG32 VolumeId;
    ULONG32 NumChunks;
    ULONG32 PreEpochFirst;
    PNOVACACHE_STREAM_CONTEXT StreamCtx;
    BOOLEAN WholeFile;
    BOOLEAN IsPagingIo;
} NOVACACHE_WRITE_CTX, *PNOVACACHE_WRITE_CTX;

VOID NovacacheWriteToSharedRing(ULONG32 VolumeId, ULONG64 Offset, ULONG32 Length, ULONG32 Flags, ULONG64 PreOpTick, ULONG64 PostOpTick, PVOID FileObject, ULONG32 StreamEpoch, PVOID Data);
BOOLEAN NovacacheWriteToSharedRingEx(ULONG32 VolumeId, ULONG64 Offset, ULONG32 Length, ULONG32 Flags, ULONG64 PreOpTick, ULONG64 PostOpTick, PVOID FileObject, ULONG32 StreamEpoch, PVOID Data, BOOLEAN CheckReadEpoch, ULONG32 WriteBucket, ULONG32 ExpectedBlockEpoch, PNOVACACHE_STREAM_CONTEXT StreamCtx, BOOLEAN SignalEvent, PULONG64 OutWrittenHead);
FLT_PREOP_CALLBACK_STATUS NovacachePreOperationFsControl(PFLT_CALLBACK_DATA Data, PCFLT_RELATED_OBJECTS FltObjects, PVOID *CompletionContext);
FLT_POSTOP_CALLBACK_STATUS NovacachePostOperationFsControl(PFLT_CALLBACK_DATA Data, PCFLT_RELATED_OBJECTS FltObjects, PVOID CompletionContext, FLT_POST_OPERATION_FLAGS Flags);
FLT_POSTOP_CALLBACK_STATUS NovacacheSafePostOperationFsControl(PFLT_CALLBACK_DATA Data, PCFLT_RELATED_OBJECTS FltObjects, PVOID CompletionContext, FLT_POST_OPERATION_FLAGS Flags);

static __forceinline VOID
NovacacheAdvanceBucketFence(
    _In_ ULONG32 WriteBucket,
    _In_ ULONG64 NewHead
    )
{
    ULONG32 wb = WriteBucket % NOVACACHE_WRITE_BUCKETS;
    LONGLONG target = (LONGLONG)NewHead;
    for (;;) {
        LONGLONG cur = ReadAcquire64(&gWriteBucketFenceHead[wb]);
        if ((ULONG64)cur >= NewHead) {
            break;
        }
        if (InterlockedCompareExchange64(&gWriteBucketFenceHead[wb], target, cur) == cur) {
            break;
        }
    }
}

static __forceinline BOOLEAN
NovacacheIsBucketFenced(
    _In_ ULONG32 WriteBucket,
    _In_ ULONG64 CurTail
    )
{
    ULONG32 wb = WriteBucket % NOVACACHE_WRITE_BUCKETS;
    LONGLONG fenceHead = ReadAcquire64(&gWriteBucketFenceHead[wb]);
    return (fenceHead != 0 && CurTail < (ULONG64)fenceHead);
}

static VOID
NovacacheInvalidateBlocksKernel(
    _In_ ULONG32 VolumeId,
    _In_ ULONG64 FileId,
    _In_ ULONG64 StartChunk,
    _In_ ULONG32 NumChunks
    )
{
    PSHARED_MEM_HEADER hdr = gSharedMemHeader;
    if (hdr == NULL || FileId == 0 || NumChunks == 0) {
        return;
    }
    ULONG32 blockSize = hdr->BlockSize;
    if (blockSize == 0) {
        return;
    }
    ULONG32 l1Cap = hdr->Capacity;
    ULONG32 numL1Buckets = l1Cap / 4;
    PCACHE_DIRECTORY_ENTRY l1Dir = gCacheDirectory;
    ULONG32 l2Cap = hdr->L2Capacity;
    ULONG32 numL2Buckets = l2Cap / 4;
    PCACHE_DIRECTORY_ENTRY l2Dir = gL2CacheDirectory;
    PVOID fileObject = (PVOID)FileId;

    for (ULONG32 i = 0; i < NumChunks; i++) {
        ULONG64 b = StartChunk + i;
        if (l1Dir != NULL && numL1Buckets > 0) {
            ULONG32 bucket = NovacacheHashBucket(VolumeId, FileId, b, numL1Buckets);
            ULONG32 base = bucket * 4;
            for (ULONG32 w = 0; w < 4; w++) {
                ULONG32 s = base + w;
                if (s < l1Cap && CACHE_DIR_IS_VALID(l1Dir[s].Valid) &&
                    l1Dir[s].VolumeId == VolumeId &&
                    l1Dir[s].FileObject == fileObject &&
                    (l1Dir[s].Offset / blockSize) == b) {
                    InterlockedExchange((volatile LONG *)&l1Dir[s].Valid, 0);
                }
            }
        }
        if (l2Dir != NULL && numL2Buckets > 0) {
            ULONG32 l2Bucket = NovacacheHashBucket(VolumeId, FileId, b, numL2Buckets);
            ULONG32 base = l2Bucket * 4;
            for (ULONG32 w = 0; w < 4; w++) {
                ULONG32 s = base + w;
                if (s < l2Cap && CACHE_DIR_IS_VALID(l2Dir[s].Valid) &&
                    l2Dir[s].VolumeId == VolumeId &&
                    l2Dir[s].FileObject == fileObject &&
                    (l2Dir[s].Offset / blockSize) == b) {
                    InterlockedExchange((volatile LONG *)&l2Dir[s].Valid, 0);
                }
            }
        }
    }
}

static VOID
NovacacheReleaseWriteCtx(
    _In_ PNOVACACHE_WRITE_CTX Wctx
    )
{
    if (Wctx == NULL) {
        return;
    }
    if (Wctx->WholeFile) {
        if (Wctx->StreamCtx != NULL) {
            InterlockedDecrement(&Wctx->StreamCtx->WholeFileActiveWrites);
            FltReleaseContext(Wctx->StreamCtx);
            Wctx->StreamCtx = NULL;
        }
    } else {
        for (ULONG32 i = 0; i < Wctx->NumChunks; i++) {
            ULONG32 wb = NovacacheHashBucket(Wctx->VolumeId, Wctx->FileId, Wctx->StartChunk + i, NOVACACHE_WRITE_BUCKETS);
            InterlockedIncrement(&gBlockWriteEpoch[wb]);
            InterlockedDecrement(&gInflightWriteCount[wb]);
        }
        if (Wctx->StreamCtx != NULL) {
            FltReleaseContext(Wctx->StreamCtx);
            Wctx->StreamCtx = NULL;
        }
    }
    if (gWriteCtxLookasideInitialized) {
        ExFreeToNPagedLookasideList(&gWriteCtxLookaside, Wctx);
    } else {
        ExFreePoolWithTag(Wctx, NOVACACHE_TAG);
    }
}

static __forceinline VOID
NovacacheFreeReadCtx(
    _In_opt_ PNOVACACHE_READ_CTX Rctx
    )
{
    if (Rctx == NULL) {
        return;
    }
    if (Rctx->StreamCtx != NULL) {
        FltReleaseContext(Rctx->StreamCtx);
        Rctx->StreamCtx = NULL;
    }
    if (gReadCtxLookasideInitialized) {
        ExFreeToNPagedLookasideList(&gReadCtxLookaside, Rctx);
    } else {
        ExFreePoolWithTag(Rctx, NOVACACHE_TAG);
    }
}

static __forceinline VOID
NovacacheTouchDirEntry(
    _Inout_ PCACHE_DIRECTORY_ENTRY Entry
    )
{
    LONG cur = ReadAcquire((volatile LONG *)&Entry->Valid);
    if ((cur & CACHE_DIR_VALID_BIT) == 0) {
        return;
    }
    ULONG32 freq = CACHE_DIR_GET_FREQ(cur);
    if (freq == 3) {
        return;
    }
    LONG next = (cur & ~CACHE_DIR_FREQ_MASK) | ((LONG)(freq + 1) << CACHE_DIR_FREQ_SHIFT);
    InterlockedCompareExchange((volatile LONG *)&Entry->Valid, next, cur);
}

static __forceinline WCHAR
NovacacheAsciiToLower(
    _In_ WCHAR Ch
    )
{
    return (Ch >= L'A' && Ch <= L'Z') ? (WCHAR)(Ch + 32) : Ch;
}

static BOOLEAN
NovacacheUnicodeEqualsI(
    _In_ PCUNICODE_STRING Str,
    _In_ PCWSTR Literal
    )
{
    if (Str == NULL || Str->Buffer == NULL || Literal == NULL) {
        return FALSE;
    }
    ULONG charCount = Str->Length / sizeof(WCHAR);
    ULONG i = 0;
    while (i < charCount && Literal[i] != L'\0') {
        if (NovacacheAsciiToLower(Str->Buffer[i]) != NovacacheAsciiToLower(Literal[i])) {
            return FALSE;
        }
        i++;
    }
    return (i == charCount && Literal[i] == L'\0');
}

static BOOLEAN
NovacacheUnicodeContainsI(
    _In_ PCUNICODE_STRING Haystack,
    _In_ PCWSTR Needle
    )
{
    if (Haystack == NULL || Haystack->Buffer == NULL || Needle == NULL) {
        return FALSE;
    }
    ULONG needleLen = 0;
    while (Needle[needleLen] != L'\0') {
        needleLen++;
    }
    ULONG hayLen = Haystack->Length / sizeof(WCHAR);
    if (needleLen == 0 || hayLen < needleLen) {
        return FALSE;
    }
    ULONG limit = hayLen - needleLen;
    for (ULONG i = 0; i <= limit; i++) {
        ULONG j = 0;
        while (j < needleLen) {
            if (NovacacheAsciiToLower(Haystack->Buffer[i + j]) != NovacacheAsciiToLower(Needle[j])) {
                break;
            }
            j++;
        }
        if (j == needleLen) {
            return TRUE;
        }
    }
    return FALSE;
}

static __forceinline BOOLEAN
NovacacheLowerEquals(
    _In_reads_(Len) const WCHAR *Str,
    _In_ ULONG Len,
    _In_ PCWSTR LowerLiteral
    )
{
    ULONG i = 0;
    while (i < Len && LowerLiteral[i] != L'\0') {
        if (Str[i] != LowerLiteral[i]) {
            return FALSE;
        }
        i++;
    }
    return (i == Len && LowerLiteral[i] == L'\0');
}

static __forceinline BOOLEAN
NovacacheLowerContains(
    _In_reads_(HayLen) const WCHAR *Hay,
    _In_ ULONG HayLen,
    _In_ PCWSTR LowerNeedle
    )
{
    ULONG needleLen = 0;
    while (LowerNeedle[needleLen] != L'\0') {
        needleLen++;
    }
    if (needleLen == 0 || HayLen < needleLen) {
        return FALSE;
    }
    WCHAR first = LowerNeedle[0];
    ULONG limit = HayLen - needleLen;
    for (ULONG i = 0; i <= limit; i++) {
        if (Hay[i] != first) {
            continue;
        }
        ULONG j = 1;
        while (j < needleLen && Hay[i + j] == LowerNeedle[j]) {
            j++;
        }
        if (j == needleLen) {
            return TRUE;
        }
    }
    return FALSE;
}

static UCHAR
NovacacheClassifyFile(
    _In_ PCUNICODE_STRING FullPath,
    _In_opt_ PCUNICODE_STRING Extension,
    _In_ LONGLONG FileSize
    )
{
    static const PCWSTR kBypassExts[] = {
        L"tmp", L"temp", L"crdownload", L"part", L"log", L"jsonl", L"etl", L"dmp",
        L"!qb", L"bc!", L"utpart", L"aria2", L"download"
    };
    static const PCWSTR kBypassPaths[] = {
        L"\\media cache\\", L"\\cachestorage\\", L"\\temp\\", L"\\inetcache\\",
        L"\\$recycle.bin\\", L"\\logs\\"
    };
    static const PCWSTR kLargeMediaExts[] = {
        L"mkv", L"mp4", L"avi", L"mov", L"wmv", L"m2ts", L"webm", L"flv",
        L"ts", L"vob", L"flac", L"wav", L"iso", L"rar", L"7z", L"zip"
    };
    static const PCWSTR kBrowserHttpCachePaths[] = {
        L"\\cache_data\\", L"\\cache2\\"
    };
    static const PCWSTR kGamePaths[] = {
        L"\\dxcache\\", L"\\nv_cache\\", L"\\amd\\dxcache\\", L"\\shadercache\\",
        L"\\steamapps\\", L"\\epic games\\", L"\\gog galaxy\\", L"\\xboxgames\\",
        L"\\riot games\\", L"\\ubisoft game launcher\\", L"\\ea games\\",
        L"\\games\\", L"\\battle.net\\", L"\\wargaming\\", L"\\lesta\\",
        L"\\hoyoverse\\", L"\\rockstar games\\",
        L"\\grinding gear games\\", L"\\path of exile", L"\\bundles2\\",
        L"\\steamlibrary\\", L"\\steam\\steamapps\\", L"\\steam\\depotcache\\",
        L"\\steam\\appcache\\", L"\\shadercachevulkan\\", L"\\shadercached3d12\\",
        L"\\shadercached3d11\\", L"\\vkpipelinecache\\", L"\\mesa_shader_cache\\",
        L"\\amdxc\\", L"\\gpucache\\", L"\\grshadercache\\",
        L"\\graphitedawncache\\", L"\\dawncache\\"
    };
    static const PCWSTR kGameExts[] = {
        L"pso", L"spv", L"dxbc", L"dxil", L"hlsl", L"cso",
        L"pak", L"vpk", L"bsa", L"ba2", L"archive", L"rpf",
        L"assets", L"unity3d", L"bundle", L"ucas", L"utoc",
        L"pck", L"wad", L"forge", L"bdt", L"bhd",
        L"ggpk", L"mpq", L"casc", L"cpk", L"bnk", L"wem",
        L"uasset", L"uexp", L"ubulk", L"upk", L"ress", L"resource",
        L"fsb", L"bank", L"dds", L"ktx2", L"esm", L"esp", L"esl",
        L"vpp_pc", L"str2_pc", L"vk"
    };
    static const PCWSTR kSysCodeExts[] = {
        L"exe", L"dll", L"sys", L"mui", L"ocx", L"cpl", L"pyd", L"node"
    };
    static const PCWSTR kBrowserMetaPaths[] = {
        L"\\code cache\\", L"\\startupcache\\", L"\\user data\\",
        L"\\firefox\\profiles\\", L"\\waterfox\\profiles\\", L"\\librewolf\\profiles\\",
        L"\\zen\\profiles\\", L"\\opera software\\", L"\\vivaldi\\",
        L"\\yandexbrowser\\", L"\\bravesoftware\\", L"\\extensions\\",
        L"\\indexeddb\\", L"\\local storage\\", L"\\session storage\\",
        L"\\service worker\\", L"\\steam\\config\\", L"\\steam\\userdata\\",
        L"\\steam\\htmlcache\\"
    };
    static const PCWSTR kSysCodePaths[] = {
        L"\\windows\\system32\\", L"\\windows\\syswow64\\", L"\\windows\\winsxs\\",
        L"\\program files\\", L"\\program files (x86)\\"
    };
    static const PCWSTR kMetaExts[] = {
        L"sqlite", L"sqlite3", L"db", L"ldb", L"sst", L"json", L"ini", L"cfg",
        L"xml", L"toml", L"yaml", L"yml", L"idx", L"manifest", L"cat", L"nls",
        L"ttf", L"otf", L"woff2",
        L"wasm", L"js", L"css", L"mozlz4", L"jsonlz4", L"vdf", L"acf",
        L"sqlite-wal", L"sqlite-shm", L"db-wal", L"db-shm"
    };

    WCHAR lowerExt[32];
    ULONG extLen = 0;
    BOOLEAN hasExt = FALSE;
    if (Extension != NULL && Extension->Buffer != NULL && Extension->Length > 0) {
        extLen = Extension->Length / sizeof(WCHAR);
        if (extLen < ARRAYSIZE(lowerExt)) {
            hasExt = TRUE;
            for (ULONG i = 0; i < extLen; i++) {
                lowerExt[i] = NovacacheAsciiToLower(Extension->Buffer[i]);
            }
        }
    }

    WCHAR lowerPath[512];
    ULONG pathLen = (FullPath != NULL && FullPath->Buffer != NULL) ? (FullPath->Length / sizeof(WCHAR)) : 0;
    BOOLEAN useLowerPath = (pathLen > 0 && pathLen <= ARRAYSIZE(lowerPath));
    if (useLowerPath) {
        for (ULONG i = 0; i < pathLen; i++) {
            lowerPath[i] = NovacacheAsciiToLower(FullPath->Buffer[i]);
        }
    }

    if (Extension != NULL && Extension->Length > 0) {
        for (ULONG i = 0; i < ARRAYSIZE(kBypassExts); i++) {
            BOOLEAN match = hasExt
                ? NovacacheLowerEquals(lowerExt, extLen, kBypassExts[i])
                : NovacacheUnicodeEqualsI(Extension, kBypassExts[i]);
            if (match) {
                return IO_CLASS_BYPASS_L2;
            }
        }
    }
    for (ULONG i = 0; i < ARRAYSIZE(kBypassPaths); i++) {
        BOOLEAN match = useLowerPath
            ? NovacacheLowerContains(lowerPath, pathLen, kBypassPaths[i])
            : NovacacheUnicodeContainsI(FullPath, kBypassPaths[i]);
        if (match) {
            return IO_CLASS_BYPASS_L2;
        }
    }
    if (Extension != NULL && Extension->Length > 0 && FileSize >= (50LL * 1024 * 1024)) {
        for (ULONG i = 0; i < ARRAYSIZE(kLargeMediaExts); i++) {
            BOOLEAN match = hasExt
                ? NovacacheLowerEquals(lowerExt, extLen, kLargeMediaExts[i])
                : NovacacheUnicodeEqualsI(Extension, kLargeMediaExts[i]);
            if (match) {
                return IO_CLASS_BYPASS_L2;
            }
        }
    }

    for (ULONG i = 0; i < ARRAYSIZE(kBrowserHttpCachePaths); i++) {
        BOOLEAN match = useLowerPath
            ? NovacacheLowerContains(lowerPath, pathLen, kBrowserHttpCachePaths[i])
            : NovacacheUnicodeContainsI(FullPath, kBrowserHttpCachePaths[i]);
        if (match) {
            return IO_CLASS_NORMAL;
        }
    }

    for (ULONG i = 0; i < ARRAYSIZE(kGamePaths); i++) {
        BOOLEAN match = useLowerPath
            ? NovacacheLowerContains(lowerPath, pathLen, kGamePaths[i])
            : NovacacheUnicodeContainsI(FullPath, kGamePaths[i]);
        if (match) {
            return IO_CLASS_GAME_AND_SHADER;
        }
    }
    if (Extension != NULL && Extension->Length > 0) {
        for (ULONG i = 0; i < ARRAYSIZE(kGameExts); i++) {
            BOOLEAN match = hasExt
                ? NovacacheLowerEquals(lowerExt, extLen, kGameExts[i])
                : NovacacheUnicodeEqualsI(Extension, kGameExts[i]);
            if (match) {
                return IO_CLASS_GAME_AND_SHADER;
            }
        }

        for (ULONG i = 0; i < ARRAYSIZE(kSysCodeExts); i++) {
            BOOLEAN match = hasExt
                ? NovacacheLowerEquals(lowerExt, extLen, kSysCodeExts[i])
                : NovacacheUnicodeEqualsI(Extension, kSysCodeExts[i]);
            if (match) {
                return IO_CLASS_SYSTEM_CODE;
            }
        }

        for (ULONG i = 0; i < ARRAYSIZE(kMetaExts); i++) {
            BOOLEAN match = hasExt
                ? NovacacheLowerEquals(lowerExt, extLen, kMetaExts[i])
                : NovacacheUnicodeEqualsI(Extension, kMetaExts[i]);
            if (match) {
                return IO_CLASS_SMALL_RANDOM_META;
            }
        }
    }
    if (FileSize <= (64LL * 1024 * 1024)) {
        for (ULONG i = 0; i < ARRAYSIZE(kBrowserMetaPaths); i++) {
            BOOLEAN match = useLowerPath
                ? NovacacheLowerContains(lowerPath, pathLen, kBrowserMetaPaths[i])
                : NovacacheUnicodeContainsI(FullPath, kBrowserMetaPaths[i]);
            if (match) {
                return IO_CLASS_SMALL_RANDOM_META;
            }
        }
    }

    for (ULONG i = 0; i < ARRAYSIZE(kSysCodePaths); i++) {
        BOOLEAN match = useLowerPath
            ? NovacacheLowerContains(lowerPath, pathLen, kSysCodePaths[i])
            : NovacacheUnicodeContainsI(FullPath, kSysCodePaths[i]);
        if (match) {
            return IO_CLASS_SYSTEM_CODE;
        }
    }

    return IO_CLASS_NORMAL;
}

NTSTATUS
NovacacheGetFileIdAndClass(
    _In_ PFLT_INSTANCE Instance,
    _In_ PFILE_OBJECT FileObject,
    _In_ BOOLEAN QueryIfMissing,
    _Out_ PULONG64 FileId,
    _Out_ PUCHAR IoClass,
    _Out_opt_ PULONG32 StreamEpoch
    )
{
    PNOVACACHE_STREAM_CONTEXT streamCtx = NULL;
    if (Instance == NULL || FileObject == NULL || FileId == NULL || IoClass == NULL) {
        return STATUS_INVALID_PARAMETER;
    }

    NTSTATUS status = FltGetStreamContext(Instance, FileObject, (PFLT_CONTEXT *)&streamCtx);
    if (NT_SUCCESS(status) && streamCtx != NULL) {
        *FileId = streamCtx->FileId;
        *IoClass = streamCtx->IoClass;
        if (StreamEpoch != NULL) {
            *StreamEpoch = (ULONG32)ReadAcquire(&streamCtx->StreamEpoch);
        }
        FltReleaseContext(streamCtx);
        return STATUS_SUCCESS;
    }

    *IoClass = IO_CLASS_NORMAL;
    if (StreamEpoch != NULL) {
        *StreamEpoch = 0;
    }
    return NovacacheGetFileId(Instance, FileObject, QueryIfMissing, FileId);
}

#define NOVACACHE_MAX_ASYNC_L2_BATCH 16

typedef struct _NOVACACHE_L2_ASYNC_BATCH {
    KEVENT DoneEvent;
    volatile LONG Remaining;
} NOVACACHE_L2_ASYNC_BATCH, *PNOVACACHE_L2_ASYNC_BATCH;

typedef struct _NOVACACHE_L2_ASYNC_SLOT {
    PNOVACACHE_L2_ASYNC_BATCH Batch;
    IO_STATUS_BLOCK IoStatus;
    PVOID Buffer;
    PMDL Mdl;
    PIRP Irp;
    PFILE_OBJECT L2Fo;
    ULONG32 BackendId;
    ULONG32 L2DirSlot;
    ULONG64 SeqBefore;
    ULONG64 ChunkOffset;
    ULONG64 ExactStart;
    ULONG64 ChunkStartInRead;
    ULONG64 CopyLen;
    ULONG32 CompLen;
    ULONG32 ReadLen;
    LONGLONG DispatchTick;
    LONGLONG CompleteTick;
    BOOLEAN IsCompressed;
    BOOLEAN FromLookaside;
    BOOLEAN Dispatched;
} NOVACACHE_L2_ASYNC_SLOT, *PNOVACACHE_L2_ASYNC_SLOT;

static NTSTATUS
NovacacheLz4DecompressBlock(
    _In_reads_bytes_(SrcSize) const UCHAR *Src,
    _In_ ULONG32 SrcSize,
    _Out_writes_bytes_(DstCapacity) UCHAR *Dst,
    _In_ ULONG32 DstCapacity,
    _Out_ PULONG32 OutSize
    )
{
    if (Src == NULL || Dst == NULL || OutSize == NULL || SrcSize == 0 || DstCapacity == 0) {
        return STATUS_INVALID_PARAMETER;
    }

    const UCHAR *ip = Src;
    const UCHAR *iend = Src + SrcSize;
    UCHAR *op = Dst;
    UCHAR *oend = Dst + DstCapacity;

    while (ip < iend) {
        UCHAR token = *ip++;
        ULONG32 litLen = (ULONG32)(token >> 4);
        if (litLen == 15) {
            for (;;) {
                if (ip >= iend) {
                    return STATUS_DATA_ERROR;
                }
                UCHAR b = *ip++;
                if (litLen > DstCapacity) {
                    return STATUS_DATA_ERROR;
                }
                litLen += (ULONG32)b;
                if (b != 255) {
                    break;
                }
            }
        }

        if (litLen > (ULONG32)(iend - ip) || litLen > (ULONG32)(oend - op)) {
            return STATUS_DATA_ERROR;
        }
        if (litLen > 0) {
            RtlCopyMemory(op, ip, litLen);
            ip += litLen;
            op += litLen;
        }

        if (ip >= iend) {
            break;
        }

        if ((ULONG32)(iend - ip) < 2) {
            return STATUS_DATA_ERROR;
        }
        ULONG32 matchOff = (ULONG32)ip[0] | ((ULONG32)ip[1] << 8);
        ip += 2;
        if (matchOff == 0 || matchOff > (ULONG32)(op - Dst)) {
            return STATUS_DATA_ERROR;
        }

        ULONG32 matchLen = (ULONG32)(token & 0x0F) + 4;
        if ((token & 0x0F) == 15) {
            for (;;) {
                if (ip >= iend) {
                    return STATUS_DATA_ERROR;
                }
                UCHAR b = *ip++;
                if (matchLen > DstCapacity) {
                    return STATUS_DATA_ERROR;
                }
                matchLen += (ULONG32)b;
                if (b != 255) {
                    break;
                }
            }
        }

        if (matchLen > (ULONG32)(oend - op)) {
            return STATUS_DATA_ERROR;
        }

        const UCHAR *matchSrc = op - matchOff;
        if (matchOff >= matchLen) {
            RtlCopyMemory(op, matchSrc, matchLen);
        } else if (matchOff >= 8) {
            ULONG32 m = 0;
            while (m + 8 <= matchLen) {
                RtlCopyMemory(op + m, matchSrc + m, 8);
                m += 8;
            }
            while (m < matchLen) {
                op[m] = matchSrc[m];
                m++;
            }
        } else {
            for (ULONG32 m = 0; m < matchLen; m++) {
                op[m] = matchSrc[m];
            }
        }
        op += matchLen;
    }

    *OutSize = (ULONG32)(op - Dst);
    return STATUS_SUCCESS;
}

static NTSTATUS
NovacacheL2AsyncReadCompletion(
    _In_ PDEVICE_OBJECT DeviceObject,
    _In_ PIRP Irp,
    _In_reads_opt_(_Inexpressible_("varies")) PVOID Context
    )
{
    UNREFERENCED_PARAMETER(DeviceObject);
    PNOVACACHE_L2_ASYNC_SLOT slot = (PNOVACACHE_L2_ASYNC_SLOT)Context;
    if (slot != NULL) {
        slot->CompleteTick = KeQueryPerformanceCounter(NULL).QuadPart;
        slot->IoStatus = Irp->IoStatus;
        if (InterlockedDecrement(&slot->Batch->Remaining) == 0) {
            KeSetEvent(&slot->Batch->DoneEvent, IO_NO_INCREMENT, FALSE);
        }
    }
    return STATUS_MORE_PROCESSING_REQUIRED;
}

VOID
NovacacheSetStreamEof(
    _In_ PFLT_INSTANCE Instance,
    _In_ PFILE_OBJECT FileObject,
    _In_ LONGLONG NewEof,
    _In_ BOOLEAN ExtendOnly
    )
{
    PNOVACACHE_STREAM_CONTEXT streamCtx = NULL;
    if (!NT_SUCCESS(FltGetStreamContext(Instance, FileObject, (PFLT_CONTEXT *)&streamCtx)) || streamCtx == NULL) {
        return;
    }

    if (ExtendOnly) {
        if (ReadAcquire(&streamCtx->EofValid) != 0) {
            for (;;) {
                LONGLONG cur = ReadAcquire64(&streamCtx->CachedEof);
                if (NewEof <= cur) {
                    break;
                }
                if (InterlockedCompareExchange64(&streamCtx->CachedEof, NewEof, cur) == cur) {
                    break;
                }
            }
        }
    } else {
        InterlockedExchange64(&streamCtx->CachedEof, NewEof);
        InterlockedExchange(&streamCtx->EofValid, 1);
    }

    FltReleaseContext(streamCtx);
}

VOID
NovacacheInvalidateStreamEof(
    _In_ PFLT_INSTANCE Instance,
    _In_ PFILE_OBJECT FileObject
    )
{
    PNOVACACHE_STREAM_CONTEXT streamCtx = NULL;
    if (NT_SUCCESS(FltGetStreamContext(Instance, FileObject, (PFLT_CONTEXT *)&streamCtx)) && streamCtx != NULL) {
        InterlockedExchange(&streamCtx->EofValid, 0);
        FltReleaseContext(streamCtx);
    }
}

NTSTATUS
NovacacheGetStreamInfo(
    _In_ PFLT_INSTANCE Instance,
    _In_ PFILE_OBJECT FileObject,
    _In_ BOOLEAN QueryIfMissing,
    _Out_ PULONG64 FileId,
    _Out_ PLONGLONG CachedEof,
    _Out_ PBOOLEAN EofValid
    )
{
    PNOVACACHE_STREAM_CONTEXT streamCtx = NULL;
    if (Instance == NULL || FileObject == NULL || FileId == NULL || CachedEof == NULL || EofValid == NULL) {
        return STATUS_INVALID_PARAMETER;
    }

    NTSTATUS status = FltGetStreamContext(Instance, FileObject, (PFLT_CONTEXT *)&streamCtx);
    if (NT_SUCCESS(status) && streamCtx != NULL) {
        *FileId = streamCtx->FileId;
        *EofValid = (ReadAcquire(&streamCtx->EofValid) != 0);
        *CachedEof = *EofValid ? ReadAcquire64(&streamCtx->CachedEof) : 0;
        FltReleaseContext(streamCtx);
        return STATUS_SUCCESS;
    }

    *CachedEof = 0;
    *EofValid = FALSE;
    return NovacacheGetFileId(Instance, FileObject, QueryIfMissing, FileId);
}


const FLT_CONTEXT_REGISTRATION ContextRegistration[] = {
    { FLT_INSTANCE_CONTEXT,
      0,
      NovacacheInstanceContextCleanup,
      sizeof(NOVACACHE_INSTANCE_CONTEXT),
      NOVACACHE_TAG },
    { FLT_STREAM_CONTEXT,
      0,
      NovacacheStreamContextCleanup,
      sizeof(NOVACACHE_STREAM_CONTEXT),
      NOVACACHE_TAG },
    { FLT_CONTEXT_END }
};

const FLT_OPERATION_REGISTRATION Callbacks[] = {
    { IRP_MJ_CREATE,
      0,
      NULL,
      NovacachePostOperationCreate },
    { IRP_MJ_READ,
      0,
      NovacachePreOperationReadWrite,
      NovacachePostOperationReadWrite },
    { IRP_MJ_WRITE,
      0,
      NovacachePreOperationWrite,
      NovacachePostOperationWrite },
    { IRP_MJ_SET_INFORMATION,
      0,
      NovacachePreOperationSetInfo,
      NULL },
    { IRP_MJ_FILE_SYSTEM_CONTROL,
      0,
      NovacachePreOperationFsControl,
      NovacachePostOperationFsControl },
    { IRP_MJ_OPERATION_END }
};

const FLT_REGISTRATION FilterRegistration = {
    sizeof( FLT_REGISTRATION ),
    FLT_REGISTRATION_VERSION,
    0,                       // Flags
    ContextRegistration,     // Context
    Callbacks,               // Operation callbacks
    NovacacheUnload,         // FilterUnload
    NovacacheInstanceSetup,  // InstanceSetup
    NULL,                    // InstanceQueryTeardown
    NovacacheInstanceTeardownStart, // InstanceTeardownStart
    NovacacheInstanceTeardownComplete, // InstanceTeardownComplete
    NULL,                    // GenerateFileName
    NULL,                    // NormalizeNameComponent
    NULL                     // NormalizeContextCleanup
};

#define ACTIVE_BIT   0x80000000

BOOLEAN AcquireSharedMemReference(VOID) {
    LONG state = InterlockedIncrement(&gSharedMemRefAndState);
    if ((state & ACTIVE_BIT) == 0) {
        InterlockedDecrement(&gSharedMemRefAndState);
        return FALSE;
    }
    return TRUE;
}

VOID ReleaseSharedMemReference(VOID) {
    InterlockedDecrement(&gSharedMemRefAndState);
}

BOOLEAN IsVolumeEnabled(ULONG32 volId) {
    if (AcquireSharedMemReference()) {
        BOOLEAN enabled = FALSE;
        if (gSharedMemHeader) {
            if (volId < 32) {
                enabled = (gSharedMemHeader->VolumeBitmap & (1 << volId)) != 0;
            }
        }
        ReleaseSharedMemReference();
        return enabled;
    }
    return FALSE;
}

BOOLEAN NovacacheIsCacheableFileObjectFast(
    PCFLT_RELATED_OBJECTS FltObjects,
    _In_opt_ PNOVACACHE_STREAM_CONTEXT StreamCtx
    ) {
    if (FltObjects->FileObject == NULL) return FALSE;

    PFILE_OBJECT fo = FltObjects->FileObject;

    if (FlagOn(fo->Flags, FO_VOLUME_OPEN | FO_DIRECT_DEVICE_OPEN)) {
        return FALSE;
    }

    if (ReadAcquire(&gActiveL2Mask) != 0 && fo->FsContext != NULL) {
        for (ULONG32 bi = 0; bi < NOVACACHE_MAX_L2_BACKENDS; bi++) {
            PVOID l2Fs = ReadPointerAcquire(&gL2Backends[bi].FsContext);
            if (l2Fs != NULL && fo->FsContext == l2Fs) {
                return FALSE;
            }
        }
    }

    if (StreamCtx != NULL && StreamCtx->CacheableChecked != 0) {
        return TRUE;
    }

    if (KeGetCurrentIrql() == PASSIVE_LEVEL) {
        if (fo->FileName.Length == 0 || fo->FileName.Buffer == NULL) {
            return FALSE;
        }

        PWCH buf = fo->FileName.Buffer;
        USHORT len = fo->FileName.Length / sizeof(WCHAR);
        for (USHORT i = 0; i < len; i++) {
            if (buf[i] == L'$') {
                return FALSE;
            }
        }

        USHORT lastSep = 0;
        for (USHORT i = len; i > 0; i--) {
            if (buf[i - 1] == L'\\' || buf[i - 1] == L'/') {
                lastSep = i;
                break;
            }
        }
        PWCH fname = buf + lastSep;
        USHORT fnameLen = len - lastSep;

        if (fnameLen > 0) {
            UNICODE_STRING name;
            name.Buffer = fname;
            name.Length = (USHORT)(fnameLen * sizeof(WCHAR));
            name.MaximumLength = name.Length;

            UNICODE_STRING pf, hf, sf;
            RtlInitUnicodeString(&pf, L"pagefile.sys");
            RtlInitUnicodeString(&hf, L"hiberfil.sys");
            RtlInitUnicodeString(&sf, L"swapfile.sys");

            if (RtlEqualUnicodeString(&name, &pf, TRUE) ||
                RtlEqualUnicodeString(&name, &hf, TRUE) ||
                RtlEqualUnicodeString(&name, &sf, TRUE)) {
                return FALSE;
            }
        }
    }

    return TRUE;
}

static __forceinline BOOLEAN NovacacheIsCacheableFileObject(PCFLT_RELATED_OBJECTS FltObjects) {
    return NovacacheIsCacheableFileObjectFast(FltObjects, NULL);
}

static VOID
NovacachePagingL2WorkerThread(
    _In_ PVOID Context
    );

static VOID
NovacachePagingWarmWorkerThread(
    _In_ PVOID Context
    );

static VOID
NovacacheStopPagingWorkers(VOID)
{
    InterlockedExchange(&gPagingWorkersStop, 1);

    if (gPagingL2ThreadCount > 0) {
        KeReleaseSemaphore(&gPagingL2Sem, IO_NO_INCREMENT, (LONG)gPagingL2ThreadCount, FALSE);
        for (ULONG32 i = 0; i < gPagingL2ThreadCount; i++) {
            if (gPagingL2Threads[i] != NULL) {
                KeWaitForSingleObject(gPagingL2Threads[i], Executive, KernelMode, FALSE, NULL);
                ObDereferenceObject(gPagingL2Threads[i]);
                gPagingL2Threads[i] = NULL;
            }
        }
        gPagingL2ThreadCount = 0;
    }

    if (gPagingWarmThreadStarted && gPagingWarmThread != NULL) {
        KeReleaseSemaphore(&gPagingWarmSem, IO_NO_INCREMENT, 1, FALSE);
        KeWaitForSingleObject(gPagingWarmThread, Executive, KernelMode, FALSE, NULL);
        ObDereferenceObject(gPagingWarmThread);
        gPagingWarmThread = NULL;
        gPagingWarmThreadStarted = FALSE;
    }
}

static NTSTATUS
NovacacheStartPagingWorkers(VOID)
{
    KeInitializeSpinLock(&gPagingL2QueueLock);
    InitializeListHead(&gPagingL2Queue);
    KeInitializeSemaphore(&gPagingL2Sem, 0, MAXLONG);
    InterlockedExchange(&gPagingL2Queued, 0);
    RtlZeroMemory(gPagingL2Threads, sizeof(gPagingL2Threads));
    gPagingL2ThreadCount = 0;

    KeInitializeSpinLock(&gPagingWarmQueueLock);
    InitializeListHead(&gPagingWarmQueue);
    KeInitializeSemaphore(&gPagingWarmSem, 0, MAXLONG);
    InterlockedExchange(&gPagingWarmQueuedChunks, 0);
    gPagingWarmThread = NULL;
    gPagingWarmThreadStarted = FALSE;

    InterlockedExchange(&gPagingWorkersStop, 0);

    for (ULONG32 i = 0; i < NOVACACHE_PAGING_L2_WORKERS; i++) {
        HANDLE hThread = NULL;
        NTSTATUS st = PsCreateSystemThread(
            &hThread,
            THREAD_ALL_ACCESS,
            NULL,
            NULL,
            NULL,
            NovacachePagingL2WorkerThread,
            NULL
        );
        if (!NT_SUCCESS(st)) {
            NovacacheStopPagingWorkers();
            return st;
        }
        PETHREAD threadObj = NULL;
        st = ObReferenceObjectByHandle(
            hThread,
            THREAD_ALL_ACCESS,
            *PsThreadType,
            KernelMode,
            (PVOID *)&threadObj,
            NULL
        );
        ZwClose(hThread);
        if (!NT_SUCCESS(st) || threadObj == NULL) {
            NovacacheStopPagingWorkers();
            return NT_SUCCESS(st) ? STATUS_UNSUCCESSFUL : st;
        }
        gPagingL2Threads[gPagingL2ThreadCount++] = threadObj;
    }

    {
        HANDLE hThread = NULL;
        NTSTATUS st = PsCreateSystemThread(
            &hThread,
            THREAD_ALL_ACCESS,
            NULL,
            NULL,
            NULL,
            NovacachePagingWarmWorkerThread,
            NULL
        );
        if (!NT_SUCCESS(st)) {
            NovacacheStopPagingWorkers();
            return st;
        }
        PETHREAD threadObj = NULL;
        st = ObReferenceObjectByHandle(
            hThread,
            THREAD_ALL_ACCESS,
            *PsThreadType,
            KernelMode,
            (PVOID *)&threadObj,
            NULL
        );
        ZwClose(hThread);
        if (!NT_SUCCESS(st) || threadObj == NULL) {
            NovacacheStopPagingWorkers();
            return NT_SUCCESS(st) ? STATUS_UNSUCCESSFUL : st;
        }
        gPagingWarmThread = threadObj;
        gPagingWarmThreadStarted = TRUE;
    }

    return STATUS_SUCCESS;
}

NTSTATUS DriverEntry(PDRIVER_OBJECT DriverObject, PUNICODE_STRING RegistryPath) {
    UNREFERENCED_PARAMETER(RegistryPath);
    NTSTATUS status;

    ExInitializeDriverRuntime(DrvRtPoolNxOptIn);
    ExInitializePushLock(&gRingBufferLock);
    ExInitializePushLock(&gFileFenceLock);
    RtlZeroMemory(gFileFence, sizeof(gFileFence));
    RtlZeroMemory((PVOID)gInflightWriteCount, sizeof(gInflightWriteCount));
    RtlZeroMemory((PVOID)gBlockWriteEpoch, sizeof(gBlockWriteEpoch));
    RtlZeroMemory((PVOID)gWriteBucketFenceHead, sizeof(gWriteBucketFenceHead));
    InterlockedExchange(&gActiveFileFences, 0);
    InterlockedExchange(&gFileFenceOverflow, 0);
    ExInitializeFastMutex(&gConnectionLock);
    RtlZeroMemory(gL2Backends, sizeof(gL2Backends));
    for (ULONG32 bi = 0; bi < NOVACACHE_MAX_L2_BACKENDS; bi++) {
        ExInitializeFastMutex(&gL2Backends[bi].Lock);
        gL2Backends[bi].VolumeId = 0xFFFFFFFF;
    }
    ExInitializeNPagedLookasideList(&gL2ReadLookaside, NULL, NULL, POOL_NX_ALLOCATION, 65536, NOVACACHE_TAG, 0);
    gL2LookasideInitialized = TRUE;
    ExInitializeNPagedLookasideList(&gReadCtxLookaside, NULL, NULL, POOL_NX_ALLOCATION, sizeof(NOVACACHE_READ_CTX), NOVACACHE_TAG, 0);
    gReadCtxLookasideInitialized = TRUE;
    ExInitializeNPagedLookasideList(&gWriteCtxLookaside, NULL, NULL, POOL_NX_ALLOCATION, sizeof(NOVACACHE_WRITE_CTX), NOVACACHE_TAG, 0);
    gWriteCtxLookasideInitialized = TRUE;
    ExInitializeNPagedLookasideList(&gL2AsyncSlotsLookaside, NULL, NULL, POOL_NX_ALLOCATION, NOVACACHE_MAX_ASYNC_L2_BATCH * sizeof(NOVACACHE_L2_ASYNC_SLOT), NOVACACHE_TAG, 0);
    gL2AsyncSlotsLookasideInitialized = TRUE;
    ExInitializeNPagedLookasideList(&gPagingL2WorkLookaside, NULL, NULL, POOL_NX_ALLOCATION, sizeof(NOVACACHE_PAGING_L2_WORK), NOVACACHE_TAG, 0);
    gPagingL2WorkLookasideInitialized = TRUE;
    ExInitializeNPagedLookasideList(&gPagingWarmLookaside, NULL, NULL, POOL_NX_ALLOCATION, sizeof(NOVACACHE_PAGING_WARM_CHUNK), NOVACACHE_TAG, 0);
    gPagingWarmLookasideInitialized = TRUE;

    status = FltRegisterFilter(DriverObject, &FilterRegistration, &gFilterHandle);
    if (!NT_SUCCESS(status)) {
        if (gPagingWarmLookasideInitialized) {
            ExDeleteNPagedLookasideList(&gPagingWarmLookaside);
            gPagingWarmLookasideInitialized = FALSE;
        }
        if (gPagingL2WorkLookasideInitialized) {
            ExDeleteNPagedLookasideList(&gPagingL2WorkLookaside);
            gPagingL2WorkLookasideInitialized = FALSE;
        }
        if (gL2AsyncSlotsLookasideInitialized) {
            ExDeleteNPagedLookasideList(&gL2AsyncSlotsLookaside);
            gL2AsyncSlotsLookasideInitialized = FALSE;
        }
        if (gWriteCtxLookasideInitialized) {
            ExDeleteNPagedLookasideList(&gWriteCtxLookaside);
            gWriteCtxLookasideInitialized = FALSE;
        }
        if (gReadCtxLookasideInitialized) {
            ExDeleteNPagedLookasideList(&gReadCtxLookaside);
            gReadCtxLookasideInitialized = FALSE;
        }
        if (gL2LookasideInitialized) {
            ExDeleteNPagedLookasideList(&gL2ReadLookaside);
            gL2LookasideInitialized = FALSE;
        }
        return status;
    }

    UNICODE_STRING portName;
    OBJECT_ATTRIBUTES oa;
    PSECURITY_DESCRIPTOR sd;

    status = FltBuildDefaultSecurityDescriptor(&sd, FLT_PORT_ALL_ACCESS);
    if (NT_SUCCESS(status)) {
        RtlInitUnicodeString(&portName, L"\\NovaCachePort");
        InitializeObjectAttributes(&oa, &portName, OBJ_KERNEL_HANDLE | OBJ_CASE_INSENSITIVE, NULL, sd);

        status = FltCreateCommunicationPort(
            gFilterHandle,
            &gServerPort,
            &oa,
            NULL,
            NovacachePortConnect,
            NovacachePortDisconnect,
            NovacachePortMessage,
            1
        );
        FltFreeSecurityDescriptor(sd);
    }

    if (!NT_SUCCESS(status)) {
        FltUnregisterFilter(gFilterHandle);
        if (gPagingWarmLookasideInitialized) {
            ExDeleteNPagedLookasideList(&gPagingWarmLookaside);
            gPagingWarmLookasideInitialized = FALSE;
        }
        if (gPagingL2WorkLookasideInitialized) {
            ExDeleteNPagedLookasideList(&gPagingL2WorkLookaside);
            gPagingL2WorkLookasideInitialized = FALSE;
        }
        if (gL2AsyncSlotsLookasideInitialized) {
            ExDeleteNPagedLookasideList(&gL2AsyncSlotsLookaside);
            gL2AsyncSlotsLookasideInitialized = FALSE;
        }
        if (gWriteCtxLookasideInitialized) {
            ExDeleteNPagedLookasideList(&gWriteCtxLookaside);
            gWriteCtxLookasideInitialized = FALSE;
        }
        if (gReadCtxLookasideInitialized) {
            ExDeleteNPagedLookasideList(&gReadCtxLookaside);
            gReadCtxLookasideInitialized = FALSE;
        }
        if (gL2LookasideInitialized) {
            ExDeleteNPagedLookasideList(&gL2ReadLookaside);
            gL2LookasideInitialized = FALSE;
        }
        return status;
    }

    status = NovacacheStartPagingWorkers();
    if (!NT_SUCCESS(status)) {
        FltCloseCommunicationPort(gServerPort);
        FltUnregisterFilter(gFilterHandle);
        if (gPagingWarmLookasideInitialized) {
            ExDeleteNPagedLookasideList(&gPagingWarmLookaside);
            gPagingWarmLookasideInitialized = FALSE;
        }
        if (gPagingL2WorkLookasideInitialized) {
            ExDeleteNPagedLookasideList(&gPagingL2WorkLookaside);
            gPagingL2WorkLookasideInitialized = FALSE;
        }
        if (gL2AsyncSlotsLookasideInitialized) {
            ExDeleteNPagedLookasideList(&gL2AsyncSlotsLookaside);
            gL2AsyncSlotsLookasideInitialized = FALSE;
        }
        if (gWriteCtxLookasideInitialized) {
            ExDeleteNPagedLookasideList(&gWriteCtxLookaside);
            gWriteCtxLookasideInitialized = FALSE;
        }
        if (gReadCtxLookasideInitialized) {
            ExDeleteNPagedLookasideList(&gReadCtxLookaside);
            gReadCtxLookasideInitialized = FALSE;
        }
        if (gL2LookasideInitialized) {
            ExDeleteNPagedLookasideList(&gL2ReadLookaside);
            gL2LookasideInitialized = FALSE;
        }
        return status;
    }

    status = FltStartFiltering(gFilterHandle);
    if (!NT_SUCCESS(status)) {
        FltCloseCommunicationPort(gServerPort);
        FltUnregisterFilter(gFilterHandle);
        NovacacheStopPagingWorkers();
        if (gPagingWarmLookasideInitialized) {
            ExDeleteNPagedLookasideList(&gPagingWarmLookaside);
            gPagingWarmLookasideInitialized = FALSE;
        }
        if (gPagingL2WorkLookasideInitialized) {
            ExDeleteNPagedLookasideList(&gPagingL2WorkLookaside);
            gPagingL2WorkLookasideInitialized = FALSE;
        }
        if (gL2AsyncSlotsLookasideInitialized) {
            ExDeleteNPagedLookasideList(&gL2AsyncSlotsLookaside);
            gL2AsyncSlotsLookasideInitialized = FALSE;
        }
        if (gWriteCtxLookasideInitialized) {
            ExDeleteNPagedLookasideList(&gWriteCtxLookaside);
            gWriteCtxLookasideInitialized = FALSE;
        }
        if (gReadCtxLookasideInitialized) {
            ExDeleteNPagedLookasideList(&gReadCtxLookaside);
            gReadCtxLookasideInitialized = FALSE;
        }
        if (gL2LookasideInitialized) {
            ExDeleteNPagedLookasideList(&gL2ReadLookaside);
            gL2LookasideInitialized = FALSE;
        }
    }

    return status;
}

NTSTATUS NovacacheUnload(FLT_FILTER_UNLOAD_FLAGS Flags) {
    UNREFERENCED_PARAMETER(Flags);

    if (gServerPort) {
        FltCloseCommunicationPort(gServerPort);
        gServerPort = NULL;
    }
    if (gFilterHandle) {
        FltUnregisterFilter(gFilterHandle);
        gFilterHandle = NULL;
    }
    NovacacheStopPagingWorkers();
    if (gPagingWarmLookasideInitialized) {
        ExDeleteNPagedLookasideList(&gPagingWarmLookaside);
        gPagingWarmLookasideInitialized = FALSE;
    }
    if (gPagingL2WorkLookasideInitialized) {
        ExDeleteNPagedLookasideList(&gPagingL2WorkLookaside);
        gPagingL2WorkLookasideInitialized = FALSE;
    }
    if (gL2AsyncSlotsLookasideInitialized) {
        ExDeleteNPagedLookasideList(&gL2AsyncSlotsLookaside);
        gL2AsyncSlotsLookasideInitialized = FALSE;
    }
    if (gWriteCtxLookasideInitialized) {
        ExDeleteNPagedLookasideList(&gWriteCtxLookaside);
        gWriteCtxLookasideInitialized = FALSE;
    }
    if (gReadCtxLookasideInitialized) {
        ExDeleteNPagedLookasideList(&gReadCtxLookaside);
        gReadCtxLookasideInitialized = FALSE;
    }
    if (gL2LookasideInitialized) {
        ExDeleteNPagedLookasideList(&gL2ReadLookaside);
        gL2LookasideInitialized = FALSE;
    }
    return STATUS_SUCCESS;
}

NTSTATUS NovacacheInstanceSetup(
    _In_ PCFLT_RELATED_OBJECTS FltObjects,
    _In_ FLT_INSTANCE_SETUP_FLAGS Flags,
    _In_ DEVICE_TYPE VolumeDeviceType,
    _In_ FLT_FILESYSTEM_TYPE VolumeFilesystemType
) {
    UNREFERENCED_PARAMETER(Flags);
    UNREFERENCED_PARAMETER(VolumeFilesystemType);

    if (VolumeDeviceType != FILE_DEVICE_DISK_FILE_SYSTEM) {
        return STATUS_FLT_DO_NOT_ATTACH;
    }

    // L2 cache file opening has been moved to NovacachePortConnect

    PNOVACACHE_INSTANCE_CONTEXT ctx = NULL;
    NTSTATUS status = FltAllocateContext(FltObjects->Filter, FLT_INSTANCE_CONTEXT, sizeof(NOVACACHE_INSTANCE_CONTEXT), NonPagedPoolNx, (PFLT_CONTEXT *)&ctx);
    if (NT_SUCCESS(status)) {
        RtlZeroMemory(ctx, sizeof(NOVACACHE_INSTANCE_CONTEXT));
        
        ctx->VolumeId = 0xFFFFFFFF; // Unknown until DOS drive letter is resolved
        ctx->DriveLetter = L'\0';
        
        PDEVICE_OBJECT devObj = NULL;
        status = FltGetDiskDeviceObject(FltObjects->Volume, &devObj);
        if (NT_SUCCESS(status) && devObj != NULL) {
            UNICODE_STRING dosName;
            status = IoVolumeDeviceToDosName(devObj, &dosName);
            if (NT_SUCCESS(status)) {
                USHORT len = dosName.Length / sizeof(WCHAR);
                for (USHORT i = 0; i < len; i++) {
                    if (dosName.Buffer[i] == L':' && i > 0) {
                        WCHAR ch = dosName.Buffer[i - 1];
                        if ((ch >= L'A' && ch <= L'Z') || (ch >= L'a' && ch <= L'z')) {
                            ctx->DriveLetter = ch;
                            if (ch >= L'A' && ch <= L'Z') {
                                ctx->VolumeId = (ULONG32)(ch - L'A');
                            } else {
                                ctx->VolumeId = (ULONG32)(ch - L'a');
                            }
                            KdPrint(("Novacache: Auto-detected VolumeId=%lu, DriveLetter=%wc for device %wZ\n", 
                                     ctx->VolumeId, ctx->DriveLetter, &dosName));
                        }
                        break;
                    }
                }
                ExFreePool(dosName.Buffer);
            }
            ObDereferenceObject(devObj);
        }
        
        status = FltSetInstanceContext(FltObjects->Instance, FLT_SET_CONTEXT_KEEP_IF_EXISTS, ctx, NULL);
        FltReleaseContext(ctx);
        return STATUS_SUCCESS;
    }
    return status;
}

BOOLEAN AcquireSharedMemReference(VOID);
VOID ReleaseSharedMemReference(VOID);

static BOOLEAN
AcquireL2BackendReference(
    _In_ ULONG32 BackendId,
    _Out_ PFILE_OBJECT *OutFileObject
    )
{
    if (BackendId >= NOVACACHE_MAX_L2_BACKENDS) {
        *OutFileObject = NULL;
        return FALSE;
    }
    PNOVACACHE_L2_BACKEND b = &gL2Backends[BackendId];
    LONG cur;
    for (;;) {
        cur = ReadAcquire(&b->RefAndState);
        if ((cur & 0x80000000) == 0) {
            *OutFileObject = NULL;
            return FALSE;
        }
        if (InterlockedCompareExchange(&b->RefAndState, cur + 1, cur) == cur) {
            PFILE_OBJECT fo = (PFILE_OBJECT)ReadPointerAcquire((PVOID volatile *)&b->FileObject);
            if (fo == NULL) {
                InterlockedDecrement(&b->RefAndState);
                *OutFileObject = NULL;
                return FALSE;
            }
            *OutFileObject = fo;
            return TRUE;
        }
    }
}

static __forceinline VOID
ReleaseL2BackendReference(
    _In_ ULONG32 BackendId
    )
{
    if (BackendId < NOVACACHE_MAX_L2_BACKENDS) {
        InterlockedDecrement(&gL2Backends[BackendId].RefAndState);
    }
}

static BOOLEAN
NovacacheIsL2DeviceError(
    _In_ NTSTATUS Status
    )
{
    switch (Status) {
        case STATUS_DEVICE_REMOVED:
        case STATUS_NO_SUCH_DEVICE:
        case STATUS_VOLUME_DISMOUNTED:
        case STATUS_DEVICE_NOT_CONNECTED:
        case STATUS_FILE_INVALID:
        case STATUS_IO_DEVICE_ERROR:
        case STATUS_DEVICE_DOES_NOT_EXIST:
        case STATUS_UNEXPECTED_IO_ERROR:
        case STATUS_DEVICE_OFF_LINE:
        case STATUS_MEDIA_WRITE_PROTECTED:
        case STATUS_WRONG_VOLUME:
            return TRUE;
        default:
            return FALSE;
    }
}

static ULONG32
NovacacheParseDriveVolumeId(
    _In_ PCWSTR NtPath
    )
{
    if (NtPath == NULL) {
        return 0xFFFFFFFF;
    }
    if (NtPath[0] == L'\\' && NtPath[1] == L'?' && NtPath[2] == L'?' && NtPath[3] == L'\\' && NtPath[5] == L':') {
        WCHAR ch = NtPath[4];
        if (ch >= L'A' && ch <= L'Z') return (ULONG32)(ch - L'A');
        if (ch >= L'a' && ch <= L'z') return (ULONG32)(ch - L'a');
    }
    return 0xFFFFFFFF;
}

static VOID
NovacacheInvalidateL2DirectoryForBackend(
    _In_ ULONG32 BackendId
    )
{
    if (AcquireSharedMemReference()) {
        PSHARED_MEM_HEADER hdr = gSharedMemHeader;
        PCACHE_DIRECTORY_ENTRY l2Dir = gL2CacheDirectory;
        if (hdr != NULL && l2Dir != NULL && hdr->L2Capacity > 0) {
            ULONG32 l2Cap = hdr->L2Capacity;
            for (ULONG32 i = 0; i < l2Cap; i++) {
                if (BackendId == 0xFFFFFFFF) {
                    InterlockedExchange((volatile LONG *)&l2Dir[i].Valid, 0);
                } else {
                    LONG v = ReadAcquire((volatile LONG *)&l2Dir[i].Valid);
                    if (CACHE_DIR_IS_VALID(v) && CACHE_DIR_GET_BACKEND(v) == BackendId) {
                        InterlockedCompareExchange((volatile LONG *)&l2Dir[i].Valid, 0, v);
                    }
                }
            }
            KeMemoryBarrier();
        }
        ReleaseSharedMemReference();
    }
}

static __forceinline VOID
NovacacheRecordL2ReadLatency(
    _In_ ULONG32 BackendId,
    _In_ LONGLONG PreTick,
    _In_ LONGLONG PostTick
    )
{
    if (BackendId >= NOVACACHE_MAX_L2_BACKENDS || PostTick <= PreTick || gSharedMemHeader == NULL) {
        return;
    }
    ULONG64 freq = gSharedMemHeader->PerfCounterFreq;
    if (freq == 0) {
        return;
    }
    ULONG64 delta = (ULONG64)(PostTick - PreTick);
    ULONG64 elapsedUs64 = (delta * 1000000ULL) / freq;
    ULONG32 elapsedUs = (elapsedUs64 > 500000ULL) ? 500000U : (ULONG32)elapsedUs64;
    PNOVACACHE_L2_BACKEND b = &gL2Backends[BackendId];
    ULONG32 oldEwma = (ULONG32)ReadAcquire((volatile LONG *)&b->EwmaReadUs);
    ULONG32 newEwma = (oldEwma == 0) ? elapsedUs : (ULONG32)(((ULONG64)oldEwma * 7ULL + elapsedUs) / 8ULL);
    InterlockedExchange((volatile LONG *)&b->EwmaReadUs, (LONG)newEwma);

    if (elapsedUs > 25000U) {
        LONG spikes = InterlockedIncrement(&b->ConsecutiveSpikes);
        if (spikes >= 3 || elapsedUs > 100000U || newEwma > 12000U) {
            LONGLONG deadline = PostTick + (LONGLONG)freq;
            InterlockedExchange64(&b->BypassUntilTick, deadline);
        }
    } else if (newEwma > 12000U) {
        LONGLONG deadline = PostTick + (LONGLONG)freq;
        InterlockedExchange64(&b->BypassUntilTick, deadline);
    } else if (elapsedUs < 8000U) {
        InterlockedExchange(&b->ConsecutiveSpikes, 0);
        if (ReadAcquire64(&b->BypassUntilTick) != 0) {
            InterlockedExchange64(&b->BypassUntilTick, 0);
        }
    }
}

static VOID
NovacacheDetachL2Backend(
    _In_ ULONG32 BackendId,
    _In_ BOOLEAN TrippedByError
    )
{
    if (BackendId == 0xFFFFFFFF) {
        for (ULONG32 bi = 0; bi < NOVACACHE_MAX_L2_BACKENDS; bi++) {
            NovacacheDetachL2Backend(bi, TrippedByError);
        }
        return;
    }
    if (BackendId >= NOVACACHE_MAX_L2_BACKENDS) {
        return;
    }

    PNOVACACHE_L2_BACKEND b = &gL2Backends[BackendId];
    ExAcquireFastMutex(&b->Lock);

    InterlockedAnd(&b->RefAndState, 0x7FFFFFFF);
    InterlockedExchangePointer(&b->FsContext, NULL);
    InterlockedAnd(&gActiveL2Mask, ~(1L << BackendId));
    b->VolumeId = 0xFFFFFFFF;
    if (TrippedByError) {
        InterlockedExchange(&b->DetachedByDriver, 1);
    }

    // Drain any in-flight L2 IRPs on this backend (up to 5 seconds)
    LARGE_INTEGER start;
    KeQuerySystemTimePrecise(&start);
    BOOLEAN drained = FALSE;
    for (;;) {
        if ((ReadAcquire(&b->RefAndState) & 0x7FFFFFFF) == 0) {
            drained = TRUE;
            break;
        }
        LARGE_INTEGER now;
        KeQuerySystemTimePrecise(&now);
        if (now.QuadPart - start.QuadPart > 50000000LL) {
            KdPrint(("Novacache: WARNING: Timed out draining L2 backend %lu refs (remaining=%ld)\n",
                     BackendId, b->RefAndState & 0x7FFFFFFF));
            break;
        }
        LARGE_INTEGER interval;
        interval.QuadPart = -10000; // 1 ms
        KeDelayExecutionThread(KernelMode, FALSE, &interval);
    }

    // 3. Invalidate only this backend's kernel L2 directory entries
    NovacacheInvalidateL2DirectoryForBackend(BackendId);

    // 4. Close handles only once drained (avoids use-after-free BSOD)
    if (drained) {
        if (b->FileObject != NULL) {
            PFILE_OBJECT fo = b->FileObject;
            b->FileObject = NULL;
            ObDereferenceObject(fo);
        }
        if (b->FileHandle != NULL) {
            HANDLE h = b->FileHandle;
            b->FileHandle = NULL;
            ZwClose(h);
        }
    }

    ExReleaseFastMutex(&b->Lock);
}

static NTSTATUS
NovacacheAttachL2Backend(
    _In_ ULONG32 BackendId,
    _In_ PCWSTR L2Path
    )
{
    if (BackendId >= NOVACACHE_MAX_L2_BACKENDS || L2Path == NULL || L2Path[0] == L'\0') {
        return STATUS_INVALID_PARAMETER;
    }

    NovacacheDetachL2Backend(BackendId, FALSE);

    PNOVACACHE_L2_BACKEND b = &gL2Backends[BackendId];
    ExAcquireFastMutex(&b->Lock);

    UNICODE_STRING l2Name;
    OBJECT_ATTRIBUTES l2Attr;
    IO_STATUS_BLOCK l2Iosb;
    HANDLE newHandle = NULL;
    PFILE_OBJECT newFo = NULL;

    RtlInitUnicodeString(&l2Name, L2Path);
    InitializeObjectAttributes(&l2Attr, &l2Name, OBJ_CASE_INSENSITIVE | OBJ_KERNEL_HANDLE, NULL, NULL);

    NTSTATUS st = ZwCreateFile(&newHandle,
                               GENERIC_READ,
                               &l2Attr,
                               &l2Iosb,
                               NULL,
                               FILE_ATTRIBUTE_NORMAL,
                               FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                               FILE_OPEN,
                               FILE_NO_INTERMEDIATE_BUFFERING,
                               NULL, 0);
    if (!NT_SUCCESS(st)) {
        KdPrint(("Novacache: NovacacheAttachL2Backend(%lu) ZwCreateFile failed for %ws: 0x%08X\n", BackendId, L2Path, st));
        ExReleaseFastMutex(&b->Lock);
        return st;
    }

    st = ObReferenceObjectByHandle(newHandle, FILE_READ_DATA, *IoFileObjectType, KernelMode, (PVOID *)&newFo, NULL);
    if (!NT_SUCCESS(st) || newFo == NULL) {
        KdPrint(("Novacache: NovacacheAttachL2Backend(%lu) ObReferenceObjectByHandle failed for %ws: 0x%08X\n", BackendId, L2Path, st));
        ZwClose(newHandle);
        ExReleaseFastMutex(&b->Lock);
        return NT_SUCCESS(st) ? STATUS_UNSUCCESSFUL : st;
    }

    b->FileHandle = newHandle;
    b->FileObject = newFo;
    InterlockedExchangePointer(&b->FsContext, newFo->FsContext);
    InterlockedOr(&gActiveL2Mask, (1L << BackendId));
    b->VolumeId = NovacacheParseDriveVolumeId(L2Path);
    b->MaxBatchChunks = 64;
    b->MaxInflight = 16;
    InterlockedExchange((volatile LONG *)&b->EwmaReadUs, 0);
    InterlockedExchange64(&b->BypassUntilTick, 0);
    InterlockedExchange(&b->ConsecutiveSpikes, 0);
    InterlockedExchange(&b->DetachedByDriver, 0);
    KeMemoryBarrier();
    InterlockedExchange(&b->RefAndState, 0x80000000);

    KdPrint(("Novacache: Attached dynamic L2 backend %lu file %ws (volId=%lu)\n", BackendId, L2Path, b->VolumeId));
    ExReleaseFastMutex(&b->Lock);
    return STATUS_SUCCESS;
}

VOID NovacacheInstanceTeardownStart(PCFLT_RELATED_OBJECTS FltObjects, FLT_INSTANCE_TEARDOWN_FLAGS Flags) {
    UNREFERENCED_PARAMETER(Flags);
    if (FltObjects == NULL || FltObjects->Instance == NULL) {
        return;
    }
    PNOVACACHE_INSTANCE_CONTEXT ic = NULL;
    if (NT_SUCCESS(FltGetInstanceContext(FltObjects->Instance, (PFLT_CONTEXT *)&ic)) && ic != NULL) {
        for (ULONG32 bi = 0; bi < NOVACACHE_MAX_L2_BACKENDS; bi++) {
            ULONG32 l2Vol = gL2Backends[bi].VolumeId;
            if (l2Vol != 0xFFFFFFFF && ic->VolumeId == l2Vol) {
                KdPrint(("Novacache: L2 backend %lu volume %wc: tearing down — detaching safely\n", bi, ic->DriveLetter));
                NovacacheDetachL2Backend(bi, TRUE);
            }
        }
        FltReleaseContext(ic);
    }
}

VOID NovacacheInstanceTeardownComplete(PCFLT_RELATED_OBJECTS FltObjects, FLT_INSTANCE_TEARDOWN_FLAGS Flags) {
    UNREFERENCED_PARAMETER(FltObjects);
    UNREFERENCED_PARAMETER(Flags);
}

VOID NovacacheInstanceContextCleanup(PFLT_CONTEXT Context, FLT_CONTEXT_TYPE ContextType) {
    UNREFERENCED_PARAMETER(Context);
    UNREFERENCED_PARAMETER(ContextType);
}

static VOID
NovacacheResetAllFileFences(VOID)
{
    KeEnterCriticalRegion();
    ExAcquirePushLockExclusive(&gFileFenceLock);
    RtlZeroMemory(gFileFence, sizeof(gFileFence));
    InterlockedExchange(&gActiveFileFences, 0);
    InterlockedExchange(&gFileFenceOverflow, 0);
    ExReleasePushLockExclusive(&gFileFenceLock);
    KeLeaveCriticalRegion();
}

static VOID
NovacacheAddFileFence(
    _In_ ULONG32 VolumeId,
    _In_ ULONG64 FileId
    )
{
    if (FileId == 0 || KeGetCurrentIrql() > APC_LEVEL) {
        return;
    }
    ULONG32 bucket = NovacacheHashBucket(VolumeId, FileId, 0, NOVACACHE_FILE_FENCE_BUCKETS);
    ULONG32 base = bucket * NOVACACHE_FILE_FENCE_WAYS;

    KeEnterCriticalRegion();
    ExAcquirePushLockExclusive(&gFileFenceLock);

    LONG emptyIdx = -1;
    BOOLEAN alreadyActive = FALSE;
    for (ULONG32 w = 0; w < NOVACACHE_FILE_FENCE_WAYS; w++) {
        ULONG32 i = base + w;
        if (gFileFence[i].Active != 0) {
            if (gFileFence[i].VolumeId == VolumeId && gFileFence[i].FileId == FileId) {
                alreadyActive = TRUE;
                break;
            }
        } else if (emptyIdx < 0) {
            emptyIdx = (LONG)i;
        }
    }

    if (!alreadyActive) {
        if (emptyIdx >= 0) {
            gFileFence[emptyIdx].VolumeId = VolumeId;
            gFileFence[emptyIdx].FileId = FileId;
            gFileFence[emptyIdx].Active = 1;
            InterlockedIncrement(&gActiveFileFences);
        } else {
            // Check overflow slots before inserting
            BOOLEAN foundOverflow = FALSE;
            LONG freeAny = -1;
            for (ULONG32 i = 0; i < NOVACACHE_FILE_FENCE_SLOTS; i++) {
                if (gFileFence[i].Active != 0) {
                    if (gFileFence[i].VolumeId == VolumeId && gFileFence[i].FileId == FileId) {
                        foundOverflow = TRUE;
                        break;
                    }
                } else if (freeAny < 0) {
                    freeAny = (LONG)i;
                }
            }
            if (!foundOverflow && freeAny >= 0) {
                gFileFence[freeAny].VolumeId = VolumeId;
                gFileFence[freeAny].FileId = FileId;
                gFileFence[freeAny].Active = 1;
                InterlockedIncrement(&gFileFenceOverflow);
                InterlockedIncrement(&gActiveFileFences);
            }
        }
    }

    ExReleasePushLockExclusive(&gFileFenceLock);
    KeLeaveCriticalRegion();
}

static VOID
NovacacheClearFileFence(
    _In_ ULONG32 VolumeId,
    _In_ ULONG64 FileId
    )
{
    if (FileId == 0 || KeGetCurrentIrql() > APC_LEVEL) {
        return;
    }
    if (ReadAcquire(&gActiveFileFences) == 0) {
        return;
    }
    ULONG32 bucket = NovacacheHashBucket(VolumeId, FileId, 0, NOVACACHE_FILE_FENCE_BUCKETS);
    ULONG32 base = bucket * NOVACACHE_FILE_FENCE_WAYS;

    KeEnterCriticalRegion();
    ExAcquirePushLockExclusive(&gFileFenceLock);

    BOOLEAN cleared = FALSE;
    for (ULONG32 w = 0; w < NOVACACHE_FILE_FENCE_WAYS; w++) {
        ULONG32 i = base + w;
        if (gFileFence[i].Active != 0 &&
            gFileFence[i].VolumeId == VolumeId &&
            gFileFence[i].FileId == FileId) {
            gFileFence[i].Active = 0;
            gFileFence[i].FileId = 0;
            gFileFence[i].VolumeId = 0;
            InterlockedDecrement(&gActiveFileFences);
            cleared = TRUE;
            break;
        }
    }

    if (!cleared && ReadAcquire(&gFileFenceOverflow) > 0) {
        for (ULONG32 i = 0; i < NOVACACHE_FILE_FENCE_SLOTS; i++) {
            if (gFileFence[i].Active != 0 &&
                gFileFence[i].VolumeId == VolumeId &&
                gFileFence[i].FileId == FileId) {
                gFileFence[i].Active = 0;
                gFileFence[i].FileId = 0;
                gFileFence[i].VolumeId = 0;
                InterlockedDecrement(&gFileFenceOverflow);
                InterlockedDecrement(&gActiveFileFences);
                break;
            }
        }
    }

    ExReleasePushLockExclusive(&gFileFenceLock);
    KeLeaveCriticalRegion();
}

static BOOLEAN
NovacacheIsFileFenced(
    _In_ ULONG32 VolumeId,
    _In_ ULONG64 FileId
    )
{
    if (ReadAcquire(&gActiveFileFences) <= 0) {
        return FALSE;
    }
    if (KeGetCurrentIrql() > APC_LEVEL) {
        return TRUE;
    }
    ULONG32 bucket = NovacacheHashBucket(VolumeId, FileId, 0, NOVACACHE_FILE_FENCE_BUCKETS);
    ULONG32 base = bucket * NOVACACHE_FILE_FENCE_WAYS;
    BOOLEAN fenced = FALSE;

    KeEnterCriticalRegion();
    ExAcquirePushLockShared(&gFileFenceLock);

    for (ULONG32 w = 0; w < NOVACACHE_FILE_FENCE_WAYS; w++) {
        ULONG32 i = base + w;
        if (gFileFence[i].Active != 0 &&
            gFileFence[i].VolumeId == VolumeId &&
            gFileFence[i].FileId == FileId) {
            fenced = TRUE;
            break;
        }
    }
    if (!fenced && ReadAcquire(&gFileFenceOverflow) > 0) {
        for (ULONG32 i = 0; i < NOVACACHE_FILE_FENCE_SLOTS; i++) {
            if (gFileFence[i].Active != 0 &&
                gFileFence[i].VolumeId == VolumeId &&
                gFileFence[i].FileId == FileId) {
                fenced = TRUE;
                break;
            }
        }
    }

    ExReleasePushLockShared(&gFileFenceLock);
    KeLeaveCriticalRegion();
    return fenced;
}

static ULONG32
NovacacheInvalidateFileRangeFast(
    _In_ ULONG32 VolumeId,
    _In_ ULONG64 FileId,
    _In_ ULONG64 StartBlock,
    _In_ ULONG64 EndBlockInclusive
    )
{
    PSHARED_MEM_HEADER hdr = gSharedMemHeader;
    if (hdr == NULL || FileId == 0 || StartBlock > EndBlockInclusive) {
        return 0;
    }
    ULONG32 blockSize = hdr->BlockSize;
    if (blockSize == 0) {
        return 0;
    }
    ULONG32 l1Cap = hdr->Capacity;
    ULONG32 numL1Buckets = l1Cap / 4;
    PCACHE_DIRECTORY_ENTRY l1Dir = gCacheDirectory;
    ULONG32 l2Cap = hdr->L2Capacity;
    ULONG32 numL2Buckets = l2Cap / 4;
    PCACHE_DIRECTORY_ENTRY l2Dir = gL2CacheDirectory;
    PVOID fileObject = (PVOID)FileId;
    ULONG32 invalidated = 0;

    for (ULONG64 b = StartBlock; b <= EndBlockInclusive; b++) {
        if (l1Dir != NULL && numL1Buckets > 0) {
            ULONG32 bucket = NovacacheHashBucket(VolumeId, FileId, b, numL1Buckets);
            ULONG32 base = bucket * 4;
            for (ULONG32 w = 0; w < 4; w++) {
                ULONG32 s = base + w;
                if (s < l1Cap && CACHE_DIR_IS_VALID(l1Dir[s].Valid) &&
                    l1Dir[s].VolumeId == VolumeId &&
                    l1Dir[s].FileObject == fileObject &&
                    (l1Dir[s].Offset / blockSize) == b) {
                    InterlockedExchange((volatile LONG *)&l1Dir[s].Valid, 0);
                    invalidated++;
                }
            }
        }
        if (l2Dir != NULL && numL2Buckets > 0) {
            ULONG32 l2Bucket = NovacacheHashBucket(VolumeId, FileId, b, numL2Buckets);
            ULONG32 base = l2Bucket * 4;
            for (ULONG32 w = 0; w < 4; w++) {
                ULONG32 s = base + w;
                if (s < l2Cap && CACHE_DIR_IS_VALID(l2Dir[s].Valid) &&
                    l2Dir[s].VolumeId == VolumeId &&
                    l2Dir[s].FileObject == fileObject &&
                    (l2Dir[s].Offset / blockSize) == b) {
                    InterlockedExchange((volatile LONG *)&l2Dir[s].Valid, 0);
                    invalidated++;
                }
            }
        }
    }
    return invalidated;
}

static ULONG32
NovacacheInvalidateFileL1AndL2(
    _In_ ULONG32 VolumeId,
    _In_ ULONG64 FileId,
    _In_ LONGLONG CachedEof,
    _In_ BOOLEAN EofValid
    )
{
    PSHARED_MEM_HEADER hdr = gSharedMemHeader;
    if (hdr == NULL || hdr->BlockSize == 0 || FileId == 0) {
        return 0;
    }
    if (EofValid && CachedEof <= 0) {
        return 0;
    }
    if (EofValid) {
        ULONG64 numBlocks = ((ULONG64)CachedEof + hdr->BlockSize - 1) / hdr->BlockSize;
        if (numBlocks <= NOVACACHE_FAST_INVAL_MAX_BLOCKS) {
            return NovacacheInvalidateFileRangeFast(VolumeId, FileId, 0, numBlocks - 1);
        }
    }
    NovacacheAddFileFence(VolumeId, FileId);
    return 0;
}

VOID NovacacheStreamContextCleanup(PFLT_CONTEXT Context, FLT_CONTEXT_TYPE ContextType) {
    UNREFERENCED_PARAMETER(ContextType);
    PNOVACACHE_STREAM_CONTEXT streamCtx = (PNOVACACHE_STREAM_CONTEXT)Context;

    if (streamCtx != NULL && streamCtx->DeleteOnClose && IsVolumeEnabled(streamCtx->VolumeId)) {
        if (AcquireSharedMemReference()) {
            ULONG32 volId = streamCtx->VolumeId;
            ULONG64 fileId = streamCtx->FileId;
            PVOID fileObject = (PVOID)fileId;

            if (gSharedMemHeader != NULL && gSharedMemHeader->Capacity > 0 && fileId != 0) {
                BOOLEAN eofValid = (ReadAcquire(&streamCtx->EofValid) != 0);
                LONGLONG cachedEof = eofValid ? ReadAcquire64(&streamCtx->CachedEof) : 0;
                ULONG32 invalidated = NovacacheInvalidateFileL1AndL2(volId, fileId, cachedEof, eofValid);

                ULONG32 newStreamEpoch = (ULONG32)InterlockedIncrement(&streamCtx->StreamEpoch);
                InterlockedIncrement((volatile LONG *)&gSharedMemHeader->Reserved[0]);
                UCHAR dummyData = 0;
                NovacacheWriteToSharedRing(volId, 0, 0, SHARED_MEM_FLAG_INVALIDATE, 0, 0, fileObject, newStreamEpoch, &dummyData);

                KdPrint(("Novacache: StreamContextCleanup invalidation volId=%u total_invalidated=%lu\n",
                         volId, invalidated));
            }
            ReleaseSharedMemReference();
        }
    }
}

NTSTATUS
NovacacheGetFileId(
    _In_ PFLT_INSTANCE Instance,
    _In_ PFILE_OBJECT FileObject,
    _In_ BOOLEAN QueryIfMissing,
    _Out_ PULONG64 FileId
    )
{
    NTSTATUS status;
    PNOVACACHE_STREAM_CONTEXT streamCtx = NULL;

    if (Instance == NULL || FileObject == NULL || FileId == NULL) {
        return STATUS_INVALID_PARAMETER;
    }

    // 1. Try to get existing stream context
    status = FltGetStreamContext(Instance, FileObject, (PFLT_CONTEXT *)&streamCtx);
    if (NT_SUCCESS(status) && streamCtx != NULL) {
        *FileId = streamCtx->FileId;
        FltReleaseContext(streamCtx);
        return STATUS_SUCCESS;
    }

    // 2. Query File ID from the filesystem only if permitted and running at PASSIVE_LEVEL
    if (QueryIfMissing && KeGetCurrentIrql() == PASSIVE_LEVEL) {
        FILE_INTERNAL_INFORMATION fileInfo;
        status = FltQueryInformationFile(
            Instance,
            FileObject,
            &fileInfo,
            sizeof(fileInfo),
            FileInternalInformation,
            NULL
        );
        if (NT_SUCCESS(status)) {
            *FileId = (ULONG64)fileInfo.IndexNumber.QuadPart;

            // 3. Try to allocate and associate stream context
            NTSTATUS allocStatus = FltAllocateContext(
                gFilterHandle,
                FLT_STREAM_CONTEXT,
                sizeof(NOVACACHE_STREAM_CONTEXT),
                NonPagedPoolNx,
                (PFLT_CONTEXT *)&streamCtx
            );
            if (NT_SUCCESS(allocStatus) && streamCtx != NULL) {
                streamCtx->FileId = *FileId;
                
                PNOVACACHE_INSTANCE_CONTEXT ic = NULL;
                if (NT_SUCCESS(FltGetInstanceContext(Instance, (PFLT_CONTEXT *)&ic)) && ic != NULL) {
                    streamCtx->VolumeId = ic->VolumeId;
                    FltReleaseContext(ic);
                } else {
                    streamCtx->VolumeId = 0;
                }
                streamCtx->DeleteOnClose = FALSE;
                streamCtx->IoClass = IO_CLASS_NORMAL;
                streamCtx->IoClassSet = 0;
                streamCtx->CacheableChecked = 0;
                streamCtx->StreamEpoch = 0;
                streamCtx->StreamModified = 0;
                streamCtx->CachedEof = 0;
                streamCtx->EofValid = 0;
                streamCtx->WholeFileActiveWrites = 0;

                status = FltSetStreamContext(
                    Instance,
                    FileObject,
                    FLT_SET_CONTEXT_KEEP_IF_EXISTS,
                    streamCtx,
                    NULL
                );
                FltReleaseContext(streamCtx);
            }
            return STATUS_SUCCESS;
        }
    }

    // 4. Fallback if query is not permitted, fails, or if IRQL is too high
    return STATUS_NOT_FOUND;
}

FLT_POSTOP_CALLBACK_STATUS
NovacachePostOperationCreate(
    _Inout_ PFLT_CALLBACK_DATA Data,
    _In_ PCFLT_RELATED_OBJECTS FltObjects,
    _In_ PVOID CompletionContext,
    _In_ FLT_POST_OPERATION_FLAGS Flags
    )
{
    UNREFERENCED_PARAMETER(CompletionContext);

    if (Flags & FLTFL_POST_OPERATION_DRAINING) {
        return FLT_POSTOP_FINISHED_PROCESSING;
    }

    if (!NT_SUCCESS(Data->IoStatus.Status) || Data->IoStatus.Information == FILE_DOES_NOT_EXIST) {
        return FLT_POSTOP_FINISHED_PROCESSING;
    }

    PNOVACACHE_INSTANCE_CONTEXT ic = NULL;
    if (!NT_SUCCESS(FltGetInstanceContext(FltObjects->Instance, (PFLT_CONTEXT *)&ic)) || ic == NULL) {
        return FLT_POSTOP_FINISHED_PROCESSING;
    }
    ULONG32 volId = ic->VolumeId;
    FltReleaseContext(ic);

    if (!IsVolumeEnabled(volId)) {
        return FLT_POSTOP_FINISHED_PROCESSING;
    }

    if (!NovacacheIsCacheableFileObject(FltObjects)) {
        return FLT_POSTOP_FINISHED_PROCESSING;
    }

    ULONG64 fileId = 0;
    if (NT_SUCCESS(NovacacheGetFileId(FltObjects->Instance, FltObjects->FileObject, TRUE, &fileId))) {
        LONGLONG fileSize = 0;
        PNOVACACHE_STREAM_CONTEXT streamCtx = NULL;
        if (NT_SUCCESS(FltGetStreamContext(FltObjects->Instance, FltObjects->FileObject, (PFLT_CONTEXT *)&streamCtx)) && streamCtx != NULL) {
            streamCtx->CacheableChecked = 1;
        }
        if (KeGetCurrentIrql() == PASSIVE_LEVEL) {
            FILE_STANDARD_INFORMATION stdInfo;
            if (NT_SUCCESS(FltQueryInformationFile(
                    FltObjects->Instance,
                    FltObjects->FileObject,
                    &stdInfo,
                    sizeof(stdInfo),
                    FileStandardInformation,
                    NULL)))
            {
                fileSize = stdInfo.EndOfFile.QuadPart;
                if (streamCtx != NULL) {
                    InterlockedExchange64(&streamCtx->CachedEof, fileSize);
                    InterlockedExchange(&streamCtx->EofValid, 1);
                } else {
                    NovacacheSetStreamEof(FltObjects->Instance, FltObjects->FileObject, fileSize, FALSE);
                }
            }
        }

        ULONG createOptions = Data->Iopb->Parameters.Create.Options;
        if (streamCtx != NULL) {
            if (FlagOn(createOptions, FILE_DELETE_ON_CLOSE)) {
                streamCtx->DeleteOnClose = TRUE;
            }
            if (streamCtx->IoClassSet == 0 && KeGetCurrentIrql() == PASSIVE_LEVEL) {
                PFLT_FILE_NAME_INFORMATION nameInfo = NULL;
                NTSTATUS nameStatus = FltGetFileNameInformation(
                    Data,
                    FLT_FILE_NAME_OPENED | FLT_FILE_NAME_QUERY_ALWAYS_ALLOW_CACHE_LOOKUP,
                    &nameInfo);
                if (NT_SUCCESS(nameStatus) && nameInfo != NULL) {
                    if (NT_SUCCESS(FltParseFileNameInformation(nameInfo))) {
                        UCHAR cls = NovacacheClassifyFile(&nameInfo->Name, &nameInfo->Extension, fileSize);
                        streamCtx->IoClass = cls;
                        streamCtx->IoClassSet = 1;
                    }
                    FltReleaseFileNameInformation(nameInfo);
                }
            }
        }

        ULONG info = (ULONG)Data->IoStatus.Information;
        if (info == FILE_CREATED || info == FILE_SUPERSEDED || info == FILE_OVERWRITTEN) {
            if (streamCtx != NULL) {
                InterlockedExchange(&streamCtx->StreamModified, 1);
            }
        }
        if (info == FILE_SUPERSEDED || info == FILE_OVERWRITTEN) {
            if (AcquireSharedMemReference()) {
                PVOID fileObject = (PVOID)fileId;
                NovacacheAddFileFence(volId, fileId);
                ULONG32 newStreamEpoch = (streamCtx != NULL)
                    ? (ULONG32)InterlockedIncrement(&streamCtx->StreamEpoch)
                    : 0;
                InterlockedIncrement((volatile LONG *)&gSharedMemHeader->Reserved[0]);
                UCHAR dummyData = 0;
                NovacacheWriteToSharedRing(volId, 0, 0, SHARED_MEM_FLAG_INVALIDATE, 0, 0, fileObject, newStreamEpoch, &dummyData);

                KdPrint(("Novacache: CREATE overwrite fenced volId=%u info=%u\n", volId, info));
                ReleaseSharedMemReference();
            }
        }

        if (streamCtx != NULL) {
            FltReleaseContext(streamCtx);
        }
    }

    return FLT_POSTOP_FINISHED_PROCESSING;
}

static BOOLEAN
NovacacheServeHitChunks(
    _In_ ULONG32 VolumeId,
    _In_ ULONG64 FileId,
    _In_ ULONG64 Offset,
    _In_ ULONG32 Length,
    _In_ ULONG64 StartChunk,
    _In_ ULONG32 NumChunks,
    _In_ ULONG32 BlockSize,
    _In_reads_(NumChunks) const ULONG32 *ChunkSlots,
    _In_ PVOID UserBuffer,
    _In_ BOOLEAN AllowL2Io,
    _In_ ULONG32 StreamEpoch,
    _In_ UCHAR IoClass,
    _Out_ PULONG32 OutBytesCopied,
    _Out_ PBOOLEAN OutDidL2Io
    )
{
    PCACHE_DIRECTORY_ENTRY dir = gCacheDirectory;
    PCACHE_DIRECTORY_ENTRY l2Dir = gL2CacheDirectory;
    PUCHAR cacheData = gCacheData;
    PVOID fileObject = (PVOID)FileId;
    BOOLEAN copySuccess = TRUE;
    ULONG32 bytesCopied = 0;
    ULONG numL2Chunks = 0;
    BOOLEAN didL2Io = FALSE;

    *OutBytesCopied = 0;
    *OutDidL2Io = FALSE;

    if (dir == NULL || cacheData == NULL || UserBuffer == NULL || BlockSize == 0) {
        return FALSE;
    }

    for (ULONG i = 0; i < NumChunks; i++) {
        if ((ChunkSlots[i] & 0x80000000) != 0) {
            numL2Chunks++;
        }
    }

    if (numL2Chunks > 0 && l2Dir == NULL) {
        return FALSE;
    }

    // Phase 1: Copy all L1 RAM hits immediately (zero I/O)
    BOOLEAN chunkServed[NOVACACHE_MAX_TRACKED_CHUNKS];
    RtlZeroMemory(chunkServed, sizeof(chunkServed));
    for (ULONG i = 0; i < NumChunks; i++) {
        ULONG32 slotId = ChunkSlots[i];
        if ((slotId & 0x80000000) != 0) {
            continue;
        }
        ULONG64 chunkOffset = (StartChunk + i) * BlockSize;
        ULONG32 slot = slotId;
        volatile ULONG64 seqBefore = dir[slot].SequenceNum;
        ULONG32 validSnap = (ULONG32)ReadAcquire((volatile LONG *)&dir[slot].Valid);

        ULONG64 chunkStartInRead = (chunkOffset > Offset) ? (chunkOffset - Offset) : 0;
        ULONG64 chunkDataOffset = (Offset > chunkOffset) ? (Offset - chunkOffset) : 0;
        ULONG64 copyLen = BlockSize - chunkDataOffset;
        if (chunkStartInRead + copyLen > Length) {
            copyLen = Length - chunkStartInRead;
        }

        ULONG64 exactStart = Offset + chunkStartInRead;
        ULONG32 exactLen = (ULONG32)copyLen;
        __try {
            if (CACHE_DIR_IS_SAME_BYTE(validSnap)) {
                RtlFillMemory((PUCHAR)UserBuffer + chunkStartInRead, (SIZE_T)copyLen, CACHE_DIR_GET_FILL_BYTE(validSnap));
            } else {
                PUCHAR src = cacheData + ((ULONG64)slot * BlockSize) + NovacacheBlockOffset(exactStart, BlockSize);
                RtlCopyMemory((PUCHAR)UserBuffer + chunkStartInRead, src, (SIZE_T)copyLen);
            }
            KeMemoryBarrier();
            volatile ULONG64 seqAfter = dir[slot].SequenceNum;
            if (seqBefore != seqAfter || !CACHE_DIR_IS_VALID(dir[slot].Valid) || dir[slot].VolumeId != VolumeId || dir[slot].FileObject != fileObject ||
                dir[slot].Offset > exactStart || (dir[slot].Offset + dir[slot].Length) < (exactStart + exactLen)) {
                copySuccess = FALSE;
                break;
            }
            chunkServed[i] = TRUE;
            bytesCopied += exactLen;
        } __except (EXCEPTION_EXECUTE_HANDLER) {
            copySuccess = FALSE;
            break;
        }
    }

    // Phase 1.5: Serve uniform same-byte L2 hits directly with RtlFillMemory (zero SSD I/O, zero L1 RAM)
    if (copySuccess && numL2Chunks > 0) {
        for (ULONG i = 0; i < NumChunks; i++) {
            ULONG32 slotId = ChunkSlots[i];
            if ((slotId & 0x80000000) == 0 || chunkServed[i]) {
                continue;
            }
            ULONG32 slot = slotId & ~0x80000000;
            volatile ULONG64 seqBefore = l2Dir[slot].SequenceNum;
            ULONG32 validSnap = (ULONG32)ReadAcquire((volatile LONG *)&l2Dir[slot].Valid);
            if (!CACHE_DIR_IS_SAME_BYTE(validSnap)) {
                continue;
            }
            ULONG64 chunkOffset = (StartChunk + i) * BlockSize;
            ULONG64 chunkStartInRead = (chunkOffset > Offset) ? (chunkOffset - Offset) : 0;
            ULONG64 chunkDataOffset = (Offset > chunkOffset) ? (Offset - chunkOffset) : 0;
            ULONG64 copyLen = BlockSize - chunkDataOffset;
            if (chunkStartInRead + copyLen > Length) {
                copyLen = Length - chunkStartInRead;
            }
            ULONG64 exactStart = Offset + chunkStartInRead;
            ULONG32 exactLen = (ULONG32)copyLen;
            __try {
                RtlFillMemory((PUCHAR)UserBuffer + chunkStartInRead, (SIZE_T)copyLen, CACHE_DIR_GET_FILL_BYTE(validSnap));
                KeMemoryBarrier();
                volatile ULONG64 seqAfter = l2Dir[slot].SequenceNum;
                if (seqBefore != seqAfter || !CACHE_DIR_IS_VALID(l2Dir[slot].Valid) || l2Dir[slot].VolumeId != VolumeId || l2Dir[slot].FileObject != fileObject ||
                    l2Dir[slot].Offset > exactStart || (l2Dir[slot].Offset + l2Dir[slot].Length) < (exactStart + exactLen)) {
                    copySuccess = FALSE;
                    break;
                }
                chunkServed[i] = TRUE;
                numL2Chunks--;
                bytesCopied += exactLen;
            } __except (EXCEPTION_EXECUTE_HANDLER) {
                copySuccess = FALSE;
                break;
            }
        }
    }

    // Phase 2: Serve L2 hits across heterogeneous backends (parallel async IRPs when numL2Chunks >= 2)
    if (copySuccess && numL2Chunks > 0) {
        if (!AllowL2Io || KeGetCurrentIrql() != PASSIVE_LEVEL) {
            return FALSE;
        }
        didL2Io = TRUE;
        ULONG32 failedBackendMask = 0;
        ULONG32 l2HitFlags = SHARED_MEM_FLAG_L2_HIT | (((ULONG32)IoClass << SHARED_MEM_IO_CLASS_SHIFT) & SHARED_MEM_IO_CLASS_MASK);

        if (numL2Chunks == 1) {
            for (ULONG i = 0; i < NumChunks; i++) {
                ULONG32 slotId = ChunkSlots[i];
                if ((slotId & 0x80000000) == 0 || chunkServed[i]) {
                    continue;
                }
                ULONG64 chunkOffset = (StartChunk + i) * BlockSize;
                ULONG32 slot = slotId & ~0x80000000;
                volatile ULONG64 seqBefore = l2Dir[slot].SequenceNum;
                ULONG32 validSnap = l2Dir[slot].Valid;
                ULONG32 backendId = CACHE_DIR_GET_BACKEND(validSnap);
                PFILE_OBJECT l2Fo = NULL;
                if (!AcquireL2BackendReference(backendId, &l2Fo)) {
                    copySuccess = FALSE;
                    break;
                }
                PDEVICE_OBJECT targetDev = IoGetRelatedDeviceObject(l2Fo);
                BOOLEAN isComp = CACHE_DIR_IS_COMPRESSED(validSnap);
                ULONG32 compLen = CACHE_DIR_GET_COMP_LEN(validSnap);
                if (isComp && (compLen == 0 || compLen > BlockSize)) {
                    isComp = FALSE;
                    compLen = 0;
                }
                ULONG32 readLen = isComp ? ((compLen + 4095) & ~4095) : BlockSize;
                if (readLen > BlockSize) readLen = BlockSize;
                ULONG32 l2_slot_index = l2Dir[slot].SlotIndex;

                ULONG64 chunkStartInRead = (chunkOffset > Offset) ? (chunkOffset - Offset) : 0;
                ULONG64 chunkDataOffset = (Offset > chunkOffset) ? (Offset - chunkOffset) : 0;
                ULONG64 copyLen = BlockSize - chunkDataOffset;
                if (chunkStartInRead + copyLen > Length) {
                    copyLen = Length - chunkStartInRead;
                }
                ULONG64 exactStart = Offset + chunkStartInRead;
                ULONG32 exactLen = (ULONG32)copyLen;

                BOOLEAN fromLookaside = (BlockSize == 65536 && gL2LookasideInitialized);
                PVOID l2Buf = fromLookaside
                    ? ExAllocateFromNPagedLookasideList(&gL2ReadLookaside)
                    : ExAllocatePool2(POOL_FLAG_NON_PAGED, BlockSize, NOVACACHE_TAG);
                if (l2Buf == NULL) {
                    ReleaseL2BackendReference(backendId);
                    copySuccess = FALSE;
                    break;
                }

                LARGE_INTEGER blockOffset;
                blockOffset.QuadPart = (LONGLONG)l2_slot_index * BlockSize;
                KEVENT readEvent;
                IO_STATUS_BLOCK ioStatus;
                KeInitializeEvent(&readEvent, NotificationEvent, FALSE);
                RtlZeroMemory(&ioStatus, sizeof(ioStatus));

                PIRP irp = IoBuildSynchronousFsdRequest(
                    IRP_MJ_READ,
                    targetDev,
                    l2Buf,
                    readLen,
                    &blockOffset,
                    &readEvent,
                    &ioStatus
                );
                if (irp == NULL) {
                    if (fromLookaside) ExFreeToNPagedLookasideList(&gL2ReadLookaside, l2Buf);
                    else ExFreePoolWithTag(l2Buf, NOVACACHE_TAG);
                    ReleaseL2BackendReference(backendId);
                    copySuccess = FALSE;
                    break;
                }

                irp->Flags |= IRP_NOCACHE;
                PIO_STACK_LOCATION irpSp = IoGetNextIrpStackLocation(irp);
                irpSp->FileObject = l2Fo;

                LARGE_INTEGER l2PreTick = KeQueryPerformanceCounter(NULL);
                NTSTATUS readStatus = IoCallDriver(targetDev, irp);
                if (readStatus == STATUS_PENDING) {
                    KeWaitForSingleObject(&readEvent, Executive, KernelMode, FALSE, NULL);
                    readStatus = ioStatus.Status;
                }
                LARGE_INTEGER l2PostTick = KeQueryPerformanceCounter(NULL);
                if (NT_SUCCESS(readStatus)) {
                    NovacacheRecordL2ReadLatency(backendId, l2PreTick.QuadPart, l2PostTick.QuadPart);
                } else if (NovacacheIsL2DeviceError(readStatus)) {
                    failedBackendMask |= (1u << backendId);
                }

                ULONG64 sliceOff = NovacacheBlockOffset(exactStart, BlockSize);
                PVOID decompBuf = NULL;
                BOOLEAN decompFromLookaside = FALSE;
                __try {
                    ULONG64 minNeeded = isComp ? compLen : (sliceOff + copyLen);
                    if (!NT_SUCCESS(readStatus) || ioStatus.Information < minNeeded) {
                        copySuccess = FALSE;
                    } else {
                        PVOID srcPayload = l2Buf;
                        ULONG32 payloadLen = (ULONG32)((ioStatus.Information < BlockSize) ? ioStatus.Information : BlockSize);
                        if (isComp) {
                            decompFromLookaside = (BlockSize == 65536 && gL2LookasideInitialized);
                            decompBuf = decompFromLookaside
                                ? ExAllocateFromNPagedLookasideList(&gL2ReadLookaside)
                                : ExAllocatePool2(POOL_FLAG_NON_PAGED, BlockSize, NOVACACHE_TAG);
                            ULONG32 outSize = 0;
                            if (decompBuf == NULL ||
                                !NT_SUCCESS(NovacacheLz4DecompressBlock((const UCHAR *)l2Buf, compLen, (UCHAR *)decompBuf, BlockSize, &outSize)) ||
                                outSize < sliceOff + copyLen) {
                                copySuccess = FALSE;
                            } else {
                                srcPayload = decompBuf;
                                payloadLen = outSize;
                            }
                        }
                        if (copySuccess) {
                            RtlCopyMemory((PUCHAR)UserBuffer + chunkStartInRead, (PUCHAR)srcPayload + sliceOff, (SIZE_T)copyLen);
                            KeMemoryBarrier();
                            volatile ULONG64 seqAfter = l2Dir[slot].SequenceNum;
                            if (seqBefore != seqAfter || !CACHE_DIR_IS_VALID(l2Dir[slot].Valid) || l2Dir[slot].VolumeId != VolumeId || l2Dir[slot].FileObject != fileObject ||
                                l2Dir[slot].Offset > exactStart || (l2Dir[slot].Offset + l2Dir[slot].Length) < (exactStart + exactLen)) {
                                copySuccess = FALSE;
                            } else {
                                bytesCopied += exactLen;
                                ULONG32 entryLen = l2Dir[slot].Length;
                                if (CACHE_DIR_GET_FREQ(l2Dir[slot].Valid) == 0 && l2Dir[slot].Offset == chunkOffset && entryLen > 0 && entryLen <= payloadLen) {
                                    NovacacheWriteToSharedRing(VolumeId, chunkOffset, entryLen, l2HitFlags, 0, 0, fileObject, StreamEpoch, srcPayload);
                                }
                            }
                        }
                    }
                } __except (EXCEPTION_EXECUTE_HANDLER) {
                    copySuccess = FALSE;
                }

                if (decompBuf != NULL) {
                    if (decompFromLookaside) ExFreeToNPagedLookasideList(&gL2ReadLookaside, decompBuf);
                    else ExFreePoolWithTag(decompBuf, NOVACACHE_TAG);
                }
                if (fromLookaside) ExFreeToNPagedLookasideList(&gL2ReadLookaside, l2Buf);
                else ExFreePoolWithTag(l2Buf, NOVACACHE_TAG);
                ReleaseL2BackendReference(backendId);

                if (!copySuccess) {
                    break;
                }
            }
        } else {
            // Parallel async multi-chunk cross-device L2 read in batches of up to NOVACACHE_MAX_ASYNC_L2_BATCH
            ULONG chunkIdx = 0;
            while (copySuccess && chunkIdx < NumChunks) {
                ULONG batchCount = 0;
                ULONG batchChunkIndices[NOVACACHE_MAX_ASYNC_L2_BATCH];
                while (chunkIdx < NumChunks && batchCount < NOVACACHE_MAX_ASYNC_L2_BATCH) {
                    if ((ChunkSlots[chunkIdx] & 0x80000000) != 0 && !chunkServed[chunkIdx]) {
                        batchChunkIndices[batchCount++] = chunkIdx;
                    }
                    chunkIdx++;
                }
                if (batchCount == 0) {
                    break;
                }

                BOOLEAN slotsFromLookaside = (batchCount <= NOVACACHE_MAX_ASYNC_L2_BATCH && gL2AsyncSlotsLookasideInitialized);
                PNOVACACHE_L2_ASYNC_SLOT slots = slotsFromLookaside
                    ? (PNOVACACHE_L2_ASYNC_SLOT)ExAllocateFromNPagedLookasideList(&gL2AsyncSlotsLookaside)
                    : (PNOVACACHE_L2_ASYNC_SLOT)ExAllocatePool2(
                        POOL_FLAG_NON_PAGED,
                        (SIZE_T)batchCount * sizeof(NOVACACHE_L2_ASYNC_SLOT),
                        NOVACACHE_TAG
                    );
                if (slots == NULL) {
                    copySuccess = FALSE;
                    break;
                }
                RtlZeroMemory(slots, (SIZE_T)batchCount * sizeof(NOVACACHE_L2_ASYNC_SLOT));

                NOVACACHE_L2_ASYNC_BATCH batch;
                KeInitializeEvent(&batch.DoneEvent, NotificationEvent, FALSE);
                batch.Remaining = 1;
                LARGE_INTEGER l2BatchPreTick = KeQueryPerformanceCounter(NULL);

                for (ULONG b = 0; b < batchCount; b++) {
                    ULONG ci = batchChunkIndices[b];
                    ULONG32 s = ChunkSlots[ci] & ~0x80000000;
                    ULONG64 chunkOffset = (StartChunk + ci) * BlockSize;
                    ULONG64 chunkStartInRead = (chunkOffset > Offset) ? (chunkOffset - Offset) : 0;
                    ULONG64 chunkDataOffset = (Offset > chunkOffset) ? (Offset - chunkOffset) : 0;
                    ULONG64 copyLen = BlockSize - chunkDataOffset;
                    if (chunkStartInRead + copyLen > Length) {
                        copyLen = Length - chunkStartInRead;
                    }

                    slots[b].Batch = &batch;
                    slots[b].L2DirSlot = s;
                    slots[b].SeqBefore = l2Dir[s].SequenceNum;
                    slots[b].ChunkOffset = chunkOffset;
                    slots[b].ExactStart = Offset + chunkStartInRead;
                    slots[b].ChunkStartInRead = chunkStartInRead;
                    slots[b].CopyLen = copyLen;
                    ULONG32 validSnap = l2Dir[s].Valid;
                    ULONG32 backendId = CACHE_DIR_GET_BACKEND(validSnap);
                    PFILE_OBJECT slotFo = NULL;
                    if (!AcquireL2BackendReference(backendId, &slotFo)) {
                        copySuccess = FALSE;
                        break;
                    }
                    slots[b].BackendId = backendId;
                    slots[b].L2Fo = slotFo;
                    PDEVICE_OBJECT targetDev = IoGetRelatedDeviceObject(slotFo);

                    BOOLEAN isComp = CACHE_DIR_IS_COMPRESSED(validSnap);
                    ULONG32 compLen = CACHE_DIR_GET_COMP_LEN(validSnap);
                    if (isComp && (compLen == 0 || compLen > BlockSize)) {
                        isComp = FALSE;
                        compLen = 0;
                    }
                    ULONG32 readLen = isComp ? ((compLen + 4095) & ~4095) : BlockSize;
                    if (readLen > BlockSize) readLen = BlockSize;
                    slots[b].IsCompressed = isComp;
                    slots[b].CompLen = compLen;
                    slots[b].ReadLen = readLen;
                    ULONG32 l2_slot_index = l2Dir[s].SlotIndex;

                    BOOLEAN fromLookaside = (BlockSize == 65536 && gL2LookasideInitialized);
                    PVOID l2Buf = fromLookaside
                        ? ExAllocateFromNPagedLookasideList(&gL2ReadLookaside)
                        : ExAllocatePool2(POOL_FLAG_NON_PAGED, BlockSize, NOVACACHE_TAG);
                    if (l2Buf == NULL) {
                        copySuccess = FALSE;
                        break;
                    }
                    slots[b].Buffer = l2Buf;
                    slots[b].FromLookaside = fromLookaside;

                    if ((targetDev->Flags & DO_BUFFERED_IO) != 0) {
                        LARGE_INTEGER blockOffset;
                        blockOffset.QuadPart = (LONGLONG)l2_slot_index * BlockSize;
                        KEVENT syncEv;
                        KeInitializeEvent(&syncEv, NotificationEvent, FALSE);
                        RtlZeroMemory(&slots[b].IoStatus, sizeof(slots[b].IoStatus));
                        PIRP syncIrp = IoBuildSynchronousFsdRequest(
                            IRP_MJ_READ,
                            targetDev,
                            l2Buf,
                            readLen,
                            &blockOffset,
                            &syncEv,
                            &slots[b].IoStatus
                        );
                        if (syncIrp == NULL) {
                            copySuccess = FALSE;
                            break;
                        }
                        syncIrp->Flags |= IRP_NOCACHE;
                        PIO_STACK_LOCATION sSp = IoGetNextIrpStackLocation(syncIrp);
                        sSp->FileObject = slotFo;
                        slots[b].DispatchTick = KeQueryPerformanceCounter(NULL).QuadPart;
                        NTSTATUS sSt = IoCallDriver(targetDev, syncIrp);
                        if (sSt == STATUS_PENDING) {
                            KeWaitForSingleObject(&syncEv, Executive, KernelMode, FALSE, NULL);
                        } else if (!NT_SUCCESS(sSt)) {
                            slots[b].IoStatus.Status = sSt;
                        }
                        slots[b].CompleteTick = KeQueryPerformanceCounter(NULL).QuadPart;
                        slots[b].Dispatched = TRUE;
                        continue;
                    }

                    PIRP irp = IoAllocateIrp(targetDev->StackSize, FALSE);
                    if (irp == NULL) {
                        copySuccess = FALSE;
                        break;
                    }
                    slots[b].Irp = irp;

                    PMDL mdl = IoAllocateMdl(l2Buf, readLen, FALSE, FALSE, irp);
                    if (mdl == NULL) {
                        copySuccess = FALSE;
                        break;
                    }
                    MmBuildMdlForNonPagedPool(mdl);
                    slots[b].Mdl = mdl;

                    irp->Flags = IRP_NOCACHE | IRP_READ_OPERATION;
                    irp->RequestorMode = KernelMode;
                    irp->IoStatus.Status = STATUS_NOT_SUPPORTED;
                    irp->IoStatus.Information = 0;
                    irp->Tail.Overlay.Thread = PsGetCurrentThread();
                    irp->Tail.Overlay.OriginalFileObject = slotFo;
                    irp->UserBuffer = l2Buf;
                    irp->MdlAddress = mdl;

                    PIO_STACK_LOCATION irpSp = IoGetNextIrpStackLocation(irp);
                    irpSp->MajorFunction = IRP_MJ_READ;
                    irpSp->FileObject = slotFo;
                    irpSp->Parameters.Read.Length = readLen;
                    irpSp->Parameters.Read.ByteOffset.QuadPart = (LONGLONG)l2_slot_index * BlockSize;

                    IoSetCompletionRoutine(irp, NovacacheL2AsyncReadCompletion, &slots[b], TRUE, TRUE, TRUE);
                    InterlockedIncrement(&batch.Remaining);
                    slots[b].DispatchTick = KeQueryPerformanceCounter(NULL).QuadPart;
                    slots[b].Dispatched = TRUE;
                    (VOID)IoCallDriver(targetDev, irp);
                }

                if (InterlockedDecrement(&batch.Remaining) > 0) {
                    KeWaitForSingleObject(&batch.DoneEvent, Executive, KernelMode, FALSE, NULL);
                }
                LARGE_INTEGER l2BatchPostTick = KeQueryPerformanceCounter(NULL);

                LONGLONG minDeltaPerBackend[NOVACACHE_MAX_L2_BACKENDS];
                LONGLONG postTickPerBackend[NOVACACHE_MAX_L2_BACKENDS];
                RtlZeroMemory(minDeltaPerBackend, sizeof(minDeltaPerBackend));
                RtlZeroMemory(postTickPerBackend, sizeof(postTickPerBackend));

                for (ULONG b = 0; b < batchCount; b++) {
                    if (slots[b].Mdl != NULL) {
                        if (slots[b].Irp != NULL) {
                            slots[b].Irp->MdlAddress = NULL;
                        }
                        IoFreeMdl(slots[b].Mdl);
                        slots[b].Mdl = NULL;
                    }
                    if (slots[b].Irp != NULL) {
                        IoFreeIrp(slots[b].Irp);
                        slots[b].Irp = NULL;
                    }

                    if (slots[b].Dispatched) {
                        if (NT_SUCCESS(slots[b].IoStatus.Status)) {
                            ULONG32 bi = slots[b].BackendId;
                            if (bi < NOVACACHE_MAX_L2_BACKENDS) {
                                LONGLONG pre = (slots[b].DispatchTick > 0) ? slots[b].DispatchTick : l2BatchPreTick.QuadPart;
                                LONGLONG post = (slots[b].CompleteTick > pre) ? slots[b].CompleteTick : l2BatchPostTick.QuadPart;
                                LONGLONG delta = post - pre;
                                if (delta > 0 && (minDeltaPerBackend[bi] == 0 || delta < minDeltaPerBackend[bi])) {
                                    minDeltaPerBackend[bi] = delta;
                                    postTickPerBackend[bi] = post;
                                }
                            }
                        } else if (NovacacheIsL2DeviceError(slots[b].IoStatus.Status)) {
                            failedBackendMask |= (1u << slots[b].BackendId);
                        }
                    }

                    if (copySuccess && slots[b].Dispatched) {
                        ULONG64 sliceOff = NovacacheBlockOffset(slots[b].ExactStart, BlockSize);
                        ULONG32 s = slots[b].L2DirSlot;
                        ULONG32 exactLen = (ULONG32)slots[b].CopyLen;
                        BOOLEAN isComp = slots[b].IsCompressed;
                        ULONG32 compLen = slots[b].CompLen;
                        PVOID decompBuf = NULL;
                        BOOLEAN decompFromLookaside = FALSE;
                        __try {
                            ULONG64 minNeeded = isComp ? compLen : (sliceOff + slots[b].CopyLen);
                            if (!NT_SUCCESS(slots[b].IoStatus.Status) || slots[b].IoStatus.Information < minNeeded) {
                                copySuccess = FALSE;
                            } else {
                                PVOID srcPayload = slots[b].Buffer;
                                ULONG32 payloadLen = (ULONG32)((slots[b].IoStatus.Information < BlockSize) ? slots[b].IoStatus.Information : BlockSize);
                                if (isComp) {
                                    decompFromLookaside = (BlockSize == 65536 && gL2LookasideInitialized);
                                    decompBuf = decompFromLookaside
                                        ? ExAllocateFromNPagedLookasideList(&gL2ReadLookaside)
                                        : ExAllocatePool2(POOL_FLAG_NON_PAGED, BlockSize, NOVACACHE_TAG);
                                    ULONG32 outSize = 0;
                                    if (decompBuf == NULL ||
                                        !NT_SUCCESS(NovacacheLz4DecompressBlock((const UCHAR *)slots[b].Buffer, compLen, (UCHAR *)decompBuf, BlockSize, &outSize)) ||
                                        outSize < sliceOff + slots[b].CopyLen) {
                                        copySuccess = FALSE;
                                    } else {
                                        srcPayload = decompBuf;
                                        payloadLen = outSize;
                                    }
                                }
                                if (copySuccess) {
                                    RtlCopyMemory((PUCHAR)UserBuffer + slots[b].ChunkStartInRead, (PUCHAR)srcPayload + sliceOff, (SIZE_T)slots[b].CopyLen);
                                    KeMemoryBarrier();
                                    volatile ULONG64 seqAfter = l2Dir[s].SequenceNum;
                                    if (slots[b].SeqBefore != seqAfter || !CACHE_DIR_IS_VALID(l2Dir[s].Valid) || l2Dir[s].VolumeId != VolumeId || l2Dir[s].FileObject != fileObject ||
                                        l2Dir[s].Offset > slots[b].ExactStart || (l2Dir[s].Offset + l2Dir[s].Length) < (slots[b].ExactStart + exactLen)) {
                                        copySuccess = FALSE;
                                    } else {
                                        bytesCopied += exactLen;
                                        ULONG32 entryLen = l2Dir[s].Length;
                                        if (CACHE_DIR_GET_FREQ(l2Dir[s].Valid) == 0 && l2Dir[s].Offset == slots[b].ChunkOffset && entryLen > 0 && entryLen <= payloadLen) {
                                            NovacacheWriteToSharedRing(VolumeId, slots[b].ChunkOffset, entryLen, l2HitFlags, 0, 0, fileObject, StreamEpoch, srcPayload);
                                        }
                                    }
                                }
                            }
                        } __except (EXCEPTION_EXECUTE_HANDLER) {
                            copySuccess = FALSE;
                        }
                        if (decompBuf != NULL) {
                            if (decompFromLookaside) ExFreeToNPagedLookasideList(&gL2ReadLookaside, decompBuf);
                            else ExFreePoolWithTag(decompBuf, NOVACACHE_TAG);
                        }
                    }

                    if (slots[b].Buffer != NULL) {
                        if (slots[b].FromLookaside) ExFreeToNPagedLookasideList(&gL2ReadLookaside, slots[b].Buffer);
                        else ExFreePoolWithTag(slots[b].Buffer, NOVACACHE_TAG);
                        slots[b].Buffer = NULL;
                    }
                    if (slots[b].L2Fo != NULL) {
                        ReleaseL2BackendReference(slots[b].BackendId);
                        slots[b].L2Fo = NULL;
                    }
                }

                for (ULONG32 bi = 0; bi < NOVACACHE_MAX_L2_BACKENDS; bi++) {
                    if (minDeltaPerBackend[bi] > 0) {
                        NovacacheRecordL2ReadLatency(bi, postTickPerBackend[bi] - minDeltaPerBackend[bi], postTickPerBackend[bi]);
                    }
                }

                if (slotsFromLookaside) {
                    ExFreeToNPagedLookasideList(&gL2AsyncSlotsLookaside, slots);
                } else {
                    ExFreePoolWithTag(slots, NOVACACHE_TAG);
                }
            }
        }

        if (failedBackendMask != 0) {
            for (ULONG32 bi = 0; bi < NOVACACHE_MAX_L2_BACKENDS; bi++) {
                if ((failedBackendMask & (1u << bi)) != 0) {
                    InterlockedAnd(&gL2Backends[bi].RefAndState, 0x7FFFFFFF);
                    InterlockedExchange(&gL2Backends[bi].DetachedByDriver, 1);
                    KdPrint(("Novacache: L2 backend %lu device error during read — isolated backend\n", bi));
                }
            }
        }
    }

    *OutBytesCopied = bytesCopied;
    *OutDidL2Io = didL2Io;
    return (copySuccess && bytesCopied == Length);
}

static VOID
NovacachePagingL2WorkerThread(
    _In_ PVOID Context
    )
{
    UNREFERENCED_PARAMETER(Context);

    for (;;) {
        KeWaitForSingleObject(&gPagingL2Sem, Executive, KernelMode, FALSE, NULL);

        KIRQL oldIrql;
        PLIST_ENTRY entry = NULL;
        KeAcquireSpinLock(&gPagingL2QueueLock, &oldIrql);
        if (!IsListEmpty(&gPagingL2Queue)) {
            entry = RemoveHeadList(&gPagingL2Queue);
        }
        KeReleaseSpinLock(&gPagingL2QueueLock, oldIrql);

        if (entry == NULL) {
            if (ReadAcquire(&gPagingWorkersStop) != 0) {
                break;
            }
            continue;
        }

        PNOVACACHE_PAGING_L2_WORK work = CONTAINING_RECORD(entry, NOVACACHE_PAGING_L2_WORK, ListEntry);
        PFLT_CALLBACK_DATA data = work->Data;
        BOOLEAN served = FALSE;

        if (work->StreamCtx != NULL &&
            ReadAcquire(&work->StreamCtx->StreamModified) == 0 &&
            ReadAcquire(&work->StreamCtx->WholeFileActiveWrites) == 0 &&
            !work->StreamCtx->DeleteOnClose &&
            (ULONG32)ReadAcquire(&work->StreamCtx->StreamEpoch) == work->StreamEpochBefore &&
            IsVolumeEnabled(work->VolumeId) &&
            AcquireSharedMemReference()) {
            PSHARED_MEM_HEADER hdr = gSharedMemHeader;
            PCACHE_DIRECTORY_ENTRY dir = gCacheDirectory;
            PCACHE_DIRECTORY_ENTRY l2Dir = gL2CacheDirectory;
            PMDL mdl = data->Iopb->Parameters.Read.MdlAddress;

            if (hdr != NULL && dir != NULL && hdr->BlockSize == work->BlockSize &&
                mdl != NULL && mdl->Next == NULL && MmGetMdlByteCount(mdl) >= work->Length) {
                PVOID userBuffer = MmGetSystemAddressForMdlSafe(mdl, NormalPagePriority | MdlMappingNoExecute);
                if (userBuffer != NULL) {
                    ULONG32 bytesCopied = 0;
                    BOOLEAN didL2Io = FALSE;
                    BOOLEAN ok = NovacacheServeHitChunks(
                        work->VolumeId,
                        work->FileId,
                        work->Offset,
                        work->Length,
                        work->StartChunk,
                        work->NumChunks,
                        work->BlockSize,
                        work->ChunkSlots,
                        userBuffer,
                        TRUE,
                        work->StreamEpochBefore,
                        work->IoClass,
                        &bytesCopied,
                        &didL2Io
                    );

                    if (ok && bytesCopied == work->Length) {
                        if (ReadAcquire(&gActiveFileFences) > 0 &&
                            NovacacheIsFileFenced(work->VolumeId, work->FileId)) {
                            ok = FALSE;
                        }
                        if (ok && (ReadAcquire(&work->StreamCtx->StreamModified) != 0 ||
                                   ReadAcquire(&work->StreamCtx->WholeFileActiveWrites) != 0 ||
                                   work->StreamCtx->DeleteOnClose ||
                                   (ULONG32)ReadAcquire(&work->StreamCtx->StreamEpoch) != work->StreamEpochBefore)) {
                            ok = FALSE;
                        }
                        if (ok) {
                            for (ULONG32 i = 0; i < work->NumChunks; i++) {
                                ULONG32 wb = work->ChunkWbs[i];
                                if (ReadAcquire(&gInflightWriteCount[wb]) != 0 ||
                                    (ULONG32)ReadAcquire(&gBlockWriteEpoch[wb]) != work->ChunkEpochs[i]) {
                                    ok = FALSE;
                                    break;
                                }
                            }
                        }
                    }

                    if (ok && bytesCopied == work->Length) {
                        for (ULONG32 i = 0; i < work->NumChunks; i++) {
                            ULONG32 sid = work->ChunkSlots[i];
                            BOOLEAN isL2 = (sid & 0x80000000) != 0;
                            ULONG32 s = sid & ~0x80000000;
                            if (isL2) {
                                if (l2Dir != NULL) NovacacheTouchDirEntry(&l2Dir[s]);
                            } else {
                                NovacacheTouchDirEntry(&dir[s]);
                            }
                        }
                        PSHARED_MEM_TELEMETRY_TAIL tel = gTelemetryTail;
                        if (tel != NULL) {
                            LARGE_INTEGER hitPostTick = KeQueryPerformanceCounter(NULL);
                            ULONG64 elapsed = ((LONGLONG)hitPostTick.QuadPart > (LONGLONG)work->PreOpTick)
                                ? (ULONG64)((LONGLONG)hitPostTick.QuadPart - (LONGLONG)work->PreOpTick)
                                : 0ULL;
                            if (didL2Io) {
                                if (gPerfMaxIrpTicks > 0 && elapsed > gPerfMaxIrpTicks) {
                                    elapsed = gPerfMaxIrpTicks;
                                }
                                InterlockedIncrement64((volatile LONG64 *)&tel->L2HitIrps);
                                InterlockedAdd64((volatile LONG64 *)&tel->L2HitBytes, (LONG64)bytesCopied);
                                InterlockedAdd64((volatile LONG64 *)&tel->L2HitTicks, (LONG64)elapsed);
                                InterlockedIncrement64((volatile LONG64 *)&tel->PagingL2HitIrps);
                                InterlockedAdd64((volatile LONG64 *)&tel->PagingL2HitBytes, (LONG64)bytesCopied);
                            } else {
                                if (gPerfMaxL1Ticks > 0 && elapsed > gPerfMaxL1Ticks) {
                                    elapsed = gPerfMaxL1Ticks;
                                }
                                InterlockedIncrement64((volatile LONG64 *)&tel->L1HitIrps);
                                InterlockedAdd64((volatile LONG64 *)&tel->L1HitBytes, (LONG64)bytesCopied);
                                InterlockedAdd64((volatile LONG64 *)&tel->L1HitTicks, (LONG64)elapsed);
                                InterlockedIncrement64((volatile LONG64 *)&tel->PagingL1HitIrps);
                                InterlockedAdd64((volatile LONG64 *)&tel->PagingL1HitBytes, (LONG64)bytesCopied);
                            }
                        }
                        InterlockedAdd64(&hdr->CachedHits, work->NumChunks);
                        data->IoStatus.Status = STATUS_SUCCESS;
                        data->IoStatus.Information = work->Length;
                        served = TRUE;
                    }
                }
            }

            if (!served) {
                NovacacheNoteExternalDiskIo();
                PSHARED_MEM_TELEMETRY_TAIL tel = gTelemetryTail;
                if (tel != NULL) {
                    InterlockedIncrement64((volatile LONG64 *)&tel->PagingBypassIrps);
                }
            }
            ReleaseSharedMemReference();
        } else {
            if (AcquireSharedMemReference()) {
                NovacacheNoteExternalDiskIo();
                PSHARED_MEM_TELEMETRY_TAIL tel = gTelemetryTail;
                if (tel != NULL) {
                    InterlockedIncrement64((volatile LONG64 *)&tel->PagingBypassIrps);
                }
                ReleaseSharedMemReference();
            }
        }

        if (work->StreamCtx != NULL) {
            FltReleaseContext(work->StreamCtx);
            work->StreamCtx = NULL;
        }
        if (gPagingL2WorkLookasideInitialized) {
            ExFreeToNPagedLookasideList(&gPagingL2WorkLookaside, work);
        } else {
            ExFreePoolWithTag(work, NOVACACHE_TAG);
        }
        InterlockedDecrement(&gPagingL2Queued);

        FltCompletePendedPreOperation(
            data,
            served ? FLT_PREOP_COMPLETE : FLT_PREOP_SUCCESS_NO_CALLBACK,
            NULL
        );
    }

    PsTerminateSystemThread(STATUS_SUCCESS);
}

static VOID
NovacachePagingWarmWorkerThread(
    _In_ PVOID Context
    )
{
    UNREFERENCED_PARAMETER(Context);
    ULONG pendingSignals = 0;

    for (;;) {
        KeWaitForSingleObject(&gPagingWarmSem, Executive, KernelMode, FALSE, NULL);

        KIRQL oldIrql;
        PLIST_ENTRY entry = NULL;
        KeAcquireSpinLock(&gPagingWarmQueueLock, &oldIrql);
        if (!IsListEmpty(&gPagingWarmQueue)) {
            entry = RemoveHeadList(&gPagingWarmQueue);
        }
        KeReleaseSpinLock(&gPagingWarmQueueLock, oldIrql);

        if (entry == NULL) {
            if (pendingSignals > 0 && AcquireSharedMemReference()) {
                if (gSharedMemEvent != NULL) {
                    KeSetEvent(gSharedMemEvent, 0, FALSE);
                }
                ReleaseSharedMemReference();
                pendingSignals = 0;
            }
            if (ReadAcquire(&gPagingWorkersStop) != 0) {
                break;
            }
            continue;
        }

        PNOVACACHE_PAGING_WARM_CHUNK item = CONTAINING_RECORD(entry, NOVACACHE_PAGING_WARM_CHUNK, ListEntry);

        if (AcquireSharedMemReference()) {
            PSHARED_MEM_HEADER hdr = gSharedMemHeader;
            PSHARED_MEM_TELEMETRY_TAIL tel = gTelemetryTail;

            if (item->RecordMissTelemetry && tel != NULL &&
                item->PreOpTick > 0 && (LONGLONG)item->PostOpTick > (LONGLONG)item->PreOpTick) {
                ULONG64 elapsed = (ULONG64)((LONGLONG)item->PostOpTick - (LONGLONG)item->PreOpTick);
                ULONG64 clamped = (gPerfMaxIrpTicks > 0 && elapsed > gPerfMaxIrpTicks) ? gPerfMaxIrpTicks : elapsed;
                ULONG64 irpLen = (ULONG64)item->TotalIrpLen;
                InterlockedIncrement64((volatile LONG64 *)&tel->MissIrps);
                InterlockedAdd64((volatile LONG64 *)&tel->MissBytes, (LONG64)irpLen);
                InterlockedAdd64((volatile LONG64 *)&tel->MissTicks, (LONG64)clamped);
                BOOLEAN isPhys = FALSE;
                if (gPerfMinPhysTicks > 0 && clamped >= gPerfMinPhysTicks) {
                    if (gPerfFreq == 0 || gPerfFreq > 4000000000ULL || clamped >= (gPerfFreq / 100ULL)) {
                        isPhys = TRUE;
                    } else if ((clamped * 2500000000ULL) >= (irpLen * gPerfFreq)) {
                        isPhys = TRUE;
                    }
                }
                if (isPhys) {
                    InterlockedIncrement64((volatile LONG64 *)&tel->PhysMissIrps);
                    InterlockedAdd64((volatile LONG64 *)&tel->PhysMissBytes, (LONG64)irpLen);
                    InterlockedAdd64((volatile LONG64 *)&tel->PhysMissTicks, (LONG64)clamped);
                    if (irpLen >= 131072u) {
                        InterlockedAdd64((volatile LONG64 *)&tel->LargePhysMissBytes, (LONG64)irpLen);
                        InterlockedAdd64((volatile LONG64 *)&tel->LargePhysMissTicks, (LONG64)clamped);
                    }
                }
            }

            if (hdr != NULL && hdr->BlockSize > 0 && item->DataBuf != NULL && item->CopyLen > 0 &&
                item->StreamCtx != NULL &&
                ReadAcquire(&item->StreamCtx->StreamModified) == 0 &&
                ReadAcquire(&item->StreamCtx->WholeFileActiveWrites) == 0 &&
                !item->StreamCtx->DeleteOnClose &&
                (ULONG32)ReadAcquire(&item->StreamCtx->StreamEpoch) == item->StreamEpochBefore &&
                IsVolumeEnabled(item->VolumeId) &&
                !(ReadAcquire(&gActiveFileFences) > 0 && NovacacheIsFileFenced(item->VolumeId, item->FileId))) {
                ULONG64 ringUsed = hdr->Head - hdr->Tail;
                ULONG32 ringCap = hdr->RingCapacity;
                ULONG32 reservedCrit = (ringCap >= 256) ? (ringCap / 4) : 64;
                if (reservedCrit > 512) reservedCrit = 512;

                if (ringCap > reservedCrit + 64 && ringUsed + 1 + reservedCrit < (ULONG64)ringCap) {
                    BOOLEAN isCached = FALSE;
                    PCACHE_DIRECTORY_ENTRY dir = gCacheDirectory;
                    ULONG32 capacity = hdr->Capacity;
                    if (dir != NULL && capacity > 0) {
                        ULONG32 numBuckets = capacity / 4;
                        if (numBuckets > 0) {
                            ULONG64 chunkIdx = NovacacheBlockIdx(item->ExactOffset, hdr->BlockSize);
                            ULONG32 bucket = NovacacheHashBucket(item->VolumeId, item->FileId, chunkIdx, numBuckets);
                            ULONG32 l1Base = bucket * 4;
                            for (ULONG w = 0; w < 4; w++) {
                                ULONG32 s = l1Base + w;
                                if (s < capacity && CACHE_DIR_IS_VALID(dir[s].Valid) &&
                                    dir[s].VolumeId == item->VolumeId &&
                                    dir[s].FileObject == (PVOID)item->FileId &&
                                    dir[s].Offset <= item->ExactOffset &&
                                    (dir[s].Offset + dir[s].Length) >= (item->ExactOffset + item->CopyLen)) {
                                    isCached = TRUE;
                                    break;
                                }
                            }
                        }
                    }

                    if (!isCached) {
                        ULONG32 ringFlags = ((ULONG32)item->IoClass << SHARED_MEM_IO_CLASS_SHIFT) & SHARED_MEM_IO_CLASS_MASK;
                        if (NovacacheWriteToSharedRingEx(
                                item->VolumeId,
                                item->ExactOffset,
                                item->CopyLen,
                                ringFlags,
                                item->PreOpTick,
                                item->PostOpTick,
                                (PVOID)item->FileId,
                                item->StreamEpochBefore,
                                item->DataBuf,
                                TRUE,
                                item->WriteBucket,
                                item->ExpectedBlockEpoch,
                                item->StreamCtx,
                                FALSE,
                                NULL)) {
                            InterlockedIncrement64(&hdr->CachedReadsTotal);
                            if (tel != NULL) {
                                InterlockedIncrement64((volatile LONG64 *)&tel->PagingWarmChunks);
                            }
                            pendingSignals++;
                        }
                    }
                }
            }

            if (pendingSignals > 0 && (pendingSignals >= 8 || ReadAcquire(&gPagingWarmQueuedChunks) <= 1)) {
                if (gSharedMemEvent != NULL) {
                    KeSetEvent(gSharedMemEvent, 0, FALSE);
                }
                pendingSignals = 0;
            }
            ReleaseSharedMemReference();
        }

        if (item->DataBuf != NULL) {
            if (item->FromLookaside) {
                ExFreeToNPagedLookasideList(&gL2ReadLookaside, item->DataBuf);
            } else {
                ExFreePoolWithTag(item->DataBuf, NOVACACHE_TAG);
            }
            item->DataBuf = NULL;
        }
        if (item->StreamCtx != NULL) {
            FltReleaseContext(item->StreamCtx);
            item->StreamCtx = NULL;
        }
        if (gPagingWarmLookasideInitialized) {
            ExFreeToNPagedLookasideList(&gPagingWarmLookaside, item);
        } else {
            ExFreePoolWithTag(item, NOVACACHE_TAG);
        }
        InterlockedDecrement(&gPagingWarmQueuedChunks);
    }

    PsTerminateSystemThread(STATUS_SUCCESS);
}

FLT_PREOP_CALLBACK_STATUS
NovacachePreOperationReadWrite(
    _Inout_ PFLT_CALLBACK_DATA Data,
    _In_    PCFLT_RELATED_OBJECTS FltObjects,
    _Out_   PVOID *CompletionContext
    )
{
    PNOVACACHE_INSTANCE_CONTEXT ctx = NULL;
    NTSTATUS status;

    status = FltGetInstanceContext(FltObjects->Instance,
                                   (PFLT_CONTEXT *)&ctx);
    if (!NT_SUCCESS(status) || ctx == NULL) {
        return FLT_PREOP_SUCCESS_NO_CALLBACK;
    }

    ULONG32 volId = ctx->VolumeId;

    if (Data->Iopb->MajorFunction == IRP_MJ_READ) {
        PVOID svcPid = ReadPointerAcquire(&gServiceProcessId);
        if (svcPid != NULL && PsGetCurrentProcessId() == svcPid) {
            FltReleaseContext(ctx);
            return FLT_PREOP_SUCCESS_NO_CALLBACK;
        }

        BOOLEAN isPagingIo = FlagOn(Data->Iopb->IrpFlags, IRP_PAGING_IO);
        BOOLEAN isNestedOuterRead = FALSE;

        if (!IsVolumeEnabled(volId)) {
            InterlockedIncrement64(&ctx->ReadOps);
            FltReleaseContext(ctx);
            return FLT_PREOP_SUCCESS_NO_CALLBACK;
        }

        if (isPagingIo && AcquireSharedMemReference()) {
            PSHARED_MEM_TELEMETRY_TAIL tel = gTelemetryTail;
            if (tel != NULL) {
                InterlockedIncrement64((volatile LONG64 *)&tel->PagingReadIrps);
                InterlockedAdd64((volatile LONG64 *)&tel->PagingReadBytes, (LONG64)Data->Iopb->Parameters.Read.Length);
            }
            ReleaseSharedMemReference();
        }

        if (Data->Iopb->Parameters.Read.ByteOffset.QuadPart < 0) {
            if (isPagingIo && AcquireSharedMemReference()) {
                NovacacheNoteExternalDiskIo();
                PSHARED_MEM_TELEMETRY_TAIL tel = gTelemetryTail;
                if (tel != NULL) {
                    InterlockedIncrement64((volatile LONG64 *)&tel->PagingBypassIrps);
                }
                ReleaseSharedMemReference();
            }
            InterlockedIncrement64(&ctx->ReadOps);
            FltReleaseContext(ctx);
            return FLT_PREOP_SUCCESS_NO_CALLBACK;
        }

        ULONG64 offset = (ULONG64)Data->Iopb->Parameters.Read.ByteOffset.QuadPart;
        ULONG length = Data->Iopb->Parameters.Read.Length;

        if (isPagingIo) {
            PMDL pMdl = Data->Iopb->Parameters.Read.MdlAddress;
            PIRP topLevel = IoGetTopLevelIrp();
            BOOLEAN validPaging =
                FLT_IS_IRP_OPERATION(Data) &&
                KeGetCurrentIrql() <= APC_LEVEL &&
                length > 0 &&
                pMdl != NULL &&
                pMdl->Next == NULL &&
                MmGetMdlByteCount(pMdl) >= length &&
                !FsRtlIsPagingFile(FltObjects->FileObject) &&
                topLevel != (PIRP)FSRTL_MOD_WRITE_TOP_LEVEL_IRP;

            if (!validPaging) {
                if (AcquireSharedMemReference()) {
                    NovacacheNoteExternalDiskIo();
                    PSHARED_MEM_TELEMETRY_TAIL tel = gTelemetryTail;
                    if (tel != NULL) {
                        InterlockedIncrement64((volatile LONG64 *)&tel->PagingBypassIrps);
                    }
                    ReleaseSharedMemReference();
                }
                InterlockedIncrement64(&ctx->ReadOps);
                FltReleaseContext(ctx);
                return FLT_PREOP_SUCCESS_NO_CALLBACK;
            }

            isNestedOuterRead =
                (topLevel == (PIRP)FSRTL_FAST_IO_TOP_LEVEL_IRP) ||
                ((ULONG_PTR)topLevel > FSRTL_MAX_TOP_LEVEL_IRP_FLAG);
        }

        PNOVACACHE_STREAM_CONTEXT cachedSc = NULL;
        if (!NT_SUCCESS(FltGetStreamContext(FltObjects->Instance, FltObjects->FileObject, (PFLT_CONTEXT *)&cachedSc))) {
            cachedSc = NULL;
        }

        if (isPagingIo) {
            if (cachedSc == NULL ||
                cachedSc->CacheableChecked == 0 ||
                cachedSc->FileId == 0 ||
                cachedSc->DeleteOnClose ||
                ReadAcquire(&cachedSc->StreamModified) != 0 ||
                ReadAcquire(&cachedSc->WholeFileActiveWrites) != 0 ||
                ReadAcquire(&cachedSc->EofValid) == 0 ||
                offset >= (ULONG64)ReadAcquire64(&cachedSc->CachedEof)) {
                if (AcquireSharedMemReference()) {
                    NovacacheNoteExternalDiskIo();
                    PSHARED_MEM_TELEMETRY_TAIL tel = gTelemetryTail;
                    if (tel != NULL) {
                        InterlockedIncrement64((volatile LONG64 *)&tel->PagingBypassIrps);
                    }
                    ReleaseSharedMemReference();
                }
                if (cachedSc != NULL) FltReleaseContext(cachedSc);
                InterlockedIncrement64(&ctx->ReadOps);
                FltReleaseContext(ctx);
                return FLT_PREOP_SUCCESS_NO_CALLBACK;
            }
        }

        if (!NovacacheIsCacheableFileObjectFast(FltObjects, cachedSc)) {
            if (AcquireSharedMemReference()) {
                NovacacheNoteExternalDiskIo();
                if (isPagingIo && gTelemetryTail != NULL) {
                    InterlockedIncrement64((volatile LONG64 *)&gTelemetryTail->PagingBypassIrps);
                }
                ReleaseSharedMemReference();
            }
            if (cachedSc != NULL) FltReleaseContext(cachedSc);
            InterlockedIncrement64(&ctx->ReadOps);
            FltReleaseContext(ctx);
            return FLT_PREOP_SUCCESS_NO_CALLBACK;
        }

        if (length > 0) {
            // Lock user buffer if it's a user-mode address and we don't have MDL yet, so it is safe in PostOp.
            // Never call FltLockUserBuffer on IRP_PAGING_IO (already validated single MDL above).
            if (!isPagingIo && FLT_IS_IRP_OPERATION(Data)) {
                if (Data->Iopb->Parameters.Read.MdlAddress == NULL) {
                    PVOID rawBuffer = Data->Iopb->Parameters.Read.ReadBuffer;
                    if (rawBuffer != NULL && (ULONG_PTR)rawBuffer < MmUserProbeAddress) {
                        __try {
                            FltLockUserBuffer(Data);
                        } __except (EXCEPTION_EXECUTE_HANDLER) {
                            KdPrint(("Novacache: Exception in FltLockUserBuffer: 0x%08x\n", GetExceptionCode()));
                        }
                    }
                }
            }

            LARGE_INTEGER perfFreq;
            LARGE_INTEGER preOpTick = KeQueryPerformanceCounter(&perfFreq);
            *CompletionContext = NULL;

            ULONG32 blockSizeHdr = 65536;
            ULONG64 startChunk = 0;
            ULONG64 endChunk = 0;
            ULONG numChunks = 0;
            BOOLEAN trackRead = FALSE;
            ULONG32 chunkEpochs[NOVACACHE_MAX_TRACKED_CHUNKS];
            ULONG32 chunkWbs[NOVACACHE_MAX_TRACKED_CHUNKS];
            ULONG64 missFileId = 0;
            ULONG32 missStreamEpoch = 0;
            ULONG missOrigNumChunks = 0;
            LONGLONG missCachedEof = 0;
            BOOLEAN missEofValid = FALSE;
            UCHAR missIoClass = IO_CLASS_NORMAL;
            BOOLEAN allowMissCallback = FALSE;

            if (AcquireSharedMemReference()) {
                PSHARED_MEM_HEADER hdr = gSharedMemHeader;
                PCACHE_DIRECTORY_ENTRY dir = gCacheDirectory;
                PUCHAR cacheData = gCacheData;

                if (hdr && dir && cacheData && hdr->BlockSize > 0) {
                    blockSizeHdr = hdr->BlockSize;
                    startChunk = NovacacheBlockIdx(offset, blockSizeHdr);
                    endChunk = NovacacheBlockIdx(offset + length - 1, blockSizeHdr);
                    numChunks = (ULONG)(endChunk - startChunk + 1);
                    trackRead = (numChunks <= NOVACACHE_MAX_TRACKED_CHUNKS);
                    missOrigNumChunks = numChunks;
                    ULONG32 capacity = hdr->Capacity;

                    if (capacity > 0) {
                        ULONG32 numBuckets = capacity / 4;
                        PVOID fileObject = NULL;
                        ULONG64 fileId = 0;
                        LONGLONG cachedEof = 0;
                        BOOLEAN eofValid = FALSE;
                        if (cachedSc != NULL) {
                            fileId = cachedSc->FileId;
                            eofValid = (ReadAcquire(&cachedSc->EofValid) != 0);
                            cachedEof = eofValid ? ReadAcquire64(&cachedSc->CachedEof) : 0;
                            missIoClass = cachedSc->IoClass;
                        } else if (!isPagingIo && NT_SUCCESS(NovacacheGetStreamInfo(FltObjects->Instance, FltObjects->FileObject, TRUE, &fileId, &cachedEof, &eofValid))) {
                            // fetched stream info
                        } else {
                            if (isPagingIo && gTelemetryTail != NULL) {
                                InterlockedIncrement64((volatile LONG64 *)&gTelemetryTail->PagingBypassIrps);
                            }
                            ReleaseSharedMemReference();
                            if (cachedSc != NULL) FltReleaseContext(cachedSc);
                            FltReleaseContext(ctx);
                            return FLT_PREOP_SUCCESS_NO_CALLBACK;
                        }
                        fileObject = (PVOID)fileId;
                        missFileId = fileId;
                        missCachedEof = cachedEof;
                        missEofValid = eofValid;

                        if (cachedSc != NULL) {
                            LONG wfActive = ReadAcquire(&cachedSc->WholeFileActiveWrites);
                            missStreamEpoch = (ULONG32)ReadAcquire(&cachedSc->StreamEpoch);
                            if (wfActive != 0 || (isPagingIo && ReadAcquire(&cachedSc->StreamModified) != 0)) {
                                if (isPagingIo && gTelemetryTail != NULL) {
                                    InterlockedIncrement64((volatile LONG64 *)&gTelemetryTail->PagingBypassIrps);
                                }
                                ReleaseSharedMemReference();
                                FltReleaseContext(cachedSc);
                                FltReleaseContext(ctx);
                                return FLT_PREOP_SUCCESS_NO_CALLBACK;
                            }
                        }

                        if (!trackRead) {
                            PSHARED_MEM_TELEMETRY_TAIL tel = gTelemetryTail;
                            if (tel != NULL) {
                                InterlockedIncrement64((volatile LONG64 *)&tel->OversizedReadIrps);
                                InterlockedAdd64((volatile LONG64 *)&tel->OversizedReadBytes, (LONG64)length);
                                if (isPagingIo) {
                                    InterlockedIncrement64((volatile LONG64 *)&tel->PagingBypassIrps);
                                }
                            }
                            ReleaseSharedMemReference();
                            if (cachedSc != NULL) FltReleaseContext(cachedSc);
                            InterlockedIncrement64(&ctx->ReadOps);
                            FltReleaseContext(ctx);
                            return FLT_PREOP_SUCCESS_NO_CALLBACK;
                        }

                        if (numBuckets > 0) {
                            ULONG32 chunkSlots[NOVACACHE_MAX_TRACKED_CHUNKS];
                            BOOLEAN allChunksInL1OrL2 = TRUE;
                            BOOLEAN needsL2DiskIo = FALSE;
                            ULONG64 curTail = (ULONG64)ReadAcquire64((volatile LONG64 *)&hdr->Tail);
                            for (ULONG i = 0; i < numChunks; i++) {
                                ULONG32 wb = NovacacheHashBucket(volId, fileId, startChunk + i, NOVACACHE_WRITE_BUCKETS);
                                chunkWbs[i] = wb;
                                if (ReadAcquire(&gInflightWriteCount[wb]) != 0) {
                                    if (isPagingIo && gTelemetryTail != NULL) {
                                        InterlockedIncrement64((volatile LONG64 *)&gTelemetryTail->PagingBypassIrps);
                                    }
                                    ReleaseSharedMemReference();
                                    if (cachedSc != NULL) FltReleaseContext(cachedSc);
                                    InterlockedIncrement64(&ctx->ReadOps);
                                    FltReleaseContext(ctx);
                                    return FLT_PREOP_SUCCESS_NO_CALLBACK;
                                }
                                chunkEpochs[i] = (ULONG32)ReadAcquire(&gBlockWriteEpoch[wb]);
                                if (NovacacheIsBucketFenced(wb, curTail)) {
                                    allChunksInL1OrL2 = FALSE;
                                }
                            }
                            allowMissCallback = TRUE;

                            if (allChunksInL1OrL2 &&
                                ReadAcquire(&gActiveFileFences) > 0 &&
                                NovacacheIsFileFenced(volId, fileId)) {
                                allChunksInL1OrL2 = FALSE;
                            }
                            ULONG32 l2OnlineMask = 0;
                            if (gL2CacheDirectory != NULL && hdr->L2Capacity >= 4) {
                                for (ULONG32 bi = 0; bi < NOVACACHE_MAX_L2_BACKENDS; bi++) {
                                    LONG st = ReadAcquire(&gL2Backends[bi].RefAndState);
                                    if ((st & 0x80000000) == 0) {
                                        continue;
                                    }
                                    if (isPagingIo && gL2Backends[bi].VolumeId == volId) {
                                        continue;
                                    }
                                    ULONG32 inflight = (ULONG32)(st & 0x7FFFFFFF);
                                    ULONG32 maxInflight = gL2Backends[bi].MaxInflight;
                                    if (maxInflight == 0) maxInflight = 16;
                                    if (inflight >= maxInflight) {
                                        continue;
                                    }
                                    ULONG32 maxBatch = gL2Backends[bi].MaxBatchChunks;
                                    if (maxBatch == 0) maxBatch = 64;
                                    if (numChunks > maxBatch) {
                                        continue;
                                    }
                                    LONGLONG bypassUntil = ReadAcquire64(&gL2Backends[bi].BypassUntilTick);
                                    if (bypassUntil != 0 && preOpTick.QuadPart < bypassUntil) {
                                        continue;
                                    }
                                    l2OnlineMask |= (1u << bi);
                                }
                            }
                            BOOLEAN l2Available = (l2OnlineMask != 0);
                            ULONG32 l2Capacity = hdr->L2Capacity;
                            PCACHE_DIRECTORY_ENTRY l2Dir = gL2CacheDirectory;
                            ULONG32 numL2Buckets = l2Capacity / 4;

                            if (allChunksInL1OrL2) {
                                for (ULONG i = 0; i < numChunks; i++) {
                                    ULONG64 blockIdx = startChunk + i;
                                    ULONG64 chunkOffset = blockIdx * blockSizeHdr;
                                    ULONG32 bucket = NovacacheHashBucket(volId, fileId, blockIdx, numBuckets);
                                    ULONG32 l1Base = bucket * 4;

                                    ULONG64 chunkStartInRead = (chunkOffset > offset) ? (chunkOffset - offset) : 0;
                                    ULONG64 chunkDataOffset = (offset > chunkOffset) ? (offset - chunkOffset) : 0;
                                    ULONG64 copyLen = blockSizeHdr - chunkDataOffset;
                                    if (chunkStartInRead + copyLen > length) {
                                        copyLen = length - chunkStartInRead;
                                    }

                                    ULONG64 exactStart = offset + chunkStartInRead;
                                    ULONG32 exactLen = (ULONG32)copyLen;

                                    LONG l1HitWay = -1;
                                    for (ULONG w = 0; w < 4; w++) {
                                        ULONG32 s = l1Base + w;
                                        if (s < capacity && CACHE_DIR_IS_VALID(dir[s].Valid) && dir[s].VolumeId == volId && dir[s].FileObject == fileObject &&
                                            dir[s].Offset <= exactStart && (dir[s].Offset + dir[s].Length) >= (exactStart + exactLen)) {
                                            l1HitWay = (LONG)w;
                                            chunkSlots[i] = s;
                                            break;
                                        }
                                    }
                                    if (l1HitWay >= 0) {
                                        continue;
                                    }
                                    if (l2Available && numL2Buckets > 0) {
                                        ULONG32 l2Bucket = NovacacheHashBucket(volId, fileId, blockIdx, numL2Buckets);
                                        ULONG32 baseSlot = l2Bucket * 4;
                                        LONG l2HitWay = -1;
                                        for (ULONG j = 0; j < 4; j++) {
                                            ULONG32 s = baseSlot + j;
                                            if (s < l2Capacity) {
                                                ULONG32 v = (ULONG32)ReadAcquire((volatile LONG *)&l2Dir[s].Valid);
                                                ULONG32 bid = CACHE_DIR_GET_BACKEND(v);
                                                if (CACHE_DIR_IS_VALID(v) &&
                                                    (l2OnlineMask & (1u << bid)) != 0 &&
                                                    l2Dir[s].VolumeId == volId && l2Dir[s].FileObject == fileObject &&
                                                    l2Dir[s].Offset <= exactStart && (l2Dir[s].Offset + l2Dir[s].Length) >= (exactStart + exactLen)) {
                                                    l2HitWay = (LONG)j;
                                                    chunkSlots[i] = 0x80000000 | s;
                                                    if (!CACHE_DIR_IS_SAME_BYTE(v)) {
                                                        needsL2DiskIo = TRUE;
                                                    }
                                                    break;
                                                }
                                            }
                                        }
                                        if (l2HitWay < 0) {
                                            allChunksInL1OrL2 = FALSE;
                                            break;
                                        }
                                    } else {
                                        allChunksInL1OrL2 = FALSE;
                                        break;
                                    }
                                }
                            }

                            if (allChunksInL1OrL2) {
                                // Fast path: skip FltQueryInformationFile when cached EOF covers this read
                                BOOLEAN safeToComplete = TRUE;
                                if (!eofValid || (LONGLONG)(offset + length) > cachedEof) {
                                    if (isPagingIo) {
                                        // Never query EOF or serve EOF-straddling pages from cache on paging I/O.
                                        safeToComplete = FALSE;
                                    } else if (KeGetCurrentIrql() == PASSIVE_LEVEL) {
                                        FILE_STANDARD_INFORMATION stdInfo;
                                        NTSTATUS qStatus = FltQueryInformationFile(
                                            FltObjects->Instance,
                                            FltObjects->FileObject,
                                            &stdInfo,
                                            sizeof(stdInfo),
                                            FileStandardInformation,
                                            NULL
                                        );
                                        if (NT_SUCCESS(qStatus)) {
                                            ULONG64 eof = (ULONG64)stdInfo.EndOfFile.QuadPart;
                                            NovacacheSetStreamEof(FltObjects->Instance, FltObjects->FileObject, stdInfo.EndOfFile.QuadPart, FALSE);
                                            if (offset >= eof) {
                                                Data->IoStatus.Status = STATUS_END_OF_FILE;
                                                Data->IoStatus.Information = 0;
                                                ReleaseSharedMemReference();
                                                if (cachedSc != NULL) FltReleaseContext(cachedSc);
                                                FltReleaseContext(ctx);
                                                return FLT_PREOP_COMPLETE;
                                            }
                                            if (offset + length > eof) {
                                                length = (ULONG)(eof - offset);
                                                if (length == 0) {
                                                    Data->IoStatus.Status = STATUS_END_OF_FILE;
                                                    Data->IoStatus.Information = 0;
                                                    ReleaseSharedMemReference();
                                                    if (cachedSc != NULL) FltReleaseContext(cachedSc);
                                                    FltReleaseContext(ctx);
                                                    return FLT_PREOP_COMPLETE;
                                                }
                                                endChunk = NovacacheBlockIdx(offset + length - 1, blockSizeHdr);
                                                numChunks = (ULONG)(endChunk - startChunk + 1);
                                            }
                                        } else {
                                            safeToComplete = FALSE;
                                        }
                                    } else {
                                        safeToComplete = FALSE;
                                    }
                                }

                                if (!safeToComplete) {
                                    allChunksInL1OrL2 = FALSE;
                                }
                            }

                            if (allChunksInL1OrL2 && isPagingIo && needsL2DiskIo) {
                                if (gPagingL2ThreadCount > 0 && gPagingL2WorkLookasideInitialized && cachedSc != NULL) {
                                    LONG q = InterlockedIncrement(&gPagingL2Queued);
                                    if (q <= NOVACACHE_PAGING_L2_MAX_QUEUE) {
                                        PNOVACACHE_PAGING_L2_WORK work = (PNOVACACHE_PAGING_L2_WORK)ExAllocateFromNPagedLookasideList(&gPagingL2WorkLookaside);
                                        if (work != NULL) {
                                            work->Data = Data;
                                            work->StreamCtx = cachedSc;
                                            cachedSc = NULL; // ownership transferred to worker
                                            work->PreOpTick = (ULONG64)preOpTick.QuadPart;
                                            work->FileId = fileId;
                                            work->Offset = offset;
                                            work->StartChunk = startChunk;
                                            work->VolumeId = volId;
                                            work->Length = length;
                                            work->NumChunks = numChunks;
                                            work->BlockSize = blockSizeHdr;
                                            work->StreamEpochBefore = missStreamEpoch;
                                            work->IoClass = missIoClass;
                                            RtlCopyMemory(work->ChunkSlots, chunkSlots, numChunks * sizeof(ULONG32));
                                            RtlCopyMemory(work->ChunkWbs, chunkWbs, numChunks * sizeof(ULONG32));
                                            RtlCopyMemory(work->ChunkEpochs, chunkEpochs, numChunks * sizeof(ULONG32));

                                            // CRITICAL: release shared-mem & instance refs BEFORE enqueueing so worker can complete immediately.
                                            ReleaseSharedMemReference();
                                            FltReleaseContext(ctx);

                                            KIRQL oldIrql;
                                            KeAcquireSpinLock(&gPagingL2QueueLock, &oldIrql);
                                            InsertTailList(&gPagingL2Queue, &work->ListEntry);
                                            KeReleaseSpinLock(&gPagingL2QueueLock, oldIrql);
                                            KeReleaseSemaphore(&gPagingL2Sem, IO_NO_INCREMENT, 1, FALSE);
                                            return FLT_PREOP_PENDING;
                                        }
                                    }
                                    InterlockedDecrement(&gPagingL2Queued);
                                }
                                // Queue full / OOM fallback: pass through to NTFS without blocking.
                                allChunksInL1OrL2 = FALSE;
                                allowMissCallback = FALSE;
                            }

                            if (allChunksInL1OrL2) {
                                PVOID userBuffer = NULL;
                                if (FLT_IS_IRP_OPERATION(Data)) {
                                    if (Data->Iopb->Parameters.Read.MdlAddress != NULL) {
                                        userBuffer = MmGetSystemAddressForMdlSafe(Data->Iopb->Parameters.Read.MdlAddress, NormalPagePriority | MdlMappingNoExecute);
                                    } else if (!isPagingIo) {
                                        PVOID rawBuffer = Data->Iopb->Parameters.Read.ReadBuffer;
                                        if (rawBuffer != NULL && (ULONG_PTR)rawBuffer >= MmUserProbeAddress) {
                                            userBuffer = rawBuffer;
                                        }
                                    }
                                } else if (!isPagingIo) {
                                    userBuffer = Data->Iopb->Parameters.Read.ReadBuffer;
                                }

                                if (userBuffer != NULL) {
                                    ULONG32 bytesCopied = 0;
                                    BOOLEAN didL2Io = FALSE;
                                    BOOLEAN allowL2Io = (!isPagingIo && KeGetCurrentIrql() == PASSIVE_LEVEL);
                                    BOOLEAN copySuccess = NovacacheServeHitChunks(
                                        volId,
                                        fileId,
                                        offset,
                                        length,
                                        startChunk,
                                        numChunks,
                                        CACHE_BLOCK_SIZE,
                                        chunkSlots,
                                        userBuffer,
                                        allowL2Io,
                                        missStreamEpoch,
                                        missIoClass,
                                        &bytesCopied,
                                        &didL2Io
                                    );

                                    if (copySuccess && bytesCopied == length) {
                                        if (ReadAcquire(&gActiveFileFences) > 0 &&
                                            NovacacheIsFileFenced(volId, fileId)) {
                                            copySuccess = FALSE;
                                        }
                                        if (copySuccess && cachedSc != NULL) {
                                            if (ReadAcquire(&cachedSc->WholeFileActiveWrites) != 0 ||
                                                (ULONG32)ReadAcquire(&cachedSc->StreamEpoch) != missStreamEpoch ||
                                                (isPagingIo && (cachedSc->DeleteOnClose || ReadAcquire(&cachedSc->StreamModified) != 0))) {
                                                copySuccess = FALSE;
                                            }
                                        }
                                        if (copySuccess) {
                                            for (ULONG i = 0; i < numChunks; i++) {
                                                ULONG32 wb = chunkWbs[i];
                                                if (ReadAcquire(&gInflightWriteCount[wb]) != 0 ||
                                                    (ULONG32)ReadAcquire(&gBlockWriteEpoch[wb]) != chunkEpochs[i]) {
                                                    copySuccess = FALSE;
                                                    break;
                                                }
                                            }
                                        }
                                    }

                                    if (copySuccess && bytesCopied == length) {
                                        for (ULONG i = 0; i < numChunks; i++) {
                                            ULONG32 sid = chunkSlots[i];
                                            BOOLEAN isL2 = (sid & 0x80000000) != 0;
                                            ULONG32 s = sid & ~0x80000000;
                                            NovacacheTouchDirEntry(isL2 ? &l2Dir[s] : &dir[s]);
                                        }
                                        if (!isPagingIo && FlagOn(FltObjects->FileObject->Flags, FO_SYNCHRONOUS_IO)) {
                                            FltObjects->FileObject->CurrentByteOffset.QuadPart = (LONGLONG)(offset + length);
                                        }
                                        {
                                            PSHARED_MEM_TELEMETRY_TAIL tel = gTelemetryTail;
                                            if (tel != NULL) {
                                                LARGE_INTEGER hitPostTick = KeQueryPerformanceCounter(NULL);
                                                ULONG64 elapsed = (hitPostTick.QuadPart > preOpTick.QuadPart)
                                                    ? (ULONG64)(hitPostTick.QuadPart - preOpTick.QuadPart)
                                                    : 0ULL;
                                                if (didL2Io) {
                                                    if (gPerfMaxIrpTicks > 0 && elapsed > gPerfMaxIrpTicks) {
                                                        elapsed = gPerfMaxIrpTicks;
                                                    }
                                                    InterlockedIncrement64((volatile LONG64 *)&tel->L2HitIrps);
                                                    InterlockedAdd64((volatile LONG64 *)&tel->L2HitBytes, (LONG64)bytesCopied);
                                                    InterlockedAdd64((volatile LONG64 *)&tel->L2HitTicks, (LONG64)elapsed);
                                                    if (isPagingIo) {
                                                        InterlockedIncrement64((volatile LONG64 *)&tel->PagingL2HitIrps);
                                                        InterlockedAdd64((volatile LONG64 *)&tel->PagingL2HitBytes, (LONG64)bytesCopied);
                                                    }
                                                } else {
                                                    if (gPerfMaxL1Ticks > 0 && elapsed > gPerfMaxL1Ticks) {
                                                        elapsed = gPerfMaxL1Ticks;
                                                    }
                                                    InterlockedIncrement64((volatile LONG64 *)&tel->L1HitIrps);
                                                    InterlockedAdd64((volatile LONG64 *)&tel->L1HitBytes, (LONG64)bytesCopied);
                                                    InterlockedAdd64((volatile LONG64 *)&tel->L1HitTicks, (LONG64)elapsed);
                                                    if (isPagingIo) {
                                                        InterlockedIncrement64((volatile LONG64 *)&tel->PagingL1HitIrps);
                                                        InterlockedAdd64((volatile LONG64 *)&tel->PagingL1HitBytes, (LONG64)bytesCopied);
                                                    }
                                                }
                                            }
                                        }
                                        InterlockedAdd64(&gSharedMemHeader->CachedHits, numChunks);
                                        Data->IoStatus.Status = STATUS_SUCCESS;
                                        Data->IoStatus.Information = length;

                                        if (cachedSc != NULL) FltReleaseContext(cachedSc);
                                        FltReleaseContext(ctx);
                                        ReleaseSharedMemReference();
                                        return FLT_PREOP_COMPLETE;
                                    }
                                }
                            }
                        }
                    }
                }
                NovacacheNoteExternalDiskIo();
                if (isPagingIo && gTelemetryTail != NULL && (!allowMissCallback || isNestedOuterRead)) {
                    InterlockedIncrement64((volatile LONG64 *)&gTelemetryTail->PagingBypassIrps);
                }
                ReleaseSharedMemReference();
            }

            InterlockedIncrement64(&ctx->ReadOps);
            FltReleaseContext(ctx);

            if (isPagingIo) {
                if (allowMissCallback && !isNestedOuterRead &&
                    gPagingWarmThreadStarted && gPagingWarmLookasideInitialized && gReadCtxLookasideInitialized &&
                    missOrigNumChunks <= NOVACACHE_MAX_TRACKED_CHUNKS && cachedSc != NULL) {
                    PNOVACACHE_READ_CTX rctx = (PNOVACACHE_READ_CTX)ExAllocateFromNPagedLookasideList(&gReadCtxLookaside);
                    if (rctx != NULL) {
                        rctx->PreOpTick = (ULONG64)preOpTick.QuadPart;
                        rctx->FileId = missFileId;
                        rctx->StartChunk = startChunk;
                        rctx->StreamCtx = cachedSc;
                        cachedSc = NULL; // ownership transferred to PostRead
                        rctx->CachedEof = missCachedEof;
                        rctx->VolumeId = volId;
                        rctx->NumChunks = missOrigNumChunks;
                        rctx->BlockSize = blockSizeHdr;
                        rctx->StreamEpochBefore = missStreamEpoch;
                        rctx->IoClass = missIoClass;
                        rctx->EofValid = missEofValid;
                        rctx->IsPagingIo = TRUE;
                        rctx->IsNestedOuterRead = FALSE;
                        RtlCopyMemory(rctx->ChunkEpochs, chunkEpochs, missOrigNumChunks * sizeof(ULONG32));
                        *CompletionContext = rctx;
                        return FLT_PREOP_SUCCESS_WITH_CALLBACK;
                    }
                }
                if (cachedSc != NULL) FltReleaseContext(cachedSc);
                return FLT_PREOP_SUCCESS_NO_CALLBACK;
            }

            if (cachedSc != NULL) FltReleaseContext(cachedSc);

            if (allowMissCallback && gReadCtxLookasideInitialized && missOrigNumChunks <= NOVACACHE_MAX_TRACKED_CHUNKS) {
                PNOVACACHE_READ_CTX rctx = (PNOVACACHE_READ_CTX)ExAllocateFromNPagedLookasideList(&gReadCtxLookaside);
                if (rctx != NULL) {
                    rctx->PreOpTick = (ULONG64)preOpTick.QuadPart;
                    rctx->FileId = missFileId;
                    rctx->StartChunk = startChunk;
                    rctx->StreamCtx = NULL;
                    rctx->CachedEof = 0;
                    rctx->VolumeId = volId;
                    rctx->NumChunks = missOrigNumChunks;
                    rctx->BlockSize = blockSizeHdr;
                    rctx->StreamEpochBefore = missStreamEpoch;
                    rctx->IoClass = missIoClass;
                    rctx->EofValid = FALSE;
                    rctx->IsPagingIo = FALSE;
                    rctx->IsNestedOuterRead = FALSE;
                    RtlCopyMemory(rctx->ChunkEpochs, chunkEpochs, missOrigNumChunks * sizeof(ULONG32));
                    *CompletionContext = rctx;
                    return FLT_PREOP_SUCCESS_WITH_CALLBACK;
                }
            }

            return FLT_PREOP_SUCCESS_NO_CALLBACK;
        }

        if (cachedSc != NULL) FltReleaseContext(cachedSc);
        InterlockedIncrement64(&ctx->ReadOps);
        FltReleaseContext(ctx);
        return FLT_PREOP_SUCCESS_NO_CALLBACK;
    }

    FltReleaseContext(ctx);
    return FLT_PREOP_SUCCESS_NO_CALLBACK;
}

FLT_POSTOP_CALLBACK_STATUS
NovacachePostOperationReadWrite(
    _Inout_ PFLT_CALLBACK_DATA Data,
    _In_ PCFLT_RELATED_OBJECTS FltObjects,
    _In_ PVOID CompletionContext,
    _In_ FLT_POST_OPERATION_FLAGS Flags
    )
{
    PNOVACACHE_READ_CTX readCtx = (PNOVACACHE_READ_CTX)CompletionContext;

    if (readCtx == NULL) {
        return FLT_POSTOP_FINISHED_PROCESSING;
    }

    // Non-blocking DISPATCH_LEVEL-safe PostRead warm-up for non-modified IRP_PAGING_IO reads.
    // Never calls FltDoCompletionProcessingWhenSafe and never touches gSharedMemView/gRingBufferLock.
    if (readCtx->IsPagingIo) {
        if (!(Flags & FLTFL_POST_OPERATION_DRAINING) &&
            NT_SUCCESS(Data->IoStatus.Status) &&
            Data->IoStatus.Information > 0 &&
            gPagingWarmThreadStarted &&
            gPagingWarmLookasideInitialized &&
            readCtx->StreamCtx != NULL &&
            readCtx->EofValid &&
            readCtx->BlockSize > 0 &&
            ReadAcquire(&readCtx->StreamCtx->StreamModified) == 0 &&
            ReadAcquire(&readCtx->StreamCtx->WholeFileActiveWrites) == 0 &&
            !readCtx->StreamCtx->DeleteOnClose &&
            (ULONG32)ReadAcquire(&readCtx->StreamCtx->StreamEpoch) == readCtx->StreamEpochBefore &&
            Data->Iopb->Parameters.Read.ByteOffset.QuadPart >= 0) {
            PMDL mdl = Data->Iopb->Parameters.Read.MdlAddress;
            ULONG64 offset = (ULONG64)Data->Iopb->Parameters.Read.ByteOffset.QuadPart;
            if (mdl != NULL && mdl->Next == NULL && offset < (ULONG64)readCtx->CachedEof) {
                ULONG mdlBytes = MmGetMdlByteCount(mdl);
                ULONG64 infoBytes = Data->IoStatus.Information;
                ULONG64 maxLen = (infoBytes < mdlBytes) ? infoBytes : (ULONG64)mdlBytes;
                ULONG64 eofRem = (ULONG64)readCtx->CachedEof - offset;
                if (maxLen > eofRem) {
                    maxLen = eofRem;
                }
                ULONG length = (ULONG)maxLen;
                if (length > 0) {
                    PVOID buffer = MmGetSystemAddressForMdlSafe(mdl, NormalPagePriority | MdlMappingNoExecute);
                    if (buffer != NULL) {
                        LARGE_INTEGER postOpTick = KeQueryPerformanceCounter(NULL);
                        ULONG32 blockSize = readCtx->BlockSize;
                        ULONG64 startChunk = NovacacheBlockIdx(offset, blockSize);
                        ULONG64 endChunk = NovacacheBlockIdx(offset + length - 1, blockSize);
                        ULONG numChunks = (ULONG)(endChunk - startChunk + 1);

                        if (ReadAcquire(&gPagingWarmQueuedChunks) + (LONG)numChunks <= NOVACACHE_PAGING_WARM_MAX_CHUNKS) {
                            LIST_ENTRY batchList;
                            InitializeListHead(&batchList);
                            LONG batchCount = 0;

                            for (ULONG i = 0; i < numChunks; i++) {
                                ULONG64 chunkIdx = startChunk + i;
                                if (chunkIdx < readCtx->StartChunk || (chunkIdx - readCtx->StartChunk) >= readCtx->NumChunks) {
                                    continue;
                                }
                                ULONG32 epIdx = (ULONG32)(chunkIdx - readCtx->StartChunk);
                                ULONG32 wb = NovacacheHashBucket(readCtx->VolumeId, readCtx->FileId, chunkIdx, NOVACACHE_WRITE_BUCKETS);
                                if (ReadAcquire(&gInflightWriteCount[wb]) != 0 ||
                                    (ULONG32)ReadAcquire(&gBlockWriteEpoch[wb]) != readCtx->ChunkEpochs[epIdx]) {
                                    continue;
                                }

                                ULONG64 chunkOffset = chunkIdx * blockSize;
                                ULONG64 chunkStartInRead = (chunkOffset > offset) ? (chunkOffset - offset) : 0;
                                ULONG64 chunkDataOffset = (offset > chunkOffset) ? (offset - chunkOffset) : 0;
                                ULONG64 copyLen = blockSize - chunkDataOffset;
                                if (chunkStartInRead + copyLen > length) {
                                    copyLen = length - chunkStartInRead;
                                }
                                if (copyLen == 0 || copyLen > blockSize) {
                                    continue;
                                }

                                if (InterlockedIncrement(&gPagingWarmQueuedChunks) > NOVACACHE_PAGING_WARM_MAX_CHUNKS) {
                                    InterlockedDecrement(&gPagingWarmQueuedChunks);
                                    break;
                                }

                                PNOVACACHE_PAGING_WARM_CHUNK item = (PNOVACACHE_PAGING_WARM_CHUNK)ExAllocateFromNPagedLookasideList(&gPagingWarmLookaside);
                                if (item == NULL) {
                                    InterlockedDecrement(&gPagingWarmQueuedChunks);
                                    break;
                                }

                                BOOLEAN fromLookaside = (blockSize == 65536 && gL2LookasideInitialized);
                                PVOID dataBuf = fromLookaside
                                    ? ExAllocateFromNPagedLookasideList(&gL2ReadLookaside)
                                    : ExAllocatePool2(POOL_FLAG_NON_PAGED, (SIZE_T)copyLen, NOVACACHE_TAG);
                                if (dataBuf == NULL) {
                                    ExFreeToNPagedLookasideList(&gPagingWarmLookaside, item);
                                    InterlockedDecrement(&gPagingWarmQueuedChunks);
                                    break;
                                }

                                BOOLEAN copied = FALSE;
                                __try {
                                    RtlCopyMemory(dataBuf, (PUCHAR)buffer + chunkStartInRead, (SIZE_T)copyLen);
                                    copied = TRUE;
                                } __except (EXCEPTION_EXECUTE_HANDLER) {
                                    copied = FALSE;
                                }
                                if (!copied) {
                                    if (fromLookaside) ExFreeToNPagedLookasideList(&gL2ReadLookaside, dataBuf);
                                    else ExFreePoolWithTag(dataBuf, NOVACACHE_TAG);
                                    ExFreeToNPagedLookasideList(&gPagingWarmLookaside, item);
                                    InterlockedDecrement(&gPagingWarmQueuedChunks);
                                    continue;
                                }

                                FltReferenceContext(readCtx->StreamCtx);
                                item->StreamCtx = readCtx->StreamCtx;
                                item->DataBuf = dataBuf;
                                item->PreOpTick = readCtx->PreOpTick;
                                item->PostOpTick = (ULONG64)postOpTick.QuadPart;
                                item->FileId = readCtx->FileId;
                                item->ExactOffset = offset + chunkStartInRead;
                                item->VolumeId = readCtx->VolumeId;
                                item->CopyLen = (ULONG32)copyLen;
                                item->TotalIrpLen = length;
                                item->WriteBucket = wb;
                                item->ExpectedBlockEpoch = readCtx->ChunkEpochs[epIdx];
                                item->StreamEpochBefore = readCtx->StreamEpochBefore;
                                item->IoClass = readCtx->IoClass;
                                item->FromLookaside = fromLookaside;
                                item->RecordMissTelemetry = (batchCount == 0);
                                InsertTailList(&batchList, &item->ListEntry);
                                batchCount++;
                            }

                            if (batchCount > 0) {
                                KIRQL oldIrql;
                                KeAcquireSpinLock(&gPagingWarmQueueLock, &oldIrql);
                                while (!IsListEmpty(&batchList)) {
                                    PLIST_ENTRY e = RemoveHeadList(&batchList);
                                    InsertTailList(&gPagingWarmQueue, e);
                                }
                                KeReleaseSpinLock(&gPagingWarmQueueLock, oldIrql);
                                KeReleaseSemaphore(&gPagingWarmSem, IO_NO_INCREMENT, batchCount, FALSE);
                            }
                        }
                    }
                }
            }
        }
        NovacacheFreeReadCtx(readCtx);
        return FLT_POSTOP_FINISHED_PROCESSING;
    }

    if (Flags & FLTFL_POST_OPERATION_DRAINING) {
        NovacacheFreeReadCtx(readCtx);
        return FLT_POSTOP_FINISHED_PROCESSING;
    }

    if (!NT_SUCCESS(Data->IoStatus.Status) || Data->IoStatus.Information == 0) {
        NovacacheFreeReadCtx(readCtx);
        return FLT_POSTOP_FINISHED_PROCESSING;
    }

    if (!NovacacheIsCacheableFileObject(FltObjects)) {
        NovacacheFreeReadCtx(readCtx);
        return FLT_POSTOP_FINISHED_PROCESSING;
    }

    if (!FLT_IS_IRP_OPERATION(Data)) {
        return NovacacheSafePostOperationReadWrite(Data, FltObjects, CompletionContext, Flags);
    }

    if (KeGetCurrentIrql() == DISPATCH_LEVEL) {
        FLT_POSTOP_CALLBACK_STATUS retStatus;
        if (FltDoCompletionProcessingWhenSafe(
                Data,
                FltObjects,
                CompletionContext,
                Flags,
                NovacacheSafePostOperationReadWrite,
                &retStatus
            ))
        {
            return retStatus;
        }
        NovacacheFreeReadCtx(readCtx);
        return FLT_POSTOP_FINISHED_PROCESSING;
    }
    return NovacacheSafePostOperationReadWrite(Data, FltObjects, CompletionContext, Flags);
}

FLT_POSTOP_CALLBACK_STATUS
NovacacheSafePostOperationReadWrite(
    _Inout_ PFLT_CALLBACK_DATA Data,
    _In_ PCFLT_RELATED_OBJECTS FltObjects,
    _In_ PVOID CompletionContext,
    _In_ FLT_POST_OPERATION_FLAGS Flags
    )
{
    UNREFERENCED_PARAMETER(FltObjects);
    UNREFERENCED_PARAMETER(Flags);

    PNOVACACHE_READ_CTX readCtx = (PNOVACACHE_READ_CTX)CompletionContext;
    if (readCtx == NULL) {
        return FLT_POSTOP_FINISHED_PROCESSING;
    }

    if (!NT_SUCCESS(Data->IoStatus.Status) || Data->IoStatus.Information == 0) {
        NovacacheFreeReadCtx(readCtx);
        return FLT_POSTOP_FINISHED_PROCESSING;
    }

    PVOID fileObject = NULL;
    ULONG64 fileId = 0;
    if (Data->Iopb->TargetFileObject == NULL) {
        NovacacheFreeReadCtx(readCtx);
        return FLT_POSTOP_FINISHED_PROCESSING;
    }
    UCHAR ioClass = IO_CLASS_NORMAL;
    ULONG32 streamEpoch = 0;
    if (!NT_SUCCESS(NovacacheGetFileIdAndClass(Data->Iopb->TargetInstance, Data->Iopb->TargetFileObject, TRUE, &fileId, &ioClass, &streamEpoch))) {
        NovacacheFreeReadCtx(readCtx);
        return FLT_POSTOP_FINISHED_PROCESSING;
    }
    fileObject = (PVOID)fileId;

    if (fileId != readCtx->FileId || streamEpoch != readCtx->StreamEpochBefore) {
        NovacacheFreeReadCtx(readCtx);
        return FLT_POSTOP_FINISHED_PROCESSING;
    }

    PNOVACACHE_INSTANCE_CONTEXT ctx = NULL;
    NTSTATUS ctxStatus = FltGetInstanceContext(Data->Iopb->TargetInstance, (PFLT_CONTEXT *)&ctx);
    ULONG32 volId = 0;
    if (NT_SUCCESS(ctxStatus) && ctx != NULL) {
        volId = ctx->VolumeId;
        FltReleaseContext(ctx);
    }

    if (!IsVolumeEnabled(volId)) {
        NovacacheFreeReadCtx(readCtx);
        return FLT_POSTOP_FINISHED_PROCESSING;
    }

    PNOVACACHE_STREAM_CONTEXT streamCtx = NULL;
    if (!NT_SUCCESS(FltGetStreamContext(Data->Iopb->TargetInstance, Data->Iopb->TargetFileObject, (PFLT_CONTEXT *)&streamCtx))) {
        streamCtx = NULL;
    }

    if (AcquireSharedMemReference()) {
        PVOID buffer = NULL;
        ULONG length = (ULONG)Data->IoStatus.Information;

        if (Data->Iopb->Parameters.Read.MdlAddress != NULL) {
            buffer = MmGetSystemAddressForMdlSafe(Data->Iopb->Parameters.Read.MdlAddress, NormalPagePriority | MdlMappingNoExecute);
        } else if (Data->Iopb->Parameters.Read.ReadBuffer != NULL) {
            PVOID rawBuffer = Data->Iopb->Parameters.Read.ReadBuffer;
            if (!FLT_IS_IRP_OPERATION(Data)) {
                // FastIo: always in original thread context, safe to use user buffer
                buffer = rawBuffer;
            } else {
                // IRP without MDL: only safe if it's a kernel buffer.
                if ((ULONG_PTR)rawBuffer >= MmUserProbeAddress) {
                    buffer = rawBuffer;
                }
            }
        }

        if (buffer != NULL) {
            if (Data->Iopb->Parameters.Read.ByteOffset.QuadPart < 0) {
                ReleaseSharedMemReference();
                if (streamCtx != NULL) FltReleaseContext(streamCtx);
                NovacacheFreeReadCtx(readCtx);
                return FLT_POSTOP_FINISHED_PROCESSING;
            }

            ULONG64 offset = Data->Iopb->Parameters.Read.ByteOffset.QuadPart;

            if (length > 0) {
                LARGE_INTEGER perfFreq;
                LARGE_INTEGER postOpTick = KeQueryPerformanceCounter(&perfFreq);

                {
                    PSHARED_MEM_TELEMETRY_TAIL tel = gTelemetryTail;
                    if (tel != NULL && readCtx->PreOpTick > 0 && postOpTick.QuadPart > (LONGLONG)readCtx->PreOpTick) {
                        ULONG64 elapsed = (ULONG64)(postOpTick.QuadPart - (LONGLONG)readCtx->PreOpTick);
                        ULONG64 clamped = (gPerfMaxIrpTicks > 0 && elapsed > gPerfMaxIrpTicks) ? gPerfMaxIrpTicks : elapsed;
                        InterlockedIncrement64((volatile LONG64 *)&tel->MissIrps);
                        InterlockedAdd64((volatile LONG64 *)&tel->MissBytes, (LONG64)length);
                        InterlockedAdd64((volatile LONG64 *)&tel->MissTicks, (LONG64)clamped);
                        BOOLEAN isPhys = FALSE;
                        if (gPerfMinPhysTicks > 0 && clamped >= gPerfMinPhysTicks) {
                            if (gPerfFreq == 0 || gPerfFreq > 4000000000ULL || clamped >= (gPerfFreq / 100ULL)) {
                                isPhys = TRUE;
                            } else if ((clamped * 2500000000ULL) >= ((ULONG64)length * gPerfFreq)) {
                                isPhys = TRUE;
                            }
                        }
                        if (isPhys) {
                            InterlockedIncrement64((volatile LONG64 *)&tel->PhysMissIrps);
                            InterlockedAdd64((volatile LONG64 *)&tel->PhysMissBytes, (LONG64)length);
                            InterlockedAdd64((volatile LONG64 *)&tel->PhysMissTicks, (LONG64)clamped);
                            if (length >= 131072u) {
                                InterlockedAdd64((volatile LONG64 *)&tel->LargePhysMissBytes, (LONG64)length);
                                InterlockedAdd64((volatile LONG64 *)&tel->LargePhysMissTicks, (LONG64)clamped);
                            }
                        }
                    }
                }

                ULONG64 startChunk = offset / CACHE_BLOCK_SIZE;
                ULONG64 endChunk = (offset + length - 1) / CACHE_BLOCK_SIZE;
                ULONG numChunks = (ULONG)(endChunk - startChunk + 1);

                /* Reserve slots strictly for critical write/invalidation events. */
                {
                    ULONG64 ringUsed = gSharedMemHeader->Head - gSharedMemHeader->Tail;
                    ULONG32 ringCap = gSharedMemHeader->RingCapacity;
                    ULONG32 reservedCrit = (ringCap >= 256) ? (ringCap / 4) : 64;
                    if (reservedCrit > 512) reservedCrit = 512;
                    if (ringCap <= reservedCrit + 64 || ringUsed + numChunks + reservedCrit >= (ULONG64)ringCap) {
                        ReleaseSharedMemReference();
                        if (streamCtx != NULL) FltReleaseContext(streamCtx);
                        NovacacheFreeReadCtx(readCtx);
                        return FLT_POSTOP_FINISHED_PROCESSING;
                    }
                }

                BOOLEAN wroteAny = FALSE;
                for (ULONG i = 0; i < numChunks; i++) {
                    ULONG64 chunkIdx = startChunk + i;
                    ULONG64 chunkOffset = chunkIdx * CACHE_BLOCK_SIZE;
                    if (chunkIdx < readCtx->StartChunk || (chunkIdx - readCtx->StartChunk) >= readCtx->NumChunks) {
                        continue;
                    }
                    ULONG32 epIdx = (ULONG32)(chunkIdx - readCtx->StartChunk);
                    ULONG32 wb = NovacacheHashBucket(volId, fileId, chunkIdx, NOVACACHE_WRITE_BUCKETS);
                    
                    ULONG64 chunkStartInRead = 0;
                    if (chunkOffset > offset) {
                        chunkStartInRead = chunkOffset - offset;
                    }
                    
                    ULONG64 chunkDataOffset = 0;
                    if (offset > chunkOffset) {
                        chunkDataOffset = offset - chunkOffset;
                    }
                    
                    ULONG64 copyLen = CACHE_BLOCK_SIZE - chunkDataOffset;
                    if (chunkStartInRead + copyLen > length) {
                        copyLen = length - chunkStartInRead;
                    }

                    if (copyLen > 0) {
                        BOOLEAN isCached = FALSE;
                        PSHARED_MEM_HEADER hdr = gSharedMemHeader;
                        PCACHE_DIRECTORY_ENTRY dir = gCacheDirectory;
                        if (hdr && dir) {
                            ULONG32 capacity = hdr->Capacity;
                            if (capacity > 0) {
                                ULONG32 numBuckets = capacity / 4;
                                if (numBuckets > 0) {
                                    ULONG32 bucket = NovacacheHashBucket(volId, fileId, chunkIdx, numBuckets);
                                    ULONG32 l1Base = bucket * 4;
                                    ULONG64 exactStart = offset + chunkStartInRead;
                                    ULONG32 exactLen = (ULONG32)copyLen;
                                    for (ULONG w = 0; w < 4; w++) {
                                        ULONG32 s = l1Base + w;
                                        if (s < capacity && CACHE_DIR_IS_VALID(dir[s].Valid) && dir[s].VolumeId == volId && dir[s].FileObject == fileObject &&
                                            dir[s].Offset <= exactStart && (dir[s].Offset + dir[s].Length) >= (exactStart + exactLen)) {
                                            isCached = TRUE;
                                            break;
                                        }
                                    }
                                }
                            }
                        }

                        if (!isCached) {
                            ULONG32 ringFlags = ((ULONG32)ioClass << SHARED_MEM_IO_CLASS_SHIFT) & SHARED_MEM_IO_CLASS_MASK;
                            __try {
                                if (NovacacheWriteToSharedRingEx(
                                        volId,
                                        offset + chunkStartInRead,
                                        (ULONG32)copyLen,
                                        ringFlags,
                                        readCtx->PreOpTick,
                                        postOpTick.QuadPart,
                                        fileObject,
                                        streamEpoch,
                                        (PUCHAR)buffer + chunkStartInRead,
                                        TRUE,
                                        wb,
                                        readCtx->ChunkEpochs[epIdx],
                                        streamCtx,
                                        FALSE,
                                        NULL)) {
                                    InterlockedIncrement64(&gSharedMemHeader->CachedReadsTotal);
                                    wroteAny = TRUE;
                                }
                            } __except (EXCEPTION_EXECUTE_HANDLER) {
                                KdPrint(("Novacache: Exception in PostOp ring write: 0x%08x\n", GetExceptionCode()));
                            }
                        }
                    }
                }
                if (wroteAny && gSharedMemEvent != NULL) {
                    KeSetEvent(gSharedMemEvent, 0, FALSE);
                }
            }
        }
        ReleaseSharedMemReference();
    }

    if (streamCtx != NULL) {
        FltReleaseContext(streamCtx);
    }
    NovacacheFreeReadCtx(readCtx);
    return FLT_POSTOP_FINISHED_PROCESSING;
}

/*-------------------------------------------------
   Server port callbacks (user-mode communication)
-------------------------------------------------*/
NTSTATUS
NovacachePortConnect(
    _In_ PFLT_PORT ClientPort,
    _In_ PVOID ServerPortCookie,
    _In_ PVOID ConnectionContext,
    _In_ ULONG SizeOfContext,
    _Out_ PVOID *ConnectionCookie
    )
{
    NTSTATUS status = STATUS_UNSUCCESSFUL;

    UNREFERENCED_PARAMETER(ServerPortCookie);

    if (ConnectionContext == NULL || SizeOfContext != sizeof(NOVACACHE_CONNECTION_CONTEXT)) {
        *ConnectionCookie = NULL;
        FltCloseClientPort(gFilterHandle, &ClientPort);
        return STATUS_INVALID_PARAMETER;
    }

    ExAcquireFastMutex(&gConnectionLock);

    PNOVACACHE_CONNECTION_CONTEXT ctx = (PNOVACACHE_CONNECTION_CONTEXT)ConnectionContext;
    SIZE_T viewSize = 0;

    status = ObReferenceObjectByHandle((HANDLE)ctx->SectionHandle,
                                       SECTION_MAP_READ | SECTION_MAP_WRITE,
                                       *MmSectionObjectType,
                                       UserMode,
                                       &gSharedMemSectionObject,
                                       NULL);
    KdPrint(("Novacache: ObReferenceObjectByHandle Section status=0x%08x\n", status));

    if (!NT_SUCCESS(status)) {
        ExReleaseFastMutex(&gConnectionLock);
        *ConnectionCookie = NULL;
        FltCloseClientPort(gFilterHandle, &ClientPort);
        return status;
    }

    PVOID mappedView = NULL;
    status = MmMapViewInSystemSpace(gSharedMemSectionObject,
                                    &mappedView,
                                    &viewSize);
    gSharedMemView = mappedView;
    KdPrint(("Novacache: MmMapViewInSystemSpace status=0x%08x, view=%p, size=%llu\n", status, gSharedMemView, (unsigned long long)viewSize));

    if (!NT_SUCCESS(status)) {
        ObDereferenceObject(gSharedMemSectionObject);
        gSharedMemSectionObject = NULL;
        ExReleaseFastMutex(&gConnectionLock);
        *ConnectionCookie = NULL;
        FltCloseClientPort(gFilterHandle, &ClientPort);
        return status;
    }

    gSharedMemViewSize = viewSize;
    gSharedMemHeader = (PSHARED_MEM_HEADER)gSharedMemView;

    // Validate Capacity, RingCapacity, L2Capacity and BlockSize from shared memory
    ULONG32 capacity = gSharedMemHeader->Capacity;
    ULONG32 ringCapacity = gSharedMemHeader->RingCapacity;
    ULONG32 blockSize = gSharedMemHeader->BlockSize;
    ULONG32 l2Capacity = gSharedMemHeader->L2Capacity;
    if (capacity == 0 || capacity > 1024 * 1024 ||
        ringCapacity == 0 || ringCapacity > 1024 * 1024 ||
        l2Capacity > 16 * 1024 * 1024 ||
        blockSize == 0 || blockSize > 1024 * 1024)
    {
        KdPrint(("Novacache: Invalid Capacity %lu, RingCapacity %lu, L2Capacity %lu or BlockSize %lu, rejecting connection\n",
                 capacity, ringCapacity, l2Capacity, blockSize));
        MmUnmapViewInSystemSpace(gSharedMemView);
        gSharedMemView = NULL;
        ObDereferenceObject(gSharedMemSectionObject);
        gSharedMemSectionObject = NULL;
        gSharedMemHeader = NULL;
        gTelemetryTail = NULL;
        ExReleaseFastMutex(&gConnectionLock);
        *ConnectionCookie = NULL;
        FltCloseClientPort(gFilterHandle, &ClientPort);
        return STATUS_INVALID_PARAMETER;
    }

    // Validate that computed layout fits within the mapped view without overflow
    SIZE_T headerSize = sizeof(SHARED_MEM_HEADER);
    SIZE_T descArraySize = (SIZE_T)ringCapacity * sizeof(SHARED_MEM_BLOCK_DESC);
    SIZE_T ringDataSize = (SIZE_T)ringCapacity * (SIZE_T)blockSize;
    SIZE_T dirArraySize = (SIZE_T)capacity * sizeof(CACHE_DIRECTORY_ENTRY);
    SIZE_T l2DirArraySize = (SIZE_T)l2Capacity * sizeof(CACHE_DIRECTORY_ENTRY);
    SIZE_T cacheDataSize = (SIZE_T)capacity * (SIZE_T)blockSize;

    SIZE_T requiredSize = headerSize;
    BOOLEAN overflow = FALSE;
    SIZE_T parts[5] = { descArraySize, ringDataSize, dirArraySize, l2DirArraySize, cacheDataSize };
    for (int pi = 0; pi < 5; pi++) {
        if (requiredSize + parts[pi] < requiredSize) {
            overflow = TRUE;
            break;
        }
        requiredSize += parts[pi];
    }

    if (overflow || requiredSize > viewSize) {
        KdPrint(("Novacache: Shared memory too small (overflow=%d): required=%llu, available=%llu\n",
                 overflow, (unsigned long long)requiredSize, (unsigned long long)viewSize));
        MmUnmapViewInSystemSpace(gSharedMemView);
        gSharedMemView = NULL;
        ObDereferenceObject(gSharedMemSectionObject);
        gSharedMemSectionObject = NULL;
        gSharedMemHeader = NULL;
        gTelemetryTail = NULL;
        ExReleaseFastMutex(&gConnectionLock);
        *ConnectionCookie = NULL;
        FltCloseClientPort(gFilterHandle, &ClientPort);
        return STATUS_BUFFER_TOO_SMALL;
    }

    gSharedMemDescriptors = (PSHARED_MEM_BLOCK_DESC)((PUCHAR)gSharedMemView + headerSize);
    gSharedMemData = (PUCHAR)gSharedMemDescriptors + descArraySize;
    gCacheDirectory = (PCACHE_DIRECTORY_ENTRY)(gSharedMemData + ringDataSize);
    gL2CacheDirectory = (PCACHE_DIRECTORY_ENTRY)((PUCHAR)gCacheDirectory + dirArraySize);
    gCacheData = (PUCHAR)gL2CacheDirectory + l2DirArraySize;

    // Use IoCreateSynchronizationEvent to match user-mode auto-reset CreateEventW
    ctx->EventName[63] = L'\0';
    UNICODE_STRING eventName;
    RtlInitUnicodeString(&eventName, ctx->EventName);
    HANDLE eventHandle;
    PKEVENT pEvent = IoCreateSynchronizationEvent(&eventName, &eventHandle);
    if (pEvent) {
        ObReferenceObject(pEvent);
        ZwClose(eventHandle);
        gSharedMemEvent = pEvent;
        status = STATUS_SUCCESS;
    } else {
        gSharedMemEvent = NULL;
        status = STATUS_UNSUCCESSFUL;
    }
    KdPrint(("Novacache: IoCreateSynchronizationEvent status=0x%08x, event=%p\n", status, gSharedMemEvent));
    if (!NT_SUCCESS(status)) {
        // Event is non-fatal; we can still operate without signaling user-mode
    }

    // Store performance counter frequency and reset counters BEFORE enabling accesses
    LARGE_INTEGER freq;
    KeQueryPerformanceCounter(&freq);
    gSharedMemHeader->PerfCounterFreq = freq.QuadPart;
    gPerfFreq = (ULONG64)freq.QuadPart;
    gPerfMinPhysTicks = (gPerfFreq * 150ULL) / 1000000ULL;
    gPerfMaxIrpTicks = gPerfFreq / 4ULL;
    gPerfMaxL1Ticks = gPerfFreq / 40ULL;
    gSharedMemHeader->CachedHits = 0;
    gSharedMemHeader->CachedReadsTotal = 0;
    gSharedMemHeader->CachedWritesTotal = 0;
    gSharedMemHeader->DirtyCount = 0;

    // Initialize optional 64-byte-aligned telemetry tail when the section includes it.
    {
        SIZE_T tailOffset = (requiredSize + 63ULL) & ~(SIZE_T)63ULL;
        if (tailOffset >= requiredSize &&
            tailOffset + sizeof(SHARED_MEM_TELEMETRY_TAIL) >= tailOffset &&
            tailOffset + sizeof(SHARED_MEM_TELEMETRY_TAIL) <= viewSize) {
            PSHARED_MEM_TELEMETRY_TAIL tel = (PSHARED_MEM_TELEMETRY_TAIL)((PUCHAR)gSharedMemView + tailOffset);
            RtlZeroMemory((PVOID)tel, sizeof(SHARED_MEM_TELEMETRY_TAIL));
            tel->Version = NOVACACHE_TELEMETRY_VERSION;
            KeMemoryBarrier();
            InterlockedExchange((volatile LONG *)&tel->Magic, (LONG)NOVACACHE_TELEMETRY_MAGIC);
            gTelemetryTail = tel;
        } else {
            gTelemetryTail = NULL;
        }
    }

    // CRITICAL: Invalidate ALL cache directory entries from previous sessions.
    // Without this, stale Valid=1 entries cause the driver to serve wrong data.
    {
        ULONG32 cap = gSharedMemHeader->Capacity;
        if (cap > 0 && gCacheDirectory != NULL) {
            for (ULONG32 i = 0; i < cap; i++) {
                InterlockedExchange((LONG *)&gCacheDirectory[i].Valid, 0);
                gCacheDirectory[i].SequenceNum = 0;
            }
            // Memory barrier to ensure all invalidations are visible before enabling
            KeMemoryBarrier();
            KdPrint(("Novacache: Invalidated %lu cache directory entries on connect\n", cap));
        }

        ULONG32 l2Cap = gSharedMemHeader->L2Capacity;
        if (l2Cap > 0 && gL2CacheDirectory != NULL) {
            for (ULONG32 i = 0; i < l2Cap; i++) {
                InterlockedExchange((LONG *)&gL2CacheDirectory[i].Valid, 0);
                gL2CacheDirectory[i].SequenceNum = 0;
            }
            // Memory barrier to ensure all invalidations are visible before enabling
            KeMemoryBarrier();
            KdPrint(("Novacache: Invalidated %lu L2 cache directory entries on connect\n", l2Cap));
        }
    }

    // Reset any stale file fences and ring write-bucket fences from previous sessions.
    // NEVER reset gInflightWriteCount or gBlockWriteEpoch across service reconnects.
    NovacacheResetAllFileFences();
    RtlZeroMemory((PVOID)gWriteBucketFenceHead, sizeof(gWriteBucketFenceHead));

    // Open dynamic L2 path on backend 0 if provided (reference-counted, hot-unplug safe)
    if (ctx->L2Path[0] != L'\0') {
        ctx->L2Path[259] = L'\0';
        (VOID)NovacacheAttachL2Backend(0, ctx->L2Path);
    }

    // Record connected service PID so prefetcher reads bypass cache interception
    InterlockedExchangePointer(&gServiceProcessId, PsGetCurrentProcessId());

    // Enable accesses atomically — after all init is complete
    InterlockedExchange(&gSharedMemRefAndState, 0x80000000);

    ExReleaseFastMutex(&gConnectionLock);

    *ConnectionCookie = ClientPort;
    return STATUS_SUCCESS;
}

VOID
NovacachePortDisconnect(
    _In_ PVOID ConnectionCookie
    )
{
    if (ConnectionCookie != NULL) {
        PFLT_PORT clientPort = (PFLT_PORT)ConnectionCookie;
        FltCloseClientPort(gFilterHandle, &clientPort);
    }

    ExAcquireFastMutex(&gConnectionLock);

    // Clear service PID bypass immediately on disconnect
    InterlockedExchangePointer(&gServiceProcessId, NULL);

    // 1. Clear Active flag atomically
    LONG oldVal, newVal;
    do {
        oldVal = gSharedMemRefAndState;
        newVal = oldVal & 0x7FFFFFFF;
    } while (InterlockedCompareExchange(&gSharedMemRefAndState, newVal, oldVal) != oldVal);

    // 2. Wait until reference count drops to 0 (up to 15 seconds)
    LARGE_INTEGER start;
    KeQuerySystemTimePrecise(&start);
    BOOLEAN drained = FALSE;

    for (;;) {
        if ((gSharedMemRefAndState & 0x7FFFFFFF) == 0) {
            drained = TRUE;
            break;
        }
        LARGE_INTEGER now;
        KeQuerySystemTimePrecise(&now);
        if (now.QuadPart - start.QuadPart > 150000000LL) { // 15 seconds (100ns units)
            KdPrint(("Novacache: CRITICAL: Timed out waiting for refs to drain during disconnect (remaining=%ld)\n",
                     gSharedMemRefAndState & 0x7FFFFFFF));
            break;
        }
        LARGE_INTEGER interval;
        interval.QuadPart = -10000; // 1 ms
        KeDelayExecutionThread(KernelMode, FALSE, &interval);
    }

    // 3. Cleanup pointers first (before unmapping) to prevent concurrent dereference of unmapped memory
    gTelemetryTail = NULL;
    gSharedMemHeader = NULL;
    gSharedMemDescriptors = NULL;
    gSharedMemData = NULL;
    gCacheDirectory = NULL;
    gL2CacheDirectory = NULL;
    gCacheData = NULL;

    KeMemoryBarrier();

    if (!drained) {
        // Do NOT unmap view while active references remain — leaking the mapping
        // avoids a guaranteed BSOD (use-after-unmap).
        KdPrint(("Novacache: CRITICAL: Skipping MmUnmapViewInSystemSpace due to stuck references\n"));
        ExReleaseFastMutex(&gConnectionLock);
        return;
    }

    if (gSharedMemEvent) {
        ObDereferenceObject(gSharedMemEvent);
        gSharedMemEvent = NULL;
    }

    // Unmap view BEFORE dereferencing section object
    if (gSharedMemView) {
        MmUnmapViewInSystemSpace(gSharedMemView);
        gSharedMemView = NULL;
    }

    if (gSharedMemSectionObject) {
        ObDereferenceObject(gSharedMemSectionObject);
        gSharedMemSectionObject = NULL;
    }

    NovacacheDetachL2Backend(0xFFFFFFFF, FALSE);
    NovacacheResetAllFileFences();

    ExReleaseFastMutex(&gConnectionLock);
}

NTSTATUS
NovacachePortMessage(
    _In_ PVOID ConnectionCookie,
    _In_reads_bytes_(InputBufferLength) PVOID InputBuffer,
    _In_ ULONG InputBufferLength,
    _Out_writes_bytes_to_(OutputBufferLength,*ReturnOutputBufferLength) PVOID OutputBuffer,
    _In_ ULONG OutputBufferLength,
    _Out_ PULONG ReturnOutputBufferLength
    )
{
    UNREFERENCED_PARAMETER(ConnectionCookie);

    if (OutputBufferLength > 0 && OutputBuffer == NULL) {
        return STATUS_INVALID_PARAMETER;
    }

    // Command request from user-mode
    typedef struct {
        ULONG32 Command;
        ULONG32 CacheSizeMB;
        ULONG32 BlockSizeKB;
        WCHAR VolumeGuid[128];
    } NOVACACHE_COMMAND_REQUEST, *PNOVACACHE_COMMAND_REQUEST;

    if (InputBuffer != NULL && InputBufferLength >= sizeof(NOVACACHE_COMMAND_REQUEST)) {
        PNOVACACHE_COMMAND_REQUEST cmd = (PNOVACACHE_COMMAND_REQUEST)InputBuffer;

        KdPrint(("Novacache: PortMessage command=%lu cacheSize=%luKB block=%luKB\n",
                 cmd->Command, cmd->CacheSizeMB, cmd->BlockSizeKB));

        switch (cmd->Command) {
            case 1: // StartCaching
                {
                    ULONG32 bitmap = 0;
                    if (AcquireSharedMemReference()) {
                        if (gSharedMemHeader) {
                            bitmap = gSharedMemHeader->VolumeBitmap;
                        }
                        ReleaseSharedMemReference();
                    }
                    KdPrint(("Novacache: StartCaching received. Bitmap=0x%08x\n", bitmap));
                }
                break;
            case 2: // StopCaching
                KdPrint(("Novacache: StopCaching received\n"));
                break;
            case 3: // GetStats
                break;
            case 4: // DetachL2 (CacheSizeMB = backendId 0..7, or 0xFFFFFFFF for all)
                KdPrint(("Novacache: DetachL2 received backendId=%lu\n", cmd->CacheSizeMB));
                NovacacheDetachL2Backend(cmd->CacheSizeMB, FALSE);
                break;
            case 5: // AttachL2 (CacheSizeMB = backendId 0..7, VolumeGuid = NT path)
                {
                    if (cmd->CacheSizeMB >= NOVACACHE_MAX_L2_BACKENDS) {
                        if (ReturnOutputBufferLength != NULL) *ReturnOutputBufferLength = 0;
                        return STATUS_INVALID_PARAMETER;
                    }
                    WCHAR pathBuf[129];
                    RtlCopyMemory(pathBuf, cmd->VolumeGuid, sizeof(WCHAR) * 128);
                    pathBuf[128] = L'\0';
                    NTSTATUS attachSt = NovacacheAttachL2Backend(cmd->CacheSizeMB, pathBuf);
                    if (!NT_SUCCESS(attachSt)) {
                        if (ReturnOutputBufferLength != NULL) *ReturnOutputBufferLength = 0;
                        return attachSt;
                    }
                }
                break;
            case 6: // GetL2Status (online if ANY backend 0..7 is active and not tripped)
                {
                    BOOLEAN anyOnline = FALSE;
                    for (ULONG32 bi = 0; bi < NOVACACHE_MAX_L2_BACKENDS; bi++) {
                        LONG stRef = ReadAcquire(&gL2Backends[bi].RefAndState);
                        LONG tripped = ReadAcquire(&gL2Backends[bi].DetachedByDriver);
                        if ((stRef & 0x80000000) != 0 && tripped == 0) {
                            anyOnline = TRUE;
                            break;
                        }
                    }
                    if (!anyOnline) {
                        if (ReturnOutputBufferLength != NULL) *ReturnOutputBufferLength = 0;
                        return STATUS_DEVICE_NOT_CONNECTED;
                    }
                }
                break;
            case 7: // GetL2StatusMask -> ReadOperations = onlineMask, WriteOperations = trippedMask
                {
                    if (OutputBufferLength < sizeof(NOVACACHE_STATS)) {
                        return STATUS_BUFFER_TOO_SMALL;
                    }
                    ULONG64 onlineMask = 0;
                    ULONG64 trippedMask = 0;
                    for (ULONG32 bi = 0; bi < NOVACACHE_MAX_L2_BACKENDS; bi++) {
                        LONG stRef = ReadAcquire(&gL2Backends[bi].RefAndState);
                        LONG tripped = ReadAcquire(&gL2Backends[bi].DetachedByDriver);
                        if ((stRef & 0x80000000) != 0 && tripped == 0) {
                            onlineMask |= (1ULL << bi);
                        }
                        if (tripped != 0) {
                            trippedMask |= (1ULL << bi);
                        }
                    }
                    ((PNOVACACHE_STATS)OutputBuffer)->ReadOperations = onlineMask;
                    ((PNOVACACHE_STATS)OutputBuffer)->WriteOperations = trippedMask;
                    *ReturnOutputBufferLength = sizeof(NOVACACHE_STATS);
                    return STATUS_SUCCESS;
                }
            case 8: // ClearFileFence (CacheSizeMB = volId, VolumeGuid[0..8] = fileId u64)
                {
                    ULONG32 volId = cmd->CacheSizeMB;
                    ULONG64 fileId = 0;
                    RtlCopyMemory(&fileId, cmd->VolumeGuid, sizeof(ULONG64));
                    NovacacheClearFileFence(volId, fileId);
                    if (OutputBufferLength >= sizeof(NOVACACHE_STATS)) {
                        RtlZeroMemory(OutputBuffer, sizeof(NOVACACHE_STATS));
                        if (ReturnOutputBufferLength != NULL) *ReturnOutputBufferLength = sizeof(NOVACACHE_STATS);
                    } else if (ReturnOutputBufferLength != NULL) {
                        *ReturnOutputBufferLength = 0;
                    }
                    return STATUS_SUCCESS;
                }
            case 9: // SetL2BackendHints (CacheSizeMB = backendId, BlockSizeKB = flags | (maxBatch<<8) | (maxInflight<<16))
                {
                    ULONG32 bi = cmd->CacheSizeMB;
                    if (bi >= NOVACACHE_MAX_L2_BACKENDS) {
                        if (ReturnOutputBufferLength != NULL) *ReturnOutputBufferLength = 0;
                        return STATUS_INVALID_PARAMETER;
                    }
                    ULONG32 packed = cmd->BlockSizeKB;
                    ULONG32 maxBatch = (packed >> 8) & 0xFF;
                    ULONG32 maxInflight = (packed >> 16) & 0xFF;
                    if (maxBatch == 0) maxBatch = 64;
                    if (maxInflight == 0) maxInflight = 16;
                    gL2Backends[bi].MaxBatchChunks = maxBatch;
                    gL2Backends[bi].MaxInflight = maxInflight;
                    InterlockedExchange64(&gL2Backends[bi].BypassUntilTick, 0);
                    InterlockedExchange(&gL2Backends[bi].ConsecutiveSpikes, 0);
                    if (OutputBufferLength >= sizeof(NOVACACHE_STATS)) {
                        RtlZeroMemory(OutputBuffer, sizeof(NOVACACHE_STATS));
                        if (ReturnOutputBufferLength != NULL) *ReturnOutputBufferLength = sizeof(NOVACACHE_STATS);
                    } else if (ReturnOutputBufferLength != NULL) {
                        *ReturnOutputBufferLength = 0;
                    }
                    return STATUS_SUCCESS;
                }
            default:
                KdPrint(("Novacache: Unknown command %lu\n", cmd->Command));
                break;
        }
    }

    if (OutputBufferLength < sizeof(NOVACACHE_STATS))
        return STATUS_BUFFER_TOO_SMALL;

    RtlZeroMemory(OutputBuffer, sizeof(NOVACACHE_STATS));

    {
        PFLT_INSTANCE *instances = NULL;
        ULONG count = 0;
        
        NTSTATUS st = FltEnumerateInstances(NULL, gFilterHandle, NULL, 0, &count);
        if (st == STATUS_BUFFER_TOO_SMALL && count > 0) {
            instances = ExAllocatePool2(POOL_FLAG_PAGED,
                                        count * sizeof(PFLT_INSTANCE),
                                        NOVACACHE_TAG);
            if (instances) {
                st = FltEnumerateInstances(NULL, gFilterHandle, instances, count, &count);
                if (NT_SUCCESS(st)) {
                    for (ULONG i = 0; i < count; ++i) {
                        PNOVACACHE_INSTANCE_CONTEXT ic = NULL;
                        if (NT_SUCCESS(FltGetInstanceContext(instances[i],
                                                             (PFLT_CONTEXT *)&ic)) && ic) {
                            ((PNOVACACHE_STATS)OutputBuffer)->ReadOperations  += ic->ReadOps;
                            ((PNOVACACHE_STATS)OutputBuffer)->WriteOperations += ic->WriteOps;
                            FltReleaseContext(ic);
                        }
                        FltObjectDereference(instances[i]);
                    }
                }
                ExFreePoolWithTag(instances, NOVACACHE_TAG);
            }
        }
    }

    *ReturnOutputBufferLength = sizeof(NOVACACHE_STATS);
    return STATUS_SUCCESS;
}

/*-------------------------------------------------
   Pre-operation callback for IRP_MJ_WRITE
   Lets write proceed to disk in all modes.
   PostOp handles write-allocate + ring push with
   appropriate flag (WRITE_BACK or WRITE_THROUGH).
-------------------------------------------------*/
FLT_PREOP_CALLBACK_STATUS
NovacachePreOperationWrite(
    _Inout_ PFLT_CALLBACK_DATA Data,
    _In_    PCFLT_RELATED_OBJECTS FltObjects,
    _Out_   PVOID *CompletionContext
    )
{
    PNOVACACHE_INSTANCE_CONTEXT ctx = NULL;
    NTSTATUS status;

    *CompletionContext = NULL;

    status = FltGetInstanceContext(FltObjects->Instance,
                                   (PFLT_CONTEXT *)&ctx);
    if (!NT_SUCCESS(status) || ctx == NULL) {
        return FLT_PREOP_SUCCESS_NO_CALLBACK;
    }

    ULONG32 volId = ctx->VolumeId;
    BOOLEAN isPagingIo = FlagOn(Data->Iopb->IrpFlags, IRP_PAGING_IO);
    LONGLONG writeOffsetSigned = Data->Iopb->Parameters.Write.ByteOffset.QuadPart;
    ULONG length = Data->Iopb->Parameters.Write.Length;
    PVOID svcPid = ReadPointerAcquire(&gServiceProcessId);
    BOOLEAN isSvc = (svcPid != NULL && PsGetCurrentProcessId() == svcPid);

    if (!IsVolumeEnabled(volId) || length == 0) {
        InterlockedIncrement64(&ctx->WriteOps);
        FltReleaseContext(ctx);
        return FLT_PREOP_SUCCESS_NO_CALLBACK;
    }

    PNOVACACHE_STREAM_CONTEXT streamCtx = NULL;
    if (!NT_SUCCESS(FltGetStreamContext(FltObjects->Instance, FltObjects->FileObject, (PFLT_CONTEXT *)&streamCtx))) {
        streamCtx = NULL;
    }

    if (!NovacacheIsCacheableFileObjectFast(FltObjects, streamCtx)) {
        if (!isSvc && AcquireSharedMemReference()) {
            NovacacheNoteExternalDiskIo();
            ReleaseSharedMemReference();
        }
        if (streamCtx != NULL) FltReleaseContext(streamCtx);
        InterlockedIncrement64(&ctx->WriteOps);
        FltReleaseContext(ctx);
        return FLT_PREOP_SUCCESS_NO_CALLBACK;
    }

    BOOLEAN unknownOffset = (writeOffsetSigned < 0);
    ULONG64 offset = unknownOffset ? 0 : (ULONG64)writeOffsetSigned;
    ULONG64 fileId = 0;
    if (streamCtx != NULL) {
        fileId = streamCtx->FileId;
    } else if (!NT_SUCCESS(NovacacheGetFileId(FltObjects->Instance, FltObjects->FileObject, !isPagingIo, &fileId))) {
        fileId = 0;
    } else if (!isPagingIo) {
        if (!NT_SUCCESS(FltGetStreamContext(FltObjects->Instance, FltObjects->FileObject, (PFLT_CONTEXT *)&streamCtx))) {
            streamCtx = NULL;
        }
    }

    if (streamCtx != NULL) {
        InterlockedExchange(&streamCtx->StreamModified, 1);
    }

    ULONG32 blockSize = 65536;
    if (AcquireSharedMemReference()) {
        if (!isSvc) {
            NovacacheNoteExternalDiskIo();
        }
        if (gSharedMemHeader != NULL && gSharedMemHeader->BlockSize > 0) {
            blockSize = gSharedMemHeader->BlockSize;
        }
        ReleaseSharedMemReference();
    }

    ULONG64 startChunk = unknownOffset ? 0 : NovacacheBlockIdx(offset, blockSize);
    ULONG64 endChunk = unknownOffset ? 0 : NovacacheBlockIdx(offset + (ULONG64)length - 1, blockSize);
    ULONG64 numChunks64 = unknownOffset ? 0 : (endChunk - startChunk + 1);
    BOOLEAN wholeFile = (unknownOffset || fileId == 0 || numChunks64 > NOVACACHE_MAX_TRACKED_CHUNKS);
    ULONG32 numChunks = wholeFile ? 0 : (ULONG32)numChunks64;

    PNOVACACHE_WRITE_CTX wctx = gWriteCtxLookasideInitialized
        ? (PNOVACACHE_WRITE_CTX)ExAllocateFromNPagedLookasideList(&gWriteCtxLookaside)
        : (PNOVACACHE_WRITE_CTX)ExAllocatePool2(POOL_FLAG_NON_PAGED, sizeof(NOVACACHE_WRITE_CTX), NOVACACHE_TAG);

    if (wctx == NULL) {
        // OOM safe degrade: invalidate kernel L1/L2 and fence the file
        if (fileId != 0 && AcquireSharedMemReference()) {
            if (!wholeFile) {
                NovacacheInvalidateBlocksKernel(volId, fileId, startChunk, numChunks);
            }
            NovacacheAddFileFence(volId, fileId);
            ULONG32 ep = 0;
            if (streamCtx != NULL) {
                ep = (ULONG32)InterlockedIncrement(&streamCtx->StreamEpoch);
            }
            if (gSharedMemHeader != NULL) {
                InterlockedIncrement((volatile LONG *)&gSharedMemHeader->Reserved[0]);
            }
            UCHAR dummy = 0;
            NovacacheWriteToSharedRing(volId, 0, 0, SHARED_MEM_FLAG_INVALIDATE, 0, 0, (PVOID)fileId, ep, &dummy);
            ReleaseSharedMemReference();
        }
        if (streamCtx != NULL) FltReleaseContext(streamCtx);
        InterlockedIncrement64(&ctx->WriteOps);
        FltReleaseContext(ctx);
        return FLT_PREOP_SUCCESS_NO_CALLBACK;
    }

    LARGE_INTEGER perfFreq;
    LARGE_INTEGER now = KeQueryPerformanceCounter(&perfFreq);

    wctx->PreOpTick = (ULONG64)now.QuadPart;
    wctx->FileId = fileId;
    wctx->StartChunk = startChunk;
    wctx->VolumeId = volId;
    wctx->NumChunks = numChunks;
    wctx->PreEpochFirst = 0;
    wctx->StreamCtx = streamCtx; // transfers reference if non-NULL
    wctx->WholeFile = wholeFile;
    wctx->IsPagingIo = isPagingIo;

    if (wholeFile) {
        if (streamCtx != NULL) {
            InterlockedIncrement(&streamCtx->WholeFileActiveWrites);
        }
        if (fileId != 0) {
            NovacacheAddFileFence(volId, fileId);
        }
    } else {
        for (ULONG32 i = 0; i < numChunks; i++) {
            ULONG32 wb = NovacacheHashBucket(volId, fileId, startChunk + i, NOVACACHE_WRITE_BUCKETS);
            InterlockedIncrement(&gInflightWriteCount[wb]);
            ULONG32 ep = (ULONG32)InterlockedIncrement(&gBlockWriteEpoch[wb]);
            if (i == 0) {
                wctx->PreEpochFirst = ep;
            }
        }
        if (AcquireSharedMemReference()) {
            NovacacheInvalidateBlocksKernel(volId, fileId, startChunk, numChunks);
            ReleaseSharedMemReference();
        }
    }

    if (isPagingIo) {
        // Push invalidation right here in PreOp (<= APC_LEVEL) so PostOp at DISPATCH_LEVEL
        // only needs to touch non-paged counters and free wctx.
        if (fileId != 0 && KeGetCurrentIrql() <= APC_LEVEL && AcquireSharedMemReference()) {
            if (wholeFile) {
                ULONG32 ep = (streamCtx != NULL) ? (ULONG32)InterlockedIncrement(&streamCtx->StreamEpoch) : 0;
                if (gSharedMemHeader != NULL) {
                    InterlockedIncrement((volatile LONG *)&gSharedMemHeader->Reserved[0]);
                }
                UCHAR dummy = 0;
                (VOID)NovacacheWriteToSharedRingEx(volId, 0, 0, SHARED_MEM_FLAG_INVALIDATE, 0, 0, (PVOID)fileId, ep, &dummy, FALSE, 0, 0, NULL, TRUE, NULL);
            } else {
                UCHAR dummy = 0;
                BOOLEAN wroteAny = FALSE;
                for (ULONG32 i = 0; i < numChunks; i++) {
                    ULONG64 chunkOffset = (startChunk + i) * blockSize;
                    ULONG32 wb = NovacacheHashBucket(volId, fileId, startChunk + i, NOVACACHE_WRITE_BUCKETS);
                    ULONG64 writtenHead = 0;
                    if (NovacacheWriteToSharedRingEx(volId, chunkOffset, 1, SHARED_MEM_FLAG_WRITE_THROUGH, 0, 0, (PVOID)fileId, 0, &dummy, FALSE, 0, 0, NULL, FALSE, &writtenHead)) {
                        NovacacheAdvanceBucketFence(wb, writtenHead);
                        wroteAny = TRUE;
                    } else {
                        NovacacheAddFileFence(volId, fileId);
                        NovacacheAdvanceBucketFence(wb, 0xFFFFFFFFFFFFFFFFULL);
                    }
                }
                if (wroteAny && gSharedMemEvent != NULL) {
                    KeSetEvent(gSharedMemEvent, 0, FALSE);
                }
            }
            ReleaseSharedMemReference();
        } else if (fileId != 0 && !wholeFile) {
            NovacacheAddFileFence(volId, fileId);
            for (ULONG32 i = 0; i < numChunks; i++) {
                ULONG32 wb = NovacacheHashBucket(volId, fileId, startChunk + i, NOVACACHE_WRITE_BUCKETS);
                NovacacheAdvanceBucketFence(wb, 0xFFFFFFFFFFFFFFFFULL);
            }
        }

        InterlockedIncrement64(&ctx->WriteOps);
        FltReleaseContext(ctx);
        *CompletionContext = wctx;
        return FLT_PREOP_SUCCESS_WITH_CALLBACK;
    }

    // Lock user buffer if it's user-mode and we don't have MDL yet, so it is safe in PostOp
    if (FLT_IS_IRP_OPERATION(Data)) {
        if (Data->Iopb->Parameters.Write.MdlAddress == NULL) {
            PVOID rawBuffer = Data->Iopb->Parameters.Write.WriteBuffer;
            if (rawBuffer != NULL && (ULONG_PTR)rawBuffer < MmUserProbeAddress) {
                __try {
                    FltLockUserBuffer(Data);
                } __except (EXCEPTION_EXECUTE_HANDLER) {
                    KdPrint(("Novacache: Exception in FltLockUserBuffer (Write): 0x%08x\n", GetExceptionCode()));
                }
            }
        }
    }

    InterlockedIncrement64(&ctx->WriteOps);
    FltReleaseContext(ctx);

    *CompletionContext = wctx;
    return FLT_PREOP_SUCCESS_WITH_CALLBACK;
}

/*-------------------------------------------------
   Post-operation callback for IRP_MJ_WRITE
   Kernel NEVER writes data directly to shared L1 gCacheData;
   Rust is the single writer. Kernel invalidates L1/L2,
   pushes fence-tracked invalidation or solo 64KB write-alloc
   to the ring, and releases wctx LAST so gInflightWriteCount
   stays >= 1 until after gWriteBucketFenceHead is published.
-------------------------------------------------*/
FLT_POSTOP_CALLBACK_STATUS
NovacachePostOperationWrite(
    _Inout_ PFLT_CALLBACK_DATA Data,
    _In_ PCFLT_RELATED_OBJECTS FltObjects,
    _In_ PVOID CompletionContext,
    _In_ FLT_POST_OPERATION_FLAGS Flags
    )
{
    PNOVACACHE_WRITE_CTX wctx = (PNOVACACHE_WRITE_CTX)CompletionContext;
    if (wctx == NULL) {
        return FLT_POSTOP_FINISHED_PROCESSING;
    }

    // Paging writes already invalidated & pushed in PreOp; release non-paged state safely at any IRQL.
    if (wctx->IsPagingIo) {
        NovacacheReleaseWriteCtx(wctx);
        return FLT_POSTOP_FINISHED_PROCESSING;
    }

    if (Flags & FLTFL_POST_OPERATION_DRAINING) {
        NovacacheReleaseWriteCtx(wctx);
        return FLT_POSTOP_FINISHED_PROCESSING;
    }

    if (!NT_SUCCESS(Data->IoStatus.Status) || Data->IoStatus.Information == 0) {
        NovacacheReleaseWriteCtx(wctx);
        return FLT_POSTOP_FINISHED_PROCESSING;
    }

    if (!NovacacheIsCacheableFileObject(FltObjects)) {
        NovacacheReleaseWriteCtx(wctx);
        return FLT_POSTOP_FINISHED_PROCESSING;
    }

    if (!FLT_IS_IRP_OPERATION(Data)) {
        return NovacacheSafePostOperationWrite(Data, FltObjects, CompletionContext, Flags);
    }

    if (KeGetCurrentIrql() == DISPATCH_LEVEL) {
        FLT_POSTOP_CALLBACK_STATUS retStatus;
        if (FltDoCompletionProcessingWhenSafe(
                Data,
                FltObjects,
                CompletionContext,
                Flags,
                NovacacheSafePostOperationWrite,
                &retStatus
            ))
        {
            return retStatus;
        }
        if (!wctx->WholeFile) {
            for (ULONG32 i = 0; i < wctx->NumChunks; i++) {
                ULONG32 wb = NovacacheHashBucket(wctx->VolumeId, wctx->FileId, wctx->StartChunk + i, NOVACACHE_WRITE_BUCKETS);
                NovacacheAdvanceBucketFence(wb, 0xFFFFFFFFFFFFFFFFULL);
            }
        }
        NovacacheReleaseWriteCtx(wctx);
        return FLT_POSTOP_FINISHED_PROCESSING;
    }
    return NovacacheSafePostOperationWrite(Data, FltObjects, CompletionContext, Flags);
}

FLT_POSTOP_CALLBACK_STATUS
NovacacheSafePostOperationWrite(
    _Inout_ PFLT_CALLBACK_DATA Data,
    _In_ PCFLT_RELATED_OBJECTS FltObjects,
    _In_ PVOID CompletionContext,
    _In_ FLT_POST_OPERATION_FLAGS Flags
    )
{
    UNREFERENCED_PARAMETER(FltObjects);
    UNREFERENCED_PARAMETER(Flags);

    PNOVACACHE_WRITE_CTX wctx = (PNOVACACHE_WRITE_CTX)CompletionContext;
    if (wctx == NULL) {
        return FLT_POSTOP_FINISHED_PROCESSING;
    }

    if (!NT_SUCCESS(Data->IoStatus.Status) || Data->IoStatus.Information == 0) {
        NovacacheReleaseWriteCtx(wctx);
        return FLT_POSTOP_FINISHED_PROCESSING;
    }

    ULONG64 fileId = wctx->FileId;
    ULONG32 volId = wctx->VolumeId;
    UCHAR ioClass = IO_CLASS_NORMAL;
    ULONG32 streamEpoch = 0;
    if (Data->Iopb->TargetFileObject != NULL) {
        ULONG64 queriedId = 0;
        if (NT_SUCCESS(NovacacheGetFileIdAndClass(Data->Iopb->TargetInstance, Data->Iopb->TargetFileObject, FALSE, &queriedId, &ioClass, &streamEpoch))) {
            if (fileId == 0) {
                fileId = queriedId;
            }
        }
    }

    if (fileId == 0) {
        NovacacheReleaseWriteCtx(wctx);
        return FLT_POSTOP_FINISHED_PROCESSING;
    }

    PVOID fileObject = (PVOID)fileId;

    if (IsVolumeEnabled(volId) && AcquireSharedMemReference()) {
        PVOID buffer = NULL;
        ULONG length = (ULONG)Data->IoStatus.Information;
        BOOLEAN writeBackEnabled = (gSharedMemHeader->WriteBackEnabled != 0);
        ULONG32 blockSize = CACHE_BLOCK_SIZE;

        if (Data->Iopb->Parameters.Write.MdlAddress != NULL) {
            buffer = MmGetSystemAddressForMdlSafe(Data->Iopb->Parameters.Write.MdlAddress, NormalPagePriority | MdlMappingNoExecute);
        } else {
            PVOID rawBuffer = Data->Iopb->Parameters.Write.WriteBuffer;
            if (!FLT_IS_IRP_OPERATION(Data)) {
                buffer = rawBuffer;
            } else if (rawBuffer != NULL && (ULONG_PTR)rawBuffer >= MmUserProbeAddress) {
                buffer = rawBuffer;
            }
        }

        ULONG64 offset = (ULONG64)Data->Iopb->Parameters.Write.ByteOffset.QuadPart;
        if (Data->Iopb->Parameters.Write.ByteOffset.QuadPart >= 0 && length > 0) {
            NovacacheSetStreamEof(Data->Iopb->TargetInstance, Data->Iopb->TargetFileObject, (LONGLONG)(offset + length), TRUE);
        }

        if (wctx->WholeFile) {
            NovacacheAddFileFence(volId, fileId);
            ULONG32 newStreamEpoch = (wctx->StreamCtx != NULL)
                ? (ULONG32)InterlockedIncrement(&wctx->StreamCtx->StreamEpoch)
                : streamEpoch;
            InterlockedIncrement((volatile LONG *)&gSharedMemHeader->Reserved[0]);
            UCHAR dummyData = 0;
            (VOID)NovacacheWriteToSharedRingEx(volId, 0, 0, SHARED_MEM_FLAG_INVALIDATE, 0, 0, fileObject, newStreamEpoch, &dummyData, FALSE, 0, 0, NULL, TRUE, NULL);
        } else {
            NovacacheInvalidateBlocksKernel(volId, fileId, wctx->StartChunk, wctx->NumChunks);

            ULONG32 wb0 = NovacacheHashBucket(volId, fileId, wctx->StartChunk, NOVACACHE_WRITE_BUCKETS);
            BOOLEAN isSoloWrite = (wctx->NumChunks == 1 &&
                                   ReadAcquire(&gInflightWriteCount[wb0]) == 1 &&
                                   (ULONG32)ReadAcquire(&gBlockWriteEpoch[wb0]) == wctx->PreEpochFirst);

            ULONG64 ringUsed = gSharedMemHeader->Head - gSharedMemHeader->Tail;
            ULONG32 ringCap = gSharedMemHeader->RingCapacity;
            BOOLEAN ringHasPayloadHeadroom = (ringUsed < ((ULONG64)ringCap * 3ULL) / 4ULL);

            LARGE_INTEGER perfFreq;
            LARGE_INTEGER postOpTick = KeQueryPerformanceCounter(&perfFreq);
            UCHAR dummyData = 0;
            BOOLEAN wroteAny = FALSE;

            for (ULONG32 i = 0; i < wctx->NumChunks; i++) {
                ULONG64 chunkIdx = wctx->StartChunk + i;
                ULONG64 chunkOffset = chunkIdx * blockSize;
                ULONG64 chunkStartInWrite = (chunkOffset > offset) ? (chunkOffset - offset) : 0;
                ULONG64 chunkDataOffset = (offset > chunkOffset) ? (offset - chunkOffset) : 0;
                ULONG64 copyLen = (blockSize > chunkDataOffset) ? (blockSize - chunkDataOffset) : 0;
                if (chunkStartInWrite + copyLen > length) {
                    copyLen = (length > chunkStartInWrite) ? (length - chunkStartInWrite) : 0;
                }

                ULONG32 wb = NovacacheHashBucket(volId, fileId, chunkIdx, NOVACACHE_WRITE_BUCKETS);
                BOOLEAN sendFullPayload = (isSoloWrite &&
                                           ringHasPayloadHeadroom &&
                                           buffer != NULL &&
                                           copyLen == blockSize &&
                                           chunkDataOffset == 0);
                ULONG32 ringFlags = (sendFullPayload && writeBackEnabled)
                    ? SHARED_MEM_FLAG_WRITE_BACK
                    : SHARED_MEM_FLAG_WRITE_THROUGH;
                ringFlags |= ((ULONG32)ioClass << SHARED_MEM_IO_CLASS_SHIFT) & SHARED_MEM_IO_CLASS_MASK;

                ULONG64 writtenHead = 0;
                BOOLEAN ok = FALSE;
                __try {
                    if (sendFullPayload) {
                        ok = NovacacheWriteToSharedRingEx(
                            volId, chunkOffset, (ULONG32)copyLen, ringFlags,
                            wctx->PreOpTick, postOpTick.QuadPart, fileObject, streamEpoch,
                            (PUCHAR)buffer + chunkStartInWrite,
                            FALSE, 0, 0, NULL, FALSE, &writtenHead);
                    } else {
                        ok = NovacacheWriteToSharedRingEx(
                            volId, chunkOffset, 1, ringFlags,
                            wctx->PreOpTick, postOpTick.QuadPart, fileObject, streamEpoch,
                            &dummyData,
                            FALSE, 0, 0, NULL, FALSE, &writtenHead);
                    }
                    InterlockedIncrement64(&gSharedMemHeader->CachedWritesTotal);
                    if (ok && sendFullPayload && writeBackEnabled && ioClass != IO_CLASS_BYPASS_L2) {
                        InterlockedIncrement((volatile LONG *)&gSharedMemHeader->DirtyCount);
                    }
                } __except (EXCEPTION_EXECUTE_HANDLER) {
                    ok = FALSE;
                }

                if (ok) {
                    NovacacheAdvanceBucketFence(wb, writtenHead);
                    wroteAny = TRUE;
                } else {
                    NovacacheAddFileFence(volId, fileId);
                    NovacacheAdvanceBucketFence(wb, 0xFFFFFFFFFFFFFFFFULL);
                }
            }
            if (wroteAny && gSharedMemEvent != NULL) {
                KeSetEvent(gSharedMemEvent, 0, FALSE);
            }
        }
        ReleaseSharedMemReference();
    } else if (IsVolumeEnabled(volId) && !wctx->WholeFile) {
        NovacacheAddFileFence(volId, fileId);
        for (ULONG32 i = 0; i < wctx->NumChunks; i++) {
            ULONG32 wb = NovacacheHashBucket(volId, fileId, wctx->StartChunk + i, NOVACACHE_WRITE_BUCKETS);
            NovacacheAdvanceBucketFence(wb, 0xFFFFFFFFFFFFFFFFULL);
        }
    }

    // Release LAST so gInflightWriteCount[wb] remains >= 1 until after gWriteBucketFenceHead[wb] is updated.
    NovacacheReleaseWriteCtx(wctx);
    return FLT_POSTOP_FINISHED_PROCESSING;
}

/*-------------------------------------------------
   File System Control (FSCTL) callbacks
   Invalidates L1/L2 for sparse zero-data (VHDX TRIM/discard),
   duplicate extents, offload write, compression, and file-level trim.
-------------------------------------------------*/
FLT_PREOP_CALLBACK_STATUS
NovacachePreOperationFsControl(
    _Inout_ PFLT_CALLBACK_DATA Data,
    _In_    PCFLT_RELATED_OBJECTS FltObjects,
    _Out_   PVOID *CompletionContext
    )
{
    *CompletionContext = NULL;

    if (Data->Iopb->MinorFunction != IRP_MN_USER_FS_REQUEST) {
        return FLT_PREOP_SUCCESS_NO_CALLBACK;
    }

    ULONG fsctl = Data->Iopb->Parameters.FileSystemControl.Buffered.FsControlCode;
    BOOLEAN isZeroData = (fsctl == FSCTL_SET_ZERO_DATA);
    if (!isZeroData &&
        fsctl != FSCTL_DUPLICATE_EXTENTS_TO_FILE &&
        fsctl != FSCTL_DUPLICATE_EXTENTS_TO_FILE_EX &&
        fsctl != FSCTL_OFFLOAD_WRITE &&
        fsctl != FSCTL_SET_COMPRESSION &&
        fsctl != FSCTL_FILE_LEVEL_TRIM) {
        return FLT_PREOP_SUCCESS_NO_CALLBACK;
    }

    PNOVACACHE_INSTANCE_CONTEXT ctx = NULL;
    if (!NT_SUCCESS(FltGetInstanceContext(FltObjects->Instance, (PFLT_CONTEXT *)&ctx)) || ctx == NULL) {
        return FLT_PREOP_SUCCESS_NO_CALLBACK;
    }
    ULONG32 volId = ctx->VolumeId;
    FltReleaseContext(ctx);

    if (!IsVolumeEnabled(volId)) {
        return FLT_PREOP_SUCCESS_NO_CALLBACK;
    }

    PNOVACACHE_STREAM_CONTEXT streamCtx = NULL;
    if (!NT_SUCCESS(FltGetStreamContext(FltObjects->Instance, FltObjects->FileObject, (PFLT_CONTEXT *)&streamCtx))) {
        streamCtx = NULL;
    }

    if (!NovacacheIsCacheableFileObjectFast(FltObjects, streamCtx)) {
        if (streamCtx != NULL) FltReleaseContext(streamCtx);
        return FLT_PREOP_SUCCESS_NO_CALLBACK;
    }

    if (streamCtx != NULL) {
        InterlockedExchange(&streamCtx->StreamModified, 1);
    }

    ULONG64 fileId = 0;
    if (streamCtx != NULL) {
        fileId = streamCtx->FileId;
    } else if (!NT_SUCCESS(NovacacheGetFileId(FltObjects->Instance, FltObjects->FileObject, TRUE, &fileId))) {
        fileId = 0;
    } else {
        if (NT_SUCCESS(FltGetStreamContext(FltObjects->Instance, FltObjects->FileObject, (PFLT_CONTEXT *)&streamCtx)) && streamCtx != NULL) {
            InterlockedExchange(&streamCtx->StreamModified, 1);
        } else {
            streamCtx = NULL;
        }
    }

    ULONG32 blockSize = 65536;
    if (AcquireSharedMemReference()) {
        if (gSharedMemHeader != NULL && gSharedMemHeader->BlockSize > 0) {
            blockSize = gSharedMemHeader->BlockSize;
        }
        ReleaseSharedMemReference();
    }

    BOOLEAN wholeFile = TRUE;
    ULONG64 startChunk = 0;
    ULONG32 numChunks = 0;

    if (isZeroData && fileId != 0) {
        PVOID inBuf = Data->Iopb->Parameters.FileSystemControl.Buffered.SystemBuffer;
        ULONG inLen = Data->Iopb->Parameters.FileSystemControl.Buffered.InputBufferLength;
        if (inBuf != NULL && inLen >= sizeof(NOVACACHE_ZERO_DATA_INFO)) {
            NOVACACHE_ZERO_DATA_INFO zdi;
            BOOLEAN copied = FALSE;
            __try {
                RtlCopyMemory(&zdi, inBuf, sizeof(zdi));
                copied = TRUE;
            } __except (EXCEPTION_EXECUTE_HANDLER) {
                copied = FALSE;
            }
            if (copied) {
                if (zdi.BeyondFinalZero.QuadPart <= zdi.FileOffset.QuadPart) {
                    if (streamCtx != NULL) FltReleaseContext(streamCtx);
                    return FLT_PREOP_SUCCESS_NO_CALLBACK;
                }
                if (zdi.FileOffset.QuadPart >= 0) {
                    ULONG64 sc = (ULONG64)zdi.FileOffset.QuadPart / blockSize;
                    ULONG64 ec = ((ULONG64)zdi.BeyondFinalZero.QuadPart - 1) / blockSize;
                    if (ec >= sc && (ec - sc + 1) <= NOVACACHE_MAX_TRACKED_CHUNKS) {
                        wholeFile = FALSE;
                        startChunk = sc;
                        numChunks = (ULONG32)(ec - sc + 1);
                    }
                }
            }
        }
    }

    PNOVACACHE_WRITE_CTX wctx = gWriteCtxLookasideInitialized
        ? (PNOVACACHE_WRITE_CTX)ExAllocateFromNPagedLookasideList(&gWriteCtxLookaside)
        : (PNOVACACHE_WRITE_CTX)ExAllocatePool2(POOL_FLAG_NON_PAGED, sizeof(NOVACACHE_WRITE_CTX), NOVACACHE_TAG);

    if (wctx == NULL) {
        if (fileId != 0 && AcquireSharedMemReference()) {
            NovacacheAddFileFence(volId, fileId);
            ULONG32 ep = (streamCtx != NULL) ? (ULONG32)InterlockedIncrement(&streamCtx->StreamEpoch) : 0;
            if (gSharedMemHeader != NULL) {
                InterlockedIncrement((volatile LONG *)&gSharedMemHeader->Reserved[0]);
            }
            UCHAR dummy = 0;
            NovacacheWriteToSharedRing(volId, 0, 0, SHARED_MEM_FLAG_INVALIDATE, 0, 0, (PVOID)fileId, ep, &dummy);
            ReleaseSharedMemReference();
        }
        if (streamCtx != NULL) FltReleaseContext(streamCtx);
        return FLT_PREOP_SUCCESS_NO_CALLBACK;
    }

    wctx->PreOpTick = 0;
    wctx->FileId = fileId;
    wctx->StartChunk = startChunk;
    wctx->VolumeId = volId;
    wctx->NumChunks = numChunks;
    wctx->PreEpochFirst = 0;
    wctx->StreamCtx = streamCtx;
    wctx->WholeFile = wholeFile;
    wctx->IsPagingIo = FALSE;

    if (wholeFile) {
        if (streamCtx != NULL) {
            InterlockedIncrement(&streamCtx->WholeFileActiveWrites);
        }
        if (fileId != 0) {
            NovacacheAddFileFence(volId, fileId);
        }
    } else {
        for (ULONG32 i = 0; i < numChunks; i++) {
            ULONG32 wb = NovacacheHashBucket(volId, fileId, startChunk + i, NOVACACHE_WRITE_BUCKETS);
            InterlockedIncrement(&gInflightWriteCount[wb]);
            InterlockedIncrement(&gBlockWriteEpoch[wb]);
        }
        if (AcquireSharedMemReference()) {
            NovacacheInvalidateBlocksKernel(volId, fileId, startChunk, numChunks);
            ReleaseSharedMemReference();
        }
    }

    *CompletionContext = wctx;
    return FLT_PREOP_SUCCESS_WITH_CALLBACK;
}

FLT_POSTOP_CALLBACK_STATUS
NovacachePostOperationFsControl(
    _Inout_ PFLT_CALLBACK_DATA Data,
    _In_ PCFLT_RELATED_OBJECTS FltObjects,
    _In_ PVOID CompletionContext,
    _In_ FLT_POST_OPERATION_FLAGS Flags
    )
{
    PNOVACACHE_WRITE_CTX wctx = (PNOVACACHE_WRITE_CTX)CompletionContext;
    if (wctx == NULL) {
        return FLT_POSTOP_FINISHED_PROCESSING;
    }

    if ((Flags & FLTFL_POST_OPERATION_DRAINING) || !NT_SUCCESS(Data->IoStatus.Status)) {
        NovacacheReleaseWriteCtx(wctx);
        return FLT_POSTOP_FINISHED_PROCESSING;
    }

    if (KeGetCurrentIrql() == DISPATCH_LEVEL) {
        FLT_POSTOP_CALLBACK_STATUS retStatus;
        if (FltDoCompletionProcessingWhenSafe(
                Data,
                FltObjects,
                CompletionContext,
                Flags,
                NovacacheSafePostOperationFsControl,
                &retStatus
            ))
        {
            return retStatus;
        }
        if (!wctx->WholeFile) {
            for (ULONG32 i = 0; i < wctx->NumChunks; i++) {
                ULONG32 wb = NovacacheHashBucket(wctx->VolumeId, wctx->FileId, wctx->StartChunk + i, NOVACACHE_WRITE_BUCKETS);
                NovacacheAdvanceBucketFence(wb, 0xFFFFFFFFFFFFFFFFULL);
            }
        }
        NovacacheReleaseWriteCtx(wctx);
        return FLT_POSTOP_FINISHED_PROCESSING;
    }

    return NovacacheSafePostOperationFsControl(Data, FltObjects, CompletionContext, Flags);
}

FLT_POSTOP_CALLBACK_STATUS
NovacacheSafePostOperationFsControl(
    _Inout_ PFLT_CALLBACK_DATA Data,
    _In_ PCFLT_RELATED_OBJECTS FltObjects,
    _In_ PVOID CompletionContext,
    _In_ FLT_POST_OPERATION_FLAGS Flags
    )
{
    UNREFERENCED_PARAMETER(Data);
    UNREFERENCED_PARAMETER(FltObjects);
    UNREFERENCED_PARAMETER(Flags);

    PNOVACACHE_WRITE_CTX wctx = (PNOVACACHE_WRITE_CTX)CompletionContext;
    if (wctx == NULL) {
        return FLT_POSTOP_FINISHED_PROCESSING;
    }

    ULONG32 volId = wctx->VolumeId;
    ULONG64 fileId = wctx->FileId;
    if (fileId != 0 && IsVolumeEnabled(volId) && AcquireSharedMemReference()) {
        ULONG32 blockSize = CACHE_BLOCK_SIZE;
        UCHAR dummy = 0;
        if (wctx->WholeFile) {
            NovacacheAddFileFence(volId, fileId);
            ULONG32 ep = (wctx->StreamCtx != NULL) ? (ULONG32)InterlockedIncrement(&wctx->StreamCtx->StreamEpoch) : 0;
            InterlockedIncrement((volatile LONG *)&gSharedMemHeader->Reserved[0]);
            (VOID)NovacacheWriteToSharedRingEx(volId, 0, 0, SHARED_MEM_FLAG_INVALIDATE, 0, 0, (PVOID)fileId, ep, &dummy, FALSE, 0, 0, NULL, TRUE, NULL);
        } else {
            NovacacheInvalidateBlocksKernel(volId, fileId, wctx->StartChunk, wctx->NumChunks);
            BOOLEAN wroteAny = FALSE;
            for (ULONG32 i = 0; i < wctx->NumChunks; i++) {
                ULONG64 chunkOffset = (wctx->StartChunk + i) * blockSize;
                ULONG32 wb = NovacacheHashBucket(volId, fileId, wctx->StartChunk + i, NOVACACHE_WRITE_BUCKETS);
                ULONG64 writtenHead = 0;
                if (NovacacheWriteToSharedRingEx(volId, chunkOffset, 1, SHARED_MEM_FLAG_WRITE_THROUGH, 0, 0, (PVOID)fileId, 0, &dummy, FALSE, 0, 0, NULL, FALSE, &writtenHead)) {
                    NovacacheAdvanceBucketFence(wb, writtenHead);
                    wroteAny = TRUE;
                } else {
                    NovacacheAddFileFence(volId, fileId);
                    NovacacheAdvanceBucketFence(wb, 0xFFFFFFFFFFFFFFFFULL);
                }
            }
            if (wroteAny && gSharedMemEvent != NULL) {
                KeSetEvent(gSharedMemEvent, 0, FALSE);
            }
        }
        ReleaseSharedMemReference();
    } else if (fileId != 0 && !wctx->WholeFile) {
        NovacacheAddFileFence(volId, fileId);
        for (ULONG32 i = 0; i < wctx->NumChunks; i++) {
            ULONG32 wb = NovacacheHashBucket(volId, fileId, wctx->StartChunk + i, NOVACACHE_WRITE_BUCKETS);
            NovacacheAdvanceBucketFence(wb, 0xFFFFFFFFFFFFFFFFULL);
        }
    }

    NovacacheReleaseWriteCtx(wctx);
    return FLT_POSTOP_FINISHED_PROCESSING;
}

/*-------------------------------------------------
   Pre-operation callback for IRP_MJ_SET_INFORMATION
   Handles cache invalidation when file metadata changes:
   - FileEndOfFileInformation (truncate): invalidate blocks beyond new size
   - FileDispositionInformation (delete): invalidate all blocks for the file
   - FileRenameInformation: invalidate all blocks for old name
-------------------------------------------------*/
FLT_PREOP_CALLBACK_STATUS
NovacachePreOperationSetInfo(
    _Inout_ PFLT_CALLBACK_DATA Data,
    _In_    PCFLT_RELATED_OBJECTS FltObjects,
    _Out_   PVOID *CompletionContext
    )
{
    PNOVACACHE_INSTANCE_CONTEXT ctx = NULL;
    NTSTATUS status;

    UNREFERENCED_PARAMETER(CompletionContext);

    status = FltGetInstanceContext(FltObjects->Instance,
                                   (PFLT_CONTEXT *)&ctx);
    if (!NT_SUCCESS(status) || ctx == NULL) {
        return FLT_PREOP_SUCCESS_NO_CALLBACK;
    }

    FILE_INFORMATION_CLASS infoClass = Data->Iopb->Parameters.SetFileInformation.FileInformationClass;

    if (infoClass == FileRenameInformation) {
        if (IsVolumeEnabled(ctx->VolumeId)) {
            PNOVACACHE_STREAM_CONTEXT streamCtx = NULL;
            if (NT_SUCCESS(FltGetStreamContext(FltObjects->Instance, FltObjects->FileObject, (PFLT_CONTEXT *)&streamCtx)) && streamCtx != NULL) {
                streamCtx->IoClassSet = 0;
                streamCtx->CacheableChecked = 0;
                FltReleaseContext(streamCtx);
            }
        }
        FltReleaseContext(ctx);
        return FLT_PREOP_SUCCESS_NO_CALLBACK;
    }

    if (infoClass == FileEndOfFileInformation ||
        infoClass == FileAllocationInformation ||
        infoClass == FileValidDataLengthInformation ||
        infoClass == FileDispositionInformation ||
        infoClass == FileDispositionInformationEx)
    {
        if (!IsVolumeEnabled(ctx->VolumeId)) {
            FltReleaseContext(ctx);
            return FLT_PREOP_SUCCESS_NO_CALLBACK;
        }
        ULONG32 volId = ctx->VolumeId;
        ULONG64 fileId = 0;
        BOOLEAN eofValid = FALSE;
        LONGLONG cachedEof = 0;

        PNOVACACHE_STREAM_CONTEXT streamCtx = NULL;
        if (NT_SUCCESS(FltGetStreamContext(FltObjects->Instance, FltObjects->FileObject, (PFLT_CONTEXT *)&streamCtx)) && streamCtx != NULL) {
            fileId = streamCtx->FileId;
            eofValid = (ReadAcquire(&streamCtx->EofValid) != 0);
            cachedEof = eofValid ? ReadAcquire64(&streamCtx->CachedEof) : 0;
            InterlockedExchange(&streamCtx->StreamModified, 1);
        } else {
            (VOID)NovacacheGetFileId(FltObjects->Instance, FltObjects->FileObject, TRUE, &fileId);
            if (NT_SUCCESS(FltGetStreamContext(FltObjects->Instance, FltObjects->FileObject, (PFLT_CONTEXT *)&streamCtx)) && streamCtx != NULL) {
                InterlockedExchange(&streamCtx->StreamModified, 1);
            } else {
                streamCtx = NULL;
            }
        }

        if (infoClass == FileAllocationInformation || infoClass == FileEndOfFileInformation) {
            LONGLONG newSize = -1;
            BOOLEAN haveNewSize = FALSE;
            PVOID infoBuf = Data->Iopb->Parameters.SetFileInformation.InfoBuffer;
            ULONG infoLen = Data->Iopb->Parameters.SetFileInformation.Length;

            if (infoBuf != NULL) {
                __try {
                    if (infoClass == FileAllocationInformation && infoLen >= sizeof(FILE_ALLOCATION_INFORMATION)) {
                        newSize = ((PFILE_ALLOCATION_INFORMATION)infoBuf)->AllocationSize.QuadPart;
                        haveNewSize = TRUE;
                    } else if (infoClass == FileEndOfFileInformation && infoLen >= sizeof(FILE_END_OF_FILE_INFORMATION)) {
                        newSize = ((PFILE_END_OF_FILE_INFORMATION)infoBuf)->EndOfFile.QuadPart;
                        haveNewSize = TRUE;
                    }
                } __except (EXCEPTION_EXECUTE_HANDLER) {
                    haveNewSize = FALSE;
                }
            }

            if (haveNewSize && newSize >= 0 && eofValid) {
                if (newSize >= cachedEof) {
                    if (infoClass == FileEndOfFileInformation) {
                        if (AcquireSharedMemReference()) {
                            ULONG32 bs = gSharedMemHeader->BlockSize;
                            if (bs > 0 && cachedEof > 0 && (cachedEof % bs) != 0) {
                                ULONG64 tailBlk = (ULONG64)cachedEof / bs;
                                ULONG32 wb = NovacacheHashBucket(volId, fileId, tailBlk, NOVACACHE_WRITE_BUCKETS);
                                InterlockedIncrement(&gBlockWriteEpoch[wb]);
                                (VOID)NovacacheInvalidateFileRangeFast(volId, fileId, tailBlk, tailBlk);
                                UCHAR dummy = 0;
                                ULONG64 writtenHead = 0;
                                if (NovacacheWriteToSharedRingEx(volId, tailBlk * bs, 1, SHARED_MEM_FLAG_WRITE_THROUGH, 0, 0, (PVOID)fileId, 0, &dummy, FALSE, 0, 0, NULL, TRUE, &writtenHead)) {
                                    NovacacheAdvanceBucketFence(wb, writtenHead);
                                } else {
                                    NovacacheAddFileFence(volId, fileId);
                                    NovacacheAdvanceBucketFence(wb, 0xFFFFFFFFFFFFFFFFULL);
                                }
                            }
                            ReleaseSharedMemReference();
                        }
                        if (streamCtx != NULL) {
                            InterlockedExchange64(&streamCtx->CachedEof, newSize);
                            InterlockedExchange(&streamCtx->EofValid, 1);
                            FltReleaseContext(streamCtx);
                        }
                    } else {
                        if (streamCtx != NULL) {
                            FltReleaseContext(streamCtx);
                        }
                    }
                    FltReleaseContext(ctx);
                    return FLT_PREOP_SUCCESS_NO_CALLBACK;
                }

                // Shrinking file: invalidate only [newSize / bs .. (cachedEof - 1) / bs]
                if (AcquireSharedMemReference()) {
                    ULONG32 bs = gSharedMemHeader->BlockSize;
                    if (bs > 0 && cachedEof > 0) {
                        ULONG64 startBlk = (ULONG64)newSize / bs;
                        ULONG64 endBlk = ((ULONG64)cachedEof - 1) / bs;
                        if (startBlk <= endBlk) {
                            if ((endBlk - startBlk + 1) <= NOVACACHE_MAX_TRACKED_CHUNKS) {
                                (VOID)NovacacheInvalidateFileRangeFast(volId, fileId, startBlk, endBlk);
                                UCHAR dummy = 0;
                                BOOLEAN wroteAny = FALSE;
                                for (ULONG64 b = startBlk; b <= endBlk; b++) {
                                    ULONG32 wb = NovacacheHashBucket(volId, fileId, b, NOVACACHE_WRITE_BUCKETS);
                                    InterlockedIncrement(&gBlockWriteEpoch[wb]);
                                    ULONG64 writtenHead = 0;
                                    if (NovacacheWriteToSharedRingEx(volId, b * bs, 1, SHARED_MEM_FLAG_WRITE_THROUGH, 0, 0, (PVOID)fileId, 0, &dummy, FALSE, 0, 0, NULL, FALSE, &writtenHead)) {
                                        NovacacheAdvanceBucketFence(wb, writtenHead);
                                        wroteAny = TRUE;
                                    } else {
                                        NovacacheAddFileFence(volId, fileId);
                                        NovacacheAdvanceBucketFence(wb, 0xFFFFFFFFFFFFFFFFULL);
                                    }
                                }
                                if (wroteAny && gSharedMemEvent != NULL) {
                                    KeSetEvent(gSharedMemEvent, 0, FALSE);
                                }
                            } else {
                                NovacacheAddFileFence(volId, fileId);
                                ULONG32 newStreamEpoch = (streamCtx != NULL)
                                    ? (ULONG32)InterlockedIncrement(&streamCtx->StreamEpoch)
                                    : 0;
                                InterlockedIncrement((volatile LONG *)&gSharedMemHeader->Reserved[0]);
                                UCHAR dummyData = 0;
                                NovacacheWriteToSharedRing(volId, 0, 0, SHARED_MEM_FLAG_INVALIDATE, 0, 0, (PVOID)fileId, newStreamEpoch, &dummyData);
                            }
                        }
                    }
                    ReleaseSharedMemReference();
                }
                if (streamCtx != NULL) {
                    InterlockedExchange64(&streamCtx->CachedEof, newSize);
                    InterlockedExchange(&streamCtx->EofValid, 1);
                    FltReleaseContext(streamCtx);
                }
                FltReleaseContext(ctx);
                return FLT_PREOP_SUCCESS_NO_CALLBACK;
            }
        }

        // Disposition (delete) or EOF/allocation change with unknown prior EOF
        if (streamCtx != NULL) {
            if (infoClass == FileDispositionInformation || infoClass == FileDispositionInformationEx) {
                streamCtx->DeleteOnClose = TRUE;
            }
            InterlockedExchange(&streamCtx->EofValid, 0);
        }

        if (fileId != 0 && AcquireSharedMemReference()) {
            ULONG32 invalidated = NovacacheInvalidateFileL1AndL2(volId, fileId, cachedEof, eofValid);
            ULONG32 newStreamEpoch = (streamCtx != NULL)
                ? (ULONG32)InterlockedIncrement(&streamCtx->StreamEpoch)
                : 0;
            InterlockedIncrement((volatile LONG *)&gSharedMemHeader->Reserved[0]);
            UCHAR dummyData = 0;
            NovacacheWriteToSharedRing(volId, 0, 0, SHARED_MEM_FLAG_INVALIDATE, 0, 0, (PVOID)fileId, newStreamEpoch, &dummyData);

            KdPrint(("Novacache: SET_INFO invalidation volId=%u class=%d total_invalidated=%lu\n",
                     volId, infoClass, invalidated));
            ReleaseSharedMemReference();
        }

        if (streamCtx != NULL) {
            FltReleaseContext(streamCtx);
        }
    }

    FltReleaseContext(ctx);

    // Always let the operation proceed
    return FLT_PREOP_SUCCESS_NO_CALLBACK;
}

/*-------------------------------------------------
   Write to shared memory ring buffer
-------------------------------------------------*/
BOOLEAN
NovacacheWriteToSharedRingEx(
    _In_ ULONG32 VolumeId,
    _In_ ULONG64 Offset,
    _In_ ULONG32 Length,
    _In_ ULONG32 Flags,
    _In_ ULONG64 PreOpTick,
    _In_ ULONG64 PostOpTick,
    _In_ PVOID FileObject,
    _In_ ULONG32 StreamEpoch,
    _In_reads_bytes_(Length) PVOID Data,
    _In_ BOOLEAN CheckReadEpoch,
    _In_ ULONG32 WriteBucket,
    _In_ ULONG32 ExpectedBlockEpoch,
    _In_opt_ PNOVACACHE_STREAM_CONTEXT StreamCtx,
    _In_ BOOLEAN SignalEvent,
    _Out_opt_ PULONG64 OutWrittenHead
    )
{
    PSHARED_MEM_HEADER hdr = gSharedMemHeader;
    PSHARED_MEM_BLOCK_DESC descs = gSharedMemDescriptors;
    PUCHAR ringData = gSharedMemData;

    if (OutWrittenHead != NULL) {
        *OutWrittenHead = 0;
    }

    if (!hdr || !descs || !ringData || (Length == 0 && !(Flags & SHARED_MEM_FLAG_INVALIDATE)) || Length > CACHE_BLOCK_SIZE || FileObject == NULL) {
        return FALSE;
    }

    ULONG32 ringCapacity = hdr->RingCapacity;
    if (ringCapacity == 0) {
        return FALSE;
    }

    BOOLEAN isCritical = (Flags & (SHARED_MEM_FLAG_INVALIDATE | SHARED_MEM_FLAG_WRITE_THROUGH | SHARED_MEM_FLAG_WRITE_BACK)) != 0;
    ULONG32 reservedCrit = (ringCapacity >= 256) ? (ringCapacity / 4) : 64;
    if (reservedCrit > 512) reservedCrit = 512;
    ULONG32 attempts = 0;
    const ULONG32 maxAttempts = (isCritical && KeGetCurrentIrql() == PASSIVE_LEVEL) ? 200 : 1;
    BOOLEAN written = FALSE;

    while (attempts < maxAttempts) {
        KeEnterCriticalRegion();
        ExAcquirePushLockExclusive(&gRingBufferLock);

        __try {
            // Linearizability check for PostRead fills: reject immediately if any write
            // started or completed for this block or whole file since PreRead.
            if (CheckReadEpoch) {
                ULONG32 wb = WriteBucket % NOVACACHE_WRITE_BUCKETS;
                if (ReadAcquire(&gInflightWriteCount[wb]) != 0 ||
                    (ULONG32)ReadAcquire(&gBlockWriteEpoch[wb]) != ExpectedBlockEpoch ||
                    (StreamCtx != NULL && ReadAcquire(&StreamCtx->WholeFileActiveWrites) != 0)) {
                    ExReleasePushLockExclusive(&gRingBufferLock);
                    KeLeaveCriticalRegion();
                    return FALSE;
                }
            }

            ULONG64 head = hdr->Head;
            ULONG64 tail = hdr->Tail;
            ULONG64 used = head - tail;

            if (!isCritical && ringCapacity > reservedCrit && used >= (ULONG64)(ringCapacity - reservedCrit)) {
                // Reserve headroom exclusively for critical write/INVALIDATE events
                ExReleasePushLockExclusive(&gRingBufferLock);
                KeLeaveCriticalRegion();
                return FALSE;
            }

            if (used >= ringCapacity) {
                ExReleasePushLockExclusive(&gRingBufferLock);
                KeLeaveCriticalRegion();
                attempts++;
                if (isCritical && attempts < maxAttempts) {
                    if (gSharedMemEvent) {
                        KeSetEvent(gSharedMemEvent, 0, FALSE);
                    }
                    LARGE_INTEGER delay;
                    delay.QuadPart = -10000; // 1 ms
                    KeDelayExecutionThread(KernelMode, FALSE, &delay);
                    continue;
                }
                if (isCritical) {
                    KdPrint(("Novacache: WARNING: Ring buffer full, dropped critical event (Flags=0x%x, volId=%u, offset=%llu)\n",
                             Flags, VolumeId, (unsigned long long)Offset));
                }
                return FALSE;
            }

            ULONG32 idx = (ULONG32)(head % ringCapacity);

            descs[idx].VolumeId = VolumeId;
            descs[idx].Offset = Offset;
            descs[idx].Length = Length;
            descs[idx].Flags = Flags;
            descs[idx].Status = StreamEpoch;
            descs[idx].PreOpTick = PreOpTick;
            descs[idx].PostOpTick = PostOpTick;
            descs[idx].FileObject = (ULONG64)FileObject;
            descs[idx].Crc32 = 0;

            if (Length > 0) {
                PUCHAR dest = ringData + ((ULONG64)idx * CACHE_BLOCK_SIZE);
                RtlCopyMemory(dest, Data, Length);
            }

            KeMemoryBarrier();
            ULONG64 nextHead = head + 1;
            InterlockedExchange64((volatile LONG64*)&hdr->Head, (LONG64)nextHead);
            if (OutWrittenHead != NULL) {
                *OutWrittenHead = nextHead;
            }
            written = TRUE;
        } __except (EXCEPTION_EXECUTE_HANDLER) {
            KdPrint(("Novacache: Exception in WriteToSharedRing: 0x%08x\n", GetExceptionCode()));
            written = FALSE;
        }

        ExReleasePushLockExclusive(&gRingBufferLock);
        KeLeaveCriticalRegion();
        break;
    }

    if (written && SignalEvent && gSharedMemEvent) {
        KeSetEvent(gSharedMemEvent, 0, FALSE);
    }
    return written;
}

VOID
NovacacheWriteToSharedRing(
    _In_ ULONG32 VolumeId,
    _In_ ULONG64 Offset,
    _In_ ULONG32 Length,
    _In_ ULONG32 Flags,
    _In_ ULONG64 PreOpTick,
    _In_ ULONG64 PostOpTick,
    _In_ PVOID FileObject,
    _In_ ULONG32 StreamEpoch,
    _In_reads_bytes_(Length) PVOID Data
    )
{
    (VOID)NovacacheWriteToSharedRingEx(
        VolumeId, Offset, Length, Flags, PreOpTick, PostOpTick,
        FileObject, StreamEpoch, Data, FALSE, 0, 0, NULL, TRUE, NULL);
}
