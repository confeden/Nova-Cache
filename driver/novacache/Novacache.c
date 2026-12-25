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
HANDLE gSharedMemSectionHandle = NULL;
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
} NOVACACHE_L2_BACKEND, *PNOVACACHE_L2_BACKEND;

static NOVACACHE_L2_BACKEND gL2Backends[NOVACACHE_MAX_L2_BACKENDS];
volatile PVOID gServiceProcessId = NULL;

volatile PVOID gSharedMemView = NULL;
volatile PSHARED_MEM_HEADER gSharedMemHeader = NULL;
volatile PSHARED_MEM_BLOCK_DESC gSharedMemDescriptors = NULL;
volatile PUCHAR gSharedMemData = NULL;
volatile PCACHE_DIRECTORY_ENTRY gCacheDirectory = NULL;
volatile PCACHE_DIRECTORY_ENTRY gL2CacheDirectory = NULL;
volatile PUCHAR gCacheData = NULL;
PKEVENT gSharedMemEvent = NULL;
HANDLE gSharedMemEventHandle = NULL;
LONG gSharedMemRefAndState = 0;
SIZE_T gSharedMemViewSize = 0;
#define NOVACACHE_FILE_FENCE_BUCKETS    256
#define NOVACACHE_FILE_FENCE_WAYS       4
#define NOVACACHE_FILE_FENCE_SLOTS      (NOVACACHE_FILE_FENCE_BUCKETS * NOVACACHE_FILE_FENCE_WAYS)
#define NOVACACHE_FAST_INVAL_MAX_BLOCKS 4096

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
NPAGED_LOOKASIDE_LIST gL2ReadLookaside;
BOOLEAN gL2LookasideInitialized = FALSE;
volatile LONG gDroppedCriticalEvents = 0;
extern POBJECT_TYPE *MmSectionObjectType;

// Exact mirror of hash_bucket() in crates/nova-cache-driver-comm/src/shared_mem.rs
static __forceinline ULONG32
NovacacheHashBucket(ULONG32 VolumeId, ULONG64 FileId, ULONG64 BlockIdx, ULONG32 NumBuckets) {
    ULONG64 h = ((ULONG64)VolumeId << 56) ^ (FileId * 0x9E3779B97F4A7C15ULL) ^ BlockIdx;
    h ^= h >> 30;
    h *= 0xBF58476D1CE4E5B9ULL;
    h ^= h >> 27;
    h *= 0x94D049BB133111EBULL;
    h ^= h >> 31;
    return (ULONG32)(h % (ULONG64)NumBuckets);
}

#ifndef NOVACACHE_TAG
#define NOVACACHE_TAG 'CvoN'
#endif

// Dynamically use the block size provided by the user-mode service
#define CACHE_BLOCK_SIZE (gSharedMemHeader->BlockSize)

VOID NovacacheWriteToSharedRing(ULONG32 VolumeId, ULONG64 Offset, ULONG32 Length, ULONG32 Flags, ULONG64 PreOpTick, ULONG64 PostOpTick, PVOID FileObject, ULONG32 StreamEpoch, PVOID Data);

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
FLT_PREOP_CALLBACK_STATUS NovacachePreOperationSectionSync(PFLT_CALLBACK_DATA Data, PCFLT_RELATED_OBJECTS FltObjects, PVOID *CompletionContext);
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
    volatile LONG StreamEpoch;
    volatile LONGLONG CachedEof;
    volatile LONG EofValid;
} NOVACACHE_STREAM_CONTEXT, *PNOVACACHE_STREAM_CONTEXT;

static __forceinline VOID
NovacacheTouchDirEntry(
    _Inout_ PCACHE_DIRECTORY_ENTRY Entry
    )
{
    LONG cur = InterlockedCompareExchange((volatile LONG *)&Entry->Valid, 0, 0);
    if (cur & CACHE_DIR_VALID_BIT) {
        ULONG32 freq = CACHE_DIR_GET_FREQ(cur);
        if (freq < 3) {
            LONG next = (cur & ~CACHE_DIR_FREQ_MASK) | ((LONG)(freq + 1) << CACHE_DIR_FREQ_SHIFT);
            InterlockedCompareExchange((volatile LONG *)&Entry->Valid, next, cur);
        }
    }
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

static UCHAR
NovacacheClassifyFile(
    _In_ PCUNICODE_STRING FullPath,
    _In_ PCUNICODE_STRING Extension,
    _In_ LONGLONG FileSize
    )
{
    static const PCWSTR kBypassExts[] = {
        L"tmp", L"temp", L"crdownload", L"part", L"log", L"etl", L"dmp",
        L"!qb", L"bc!", L"utpart", L"aria2", L"download"
    };
    static const PCWSTR kBypassPaths[] = {
        L"\\media cache\\", L"\\cachestorage\\", L"\\temp\\", L"\\inetcache\\",
        L"\\$recycle.bin\\"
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

    /* Priority 1: Bypass L2 (checked first so .tmp/.log/large media never match other classes) */
    for (ULONG i = 0; i < ARRAYSIZE(kBypassExts); i++) {
        if (NovacacheUnicodeEqualsI(Extension, kBypassExts[i])) {
            return IO_CLASS_BYPASS_L2;
        }
    }
    for (ULONG i = 0; i < ARRAYSIZE(kBypassPaths); i++) {
        if (NovacacheUnicodeContainsI(FullPath, kBypassPaths[i])) {
            return IO_CLASS_BYPASS_L2;
        }
    }
    if (FileSize >= (50LL * 1024 * 1024)) {
        for (ULONG i = 0; i < ARRAYSIZE(kLargeMediaExts); i++) {
            if (NovacacheUnicodeEqualsI(Extension, kLargeMediaExts[i])) {
                return IO_CLASS_BYPASS_L2;
            }
        }
    }

    /* Priority 1.5: Browser HTTP cache uses Reject-First (Normal) so 1-shot assets stay out
     * while hot repeated JS/CSS/fonts/icons enter L2 on 2nd access. */
    for (ULONG i = 0; i < ARRAYSIZE(kBrowserHttpCachePaths); i++) {
        if (NovacacheUnicodeContainsI(FullPath, kBrowserHttpCachePaths[i])) {
            return IO_CLASS_NORMAL;
        }
    }

    /* Priority 2: Game assets and shader caches */
    for (ULONG i = 0; i < ARRAYSIZE(kGamePaths); i++) {
        if (NovacacheUnicodeContainsI(FullPath, kGamePaths[i])) {
            return IO_CLASS_GAME_AND_SHADER;
        }
    }
    for (ULONG i = 0; i < ARRAYSIZE(kGameExts); i++) {
        if (NovacacheUnicodeEqualsI(Extension, kGameExts[i])) {
            return IO_CLASS_GAME_AND_SHADER;
        }
    }

    /* Priority 3: Executable code extensions before browser/meta path rules */
    for (ULONG i = 0; i < ARRAYSIZE(kSysCodeExts); i++) {
        if (NovacacheUnicodeEqualsI(Extension, kSysCodeExts[i])) {
            return IO_CLASS_SYSTEM_CODE;
        }
    }

    /* Priority 3.5: Small random metadata / databases / fonts / browser profiles */
    for (ULONG i = 0; i < ARRAYSIZE(kMetaExts); i++) {
        if (NovacacheUnicodeEqualsI(Extension, kMetaExts[i])) {
            return IO_CLASS_SMALL_RANDOM_META;
        }
    }
    if (FileSize <= (64LL * 1024 * 1024)) {
        for (ULONG i = 0; i < ARRAYSIZE(kBrowserMetaPaths); i++) {
            if (NovacacheUnicodeContainsI(FullPath, kBrowserMetaPaths[i])) {
                return IO_CLASS_SMALL_RANDOM_META;
            }
        }
    }

    /* Priority 4: System & Program Files paths */
    for (ULONG i = 0; i < ARRAYSIZE(kSysCodePaths); i++) {
        if (NovacacheUnicodeContainsI(FullPath, kSysCodePaths[i])) {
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
            *StreamEpoch = (ULONG32)InterlockedCompareExchange(&streamCtx->StreamEpoch, 0, 0);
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
        for (ULONG32 m = 0; m < matchLen; m++) {
            op[m] = matchSrc[m];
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
        slot->IoStatus = Irp->IoStatus;
        if (InterlockedDecrement(&slot->Batch->Remaining) == 0) {
            KeSetEvent(&slot->Batch->DoneEvent, IO_NO_INCREMENT, FALSE);
        }
    }
    return STATUS_MORE_PROCESSING_REQUIRED;
}

static VOID
NovacacheGetStreamMeta(
    _In_ PFLT_INSTANCE Instance,
    _In_ PFILE_OBJECT FileObject,
    _Out_ PULONG32 StreamEpoch,
    _Out_ PUCHAR IoClass
    )
{
    *StreamEpoch = 0;
    *IoClass = IO_CLASS_NORMAL;
    PNOVACACHE_STREAM_CONTEXT streamCtx = NULL;
    if (NT_SUCCESS(FltGetStreamContext(Instance, FileObject, (PFLT_CONTEXT *)&streamCtx)) && streamCtx != NULL) {
        *StreamEpoch = (ULONG32)InterlockedCompareExchange(&streamCtx->StreamEpoch, 0, 0);
        *IoClass = streamCtx->IoClass;
        FltReleaseContext(streamCtx);
    }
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
        if (InterlockedCompareExchange(&streamCtx->EofValid, 0, 0) != 0) {
            for (;;) {
                LONGLONG cur = InterlockedCompareExchange64(&streamCtx->CachedEof, 0, 0);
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
        *EofValid = (InterlockedCompareExchange(&streamCtx->EofValid, 0, 0) != 0);
        *CachedEof = *EofValid ? InterlockedCompareExchange64(&streamCtx->CachedEof, 0, 0) : 0;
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
    { IRP_MJ_ACQUIRE_FOR_SECTION_SYNCHRONIZATION,
      0,
      NovacachePreOperationSectionSync,
      NULL },
    { IRP_MJ_SET_INFORMATION,
      0,
      NovacachePreOperationSetInfo,
      NULL },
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

BOOLEAN NovacacheIsCacheableFileObject(PCFLT_RELATED_OBJECTS FltObjects) {
    if (FltObjects->FileObject == NULL) return FALSE;

    PFILE_OBJECT fo = FltObjects->FileObject;

    if (FlagOn(fo->Flags, FO_VOLUME_OPEN | FO_DIRECT_DEVICE_OPEN)) {
        return FALSE;
    }

    // Prevent self-recursion on any attached L2 cache backing file (race-free cached FsContext)
    if (fo->FsContext != NULL) {
        for (ULONG32 bi = 0; bi < NOVACACHE_MAX_L2_BACKENDS; bi++) {
            PVOID l2Fs = InterlockedCompareExchangePointer(&gL2Backends[bi].FsContext, NULL, NULL);
            if (l2Fs != NULL && fo->FsContext == l2Fs) {
                return FALSE;
            }
        }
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

NTSTATUS DriverEntry(PDRIVER_OBJECT DriverObject, PUNICODE_STRING RegistryPath) {
    UNREFERENCED_PARAMETER(RegistryPath);
    NTSTATUS status;

    ExInitializeDriverRuntime(DrvRtPoolNxOptIn);
    ExInitializePushLock(&gRingBufferLock);
    ExInitializePushLock(&gFileFenceLock);
    RtlZeroMemory(gFileFence, sizeof(gFileFence));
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

    status = FltRegisterFilter(DriverObject, &FilterRegistration, &gFilterHandle);
    if (!NT_SUCCESS(status)) {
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
        cur = InterlockedCompareExchange(&b->RefAndState, 0, 0);
        if ((cur & 0x80000000) == 0) {
            *OutFileObject = NULL;
            return FALSE;
        }
        if (InterlockedCompareExchange(&b->RefAndState, cur + 1, cur) == cur) {
            PFILE_OBJECT fo = (PFILE_OBJECT)InterlockedCompareExchangePointer((PVOID volatile *)&b->FileObject, NULL, NULL);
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
                    LONG v = InterlockedCompareExchange((volatile LONG *)&l2Dir[i].Valid, 0, 0);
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
    ULONG32 oldEwma = (ULONG32)InterlockedCompareExchange((volatile LONG *)&b->EwmaReadUs, 0, 0);
    ULONG32 newEwma = (oldEwma == 0) ? elapsedUs : (ULONG32)(((ULONG64)oldEwma * 7ULL + elapsedUs) / 8ULL);
    InterlockedExchange((volatile LONG *)&b->EwmaReadUs, (LONG)newEwma);

    if (elapsedUs > 15000U || newEwma > 8000U) {
        LONGLONG deadline = PostTick + (LONGLONG)(freq * 2ULL);
        InterlockedExchange64(&b->BypassUntilTick, deadline);
    } else if (elapsedUs < 4000U) {
        if (InterlockedCompareExchange64(&b->BypassUntilTick, 0, 0) != 0) {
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

    // 1. Clear active bit atomically so no new L2 I/O enters this backend
    InterlockedAnd(&b->RefAndState, 0x7FFFFFFF);
    InterlockedExchangePointer(&b->FsContext, NULL);
    b->VolumeId = 0xFFFFFFFF;
    if (TrippedByError) {
        InterlockedExchange(&b->DetachedByDriver, 1);
    }

    // 2. Drain any in-flight L2 IRPs on this backend (up to 5 seconds)
    LARGE_INTEGER start;
    KeQuerySystemTimePrecise(&start);
    BOOLEAN drained = FALSE;
    for (;;) {
        if ((InterlockedCompareExchange(&b->RefAndState, 0, 0) & 0x7FFFFFFF) == 0) {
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
    b->VolumeId = NovacacheParseDriveVolumeId(L2Path);
    b->MaxBatchChunks = 64;
    b->MaxInflight = 16;
    InterlockedExchange((volatile LONG *)&b->EwmaReadUs, 0);
    InterlockedExchange64(&b->BypassUntilTick, 0);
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
    if (InterlockedCompareExchange(&gActiveFileFences, 0, 0) == 0) {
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

    if (!cleared && InterlockedCompareExchange(&gFileFenceOverflow, 0, 0) > 0) {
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
    if (InterlockedCompareExchange(&gActiveFileFences, 0, 0) <= 0) {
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
    if (!fenced && InterlockedCompareExchange(&gFileFenceOverflow, 0, 0) > 0) {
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
                BOOLEAN eofValid = (InterlockedCompareExchange(&streamCtx->EofValid, 0, 0) != 0);
                LONGLONG cachedEof = eofValid ? InterlockedCompareExchange64(&streamCtx->CachedEof, 0, 0) : 0;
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
                streamCtx->StreamEpoch = 0;
                streamCtx->CachedEof = 0;
                streamCtx->EofValid = 0;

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

    if (!NovacacheIsCacheableFileObject(FltObjects)) {
        return FLT_POSTOP_FINISHED_PROCESSING;
    }

    // Warm up and cache the File ID, EOF, and I/O class at PASSIVE_LEVEL on file creation/open
    ULONG64 fileId = 0;
    if (NT_SUCCESS(NovacacheGetFileId(FltObjects->Instance, FltObjects->FileObject, TRUE, &fileId))) {
        LONGLONG fileSize = 0;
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
                NovacacheSetStreamEof(FltObjects->Instance, FltObjects->FileObject, fileSize, FALSE);
            }
        }

        ULONG createOptions = Data->Iopb->Parameters.Create.Options;
        PNOVACACHE_STREAM_CONTEXT streamCtx = NULL;
        if (NT_SUCCESS(FltGetStreamContext(FltObjects->Instance, FltObjects->FileObject, (PFLT_CONTEXT *)&streamCtx)) && streamCtx != NULL) {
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
            FltReleaseContext(streamCtx);
        }

        ULONG info = (ULONG)Data->IoStatus.Information;
        if (info == FILE_SUPERSEDED || info == FILE_OVERWRITTEN) {
            PNOVACACHE_INSTANCE_CONTEXT ic = NULL;
            if (NT_SUCCESS(FltGetInstanceContext(FltObjects->Instance, (PFLT_CONTEXT *)&ic)) && ic != NULL) {
                ULONG32 volId = ic->VolumeId;
                FltReleaseContext(ic);

                if (IsVolumeEnabled(volId) && AcquireSharedMemReference()) {
                    PVOID fileObject = (PVOID)fileId;
                    /* NTFS already truncated EOF to 0 before PostOp runs; fence O(1) until user-mode clears. */
                    NovacacheAddFileFence(volId, fileId);

                    ULONG32 newStreamEpoch = 0;
                    PNOVACACHE_STREAM_CONTEXT epochCtx = NULL;
                    if (NT_SUCCESS(FltGetStreamContext(FltObjects->Instance, FltObjects->FileObject, (PFLT_CONTEXT *)&epochCtx)) && epochCtx != NULL) {
                        newStreamEpoch = (ULONG32)InterlockedIncrement(&epochCtx->StreamEpoch);
                        FltReleaseContext(epochCtx);
                    }
                    InterlockedIncrement((volatile LONG *)&gSharedMemHeader->Reserved[0]);
                    UCHAR dummyData = 0;
                    NovacacheWriteToSharedRing(volId, 0, 0, SHARED_MEM_FLAG_INVALIDATE, 0, 0, fileObject, newStreamEpoch, &dummyData);

                    KdPrint(("Novacache: CREATE overwrite fenced volId=%u info=%u\n", volId, info));
                    ReleaseSharedMemReference();
                }
            }
        }
    }

    return FLT_POSTOP_FINISHED_PROCESSING;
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
        // Bypass caching for the service process itself (e.g. OpenFileById prefetcher)
        // so background prefetch reads never loop back through the ring or skew miss stats.
        PVOID svcPid = InterlockedCompareExchangePointer(&gServiceProcessId, NULL, NULL);
        if (svcPid != NULL && PsGetCurrentProcessId() == svcPid) {
            FltReleaseContext(ctx);
            return FLT_PREOP_SUCCESS_NO_CALLBACK;
        }

        if (!NovacacheIsCacheableFileObject(FltObjects)) {
            InterlockedIncrement64(&ctx->ReadOps);
            FltReleaseContext(ctx);
            return FLT_PREOP_SUCCESS_NO_CALLBACK;
        }

        // Skip paging I/O to prevent deadlocks and page faults in paging paths (shared memory is pageable)
        if (FlagOn(Data->Iopb->IrpFlags, IRP_PAGING_IO)) {
            InterlockedIncrement64(&ctx->ReadOps);
            FltReleaseContext(ctx);
            return FLT_PREOP_SUCCESS_NO_CALLBACK;
        }

        if (Data->Iopb->Parameters.Read.ByteOffset.QuadPart < 0) {
            InterlockedIncrement64(&ctx->ReadOps);
            FltReleaseContext(ctx);
            return FLT_PREOP_SUCCESS_NO_CALLBACK;
        }

        ULONG64 offset = Data->Iopb->Parameters.Read.ByteOffset.QuadPart;
        ULONG length = Data->Iopb->Parameters.Read.Length;

        // Skip caching for disabled volumes
        if (!IsVolumeEnabled(volId)) {
            InterlockedIncrement64(&ctx->ReadOps);
            FltReleaseContext(ctx);
            return FLT_PREOP_SUCCESS_NO_CALLBACK;
        }

        if (length > 0) {
            // Lock user buffer if it's a user-mode address and we don't have MDL yet, so it is safe in PostOp
            if (FLT_IS_IRP_OPERATION(Data)) {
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
            *CompletionContext = (PVOID)preOpTick.QuadPart;

            if (AcquireSharedMemReference()) {
                PSHARED_MEM_HEADER hdr = gSharedMemHeader;
                PCACHE_DIRECTORY_ENTRY dir = gCacheDirectory;
                PUCHAR cacheData = gCacheData;

                if (hdr && dir && cacheData) {
                    ULONG32 capacity = hdr->Capacity;

                    if (capacity > 0) {
                        ULONG32 numBuckets = capacity / 4;
                        PVOID fileObject = NULL;
                        ULONG64 fileId = 0;
                        LONGLONG cachedEof = 0;
                        BOOLEAN eofValid = FALSE;
                        if (!NT_SUCCESS(NovacacheGetStreamInfo(FltObjects->Instance, FltObjects->FileObject, TRUE, &fileId, &cachedEof, &eofValid))) {
                            ReleaseSharedMemReference();
                            FltReleaseContext(ctx);
                            return FLT_PREOP_SUCCESS_NO_CALLBACK;
                        }
                        fileObject = (PVOID)fileId;

                        if (numBuckets > 0) {
                            ULONG64 startChunk = offset / CACHE_BLOCK_SIZE;
                            ULONG64 endChunk = (offset + length - 1) / CACHE_BLOCK_SIZE;
                            ULONG numChunks = (ULONG)(endChunk - startChunk + 1);
                            ULONG32 chunkSlots[64];
                            BOOLEAN allChunksInL1OrL2 = (numChunks <= 64);
                            if (allChunksInL1OrL2 &&
                                InterlockedCompareExchange(&gActiveFileFences, 0, 0) > 0 &&
                                NovacacheIsFileFenced(volId, fileId)) {
                                allChunksInL1OrL2 = FALSE;
                            }
                            ULONG32 l2OnlineMask = 0;
                            if (gL2CacheDirectory != NULL && hdr->L2Capacity >= 4) {
                                for (ULONG32 bi = 0; bi < NOVACACHE_MAX_L2_BACKENDS; bi++) {
                                    LONG st = InterlockedCompareExchange(&gL2Backends[bi].RefAndState, 0, 0);
                                    if ((st & 0x80000000) == 0) {
                                        continue;
                                    }
                                    ULONG32 inflight = (ULONG32)(st & 0x7FFFFFFF);
                                    ULONG32 maxInflight = gL2Backends[bi].MaxInflight;
                                    if (maxInflight == 0) maxInflight = 16;
                                    if (inflight >= maxInflight) {
                                        continue; // Backend queue saturated — fall back to HDD seamlessly
                                    }
                                    ULONG32 maxBatch = gL2Backends[bi].MaxBatchChunks;
                                    if (maxBatch == 0) maxBatch = 64;
                                    if (numChunks > maxBatch) {
                                        continue; // Multi-chunk read too wide for slow USB backend — read HDD
                                    }
                                    LONGLONG bypassUntil = InterlockedCompareExchange64(&gL2Backends[bi].BypassUntilTick, 0, 0);
                                    if (bypassUntil != 0 && preOpTick.QuadPart < bypassUntil) {
                                        continue; // Latency circuit-breaker tripped — temporary HDD fallback
                                    }
                                    l2OnlineMask |= (1u << bi);
                                }
                            }
                            BOOLEAN l2Available = (l2OnlineMask != 0);
                            ULONG32 l2Capacity = hdr->L2Capacity;
                            PCACHE_DIRECTORY_ENTRY l2Dir = gL2CacheDirectory;
                            ULONG32 numL2Buckets = l2Capacity / 4;

                            // Single-pass 4-way L1/L2 lookup (up to 64 chunks = 4 MB per IRP)
                            if (allChunksInL1OrL2) {
                                for (ULONG i = 0; i < numChunks; i++) {
                                    ULONG64 blockIdx = startChunk + i;
                                    ULONG64 chunkOffset = blockIdx * CACHE_BLOCK_SIZE;
                                    ULONG32 bucket = NovacacheHashBucket(volId, fileId, blockIdx, numBuckets);
                                    ULONG32 l1Base = bucket * 4;

                                    ULONG64 chunkStartInRead = (chunkOffset > offset) ? (chunkOffset - offset) : 0;
                                    ULONG64 chunkDataOffset = (offset > chunkOffset) ? (offset - chunkOffset) : 0;
                                    ULONG64 copyLen = CACHE_BLOCK_SIZE - chunkDataOffset;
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
                                                ULONG32 v = (ULONG32)InterlockedCompareExchange((volatile LONG *)&l2Dir[s].Valid, 0, 0);
                                                ULONG32 bid = CACHE_DIR_GET_BACKEND(v);
                                                if (CACHE_DIR_IS_VALID(v) &&
                                                    (l2OnlineMask & (1u << bid)) != 0 &&
                                                    l2Dir[s].VolumeId == volId && l2Dir[s].FileObject == fileObject &&
                                                    l2Dir[s].Offset <= exactStart && (l2Dir[s].Offset + l2Dir[s].Length) >= (exactStart + exactLen)) {
                                                    l2HitWay = (LONG)j;
                                                    chunkSlots[i] = 0x80000000 | s;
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
                                    if (KeGetCurrentIrql() == PASSIVE_LEVEL) {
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
                                                FltReleaseContext(ctx);
                                                return FLT_PREOP_COMPLETE;
                                            }
                                            if (offset + length > eof) {
                                                length = (ULONG)(eof - offset);
                                                if (length == 0) {
                                                    Data->IoStatus.Status = STATUS_END_OF_FILE;
                                                    Data->IoStatus.Information = 0;
                                                    ReleaseSharedMemReference();
                                                    FltReleaseContext(ctx);
                                                    return FLT_PREOP_COMPLETE;
                                                }
                                                endChunk = (offset + length - 1) / CACHE_BLOCK_SIZE;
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
                            
                            if (allChunksInL1OrL2) {
                                PVOID userBuffer = NULL;
                                if (FLT_IS_IRP_OPERATION(Data)) {
                                    if (Data->Iopb->Parameters.Read.MdlAddress != NULL) {
                                        userBuffer = MmGetSystemAddressForMdlSafe(Data->Iopb->Parameters.Read.MdlAddress, NormalPagePriority | MdlMappingNoExecute);
                                    } else {
                                        PVOID rawBuffer = Data->Iopb->Parameters.Read.ReadBuffer;
                                        if (rawBuffer != NULL && (ULONG_PTR)rawBuffer >= MmUserProbeAddress) {
                                            userBuffer = rawBuffer;
                                        }
                                    }
                                } else {
                                    userBuffer = Data->Iopb->Parameters.Read.ReadBuffer;
                                }
                                
                                if (userBuffer != NULL) {
                                    BOOLEAN copySuccess = TRUE;
                                    ULONG bytesCopied = 0;
                                    ULONG numL2Chunks = 0;
                                    ULONG32 blockSize = CACHE_BLOCK_SIZE;

                                    for (ULONG i = 0; i < numChunks; i++) {
                                        if ((chunkSlots[i] & 0x80000000) != 0) {
                                            numL2Chunks++;
                                        }
                                    }

                                    // Phase 1: Copy all L1 RAM hits immediately (zero I/O)
                                    for (ULONG i = 0; i < numChunks; i++) {
                                        ULONG32 slotId = chunkSlots[i];
                                        if ((slotId & 0x80000000) != 0) {
                                            continue;
                                        }
                                        ULONG64 chunkOffset = (startChunk + i) * blockSize;
                                        ULONG32 slot = slotId;
                                        volatile ULONG64 seqBefore = dir[slot].SequenceNum;

                                        ULONG64 chunkStartInRead = (chunkOffset > offset) ? (chunkOffset - offset) : 0;
                                        ULONG64 chunkDataOffset = (offset > chunkOffset) ? (offset - chunkOffset) : 0;
                                        ULONG64 copyLen = blockSize - chunkDataOffset;
                                        if (chunkStartInRead + copyLen > length) {
                                            copyLen = length - chunkStartInRead;
                                        }

                                        ULONG64 exactStart = offset + chunkStartInRead;
                                        ULONG32 exactLen = (ULONG32)copyLen;
                                        __try {
                                            PUCHAR src = cacheData + ((ULONG64)slot * blockSize) + (exactStart % blockSize);
                                            RtlCopyMemory((PUCHAR)userBuffer + chunkStartInRead, src, (SIZE_T)copyLen);
                                            KeMemoryBarrier();
                                            volatile ULONG64 seqAfter = dir[slot].SequenceNum;
                                            if (seqBefore != seqAfter || !CACHE_DIR_IS_VALID(dir[slot].Valid) || dir[slot].VolumeId != volId || dir[slot].FileObject != fileObject ||
                                                dir[slot].Offset > exactStart || (dir[slot].Offset + dir[slot].Length) < (exactStart + exactLen)) {
                                                copySuccess = FALSE;
                                                break;
                                            }
                                            bytesCopied += (ULONG)copyLen;
                                        } __except (EXCEPTION_EXECUTE_HANDLER) {
                                            copySuccess = FALSE;
                                            break;
                                        }
                                    }

                                    // Phase 2: Serve L2 hits across heterogeneous backends (parallel async IRPs when numL2Chunks >= 2)
                                    if (copySuccess && numL2Chunks > 0) {
                                        ULONG32 failedBackendMask = 0;
                                        if (KeGetCurrentIrql() != PASSIVE_LEVEL) {
                                            copySuccess = FALSE;
                                        } else {
                                            ULONG32 streamEpoch = 0;
                                            UCHAR ioClass = IO_CLASS_NORMAL;
                                            NovacacheGetStreamMeta(FltObjects->Instance, FltObjects->FileObject, &streamEpoch, &ioClass);
                                            ULONG32 l2HitFlags = SHARED_MEM_FLAG_L2_HIT | (((ULONG32)ioClass << SHARED_MEM_IO_CLASS_SHIFT) & SHARED_MEM_IO_CLASS_MASK);

                                            if (numL2Chunks == 1) {
                                                for (ULONG i = 0; i < numChunks; i++) {
                                                    ULONG32 slotId = chunkSlots[i];
                                                    if ((slotId & 0x80000000) == 0) {
                                                        continue;
                                                    }
                                                    ULONG64 chunkOffset = (startChunk + i) * blockSize;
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
                                                    if (isComp && (compLen == 0 || compLen > blockSize)) {
                                                        isComp = FALSE;
                                                        compLen = 0;
                                                    }
                                                    ULONG32 readLen = isComp ? ((compLen + 4095) & ~4095) : blockSize;
                                                    if (readLen > blockSize) readLen = blockSize;
                                                    ULONG32 l2_slot_index = l2Dir[slot].SlotIndex;

                                                    ULONG64 chunkStartInRead = (chunkOffset > offset) ? (chunkOffset - offset) : 0;
                                                    ULONG64 chunkDataOffset = (offset > chunkOffset) ? (offset - chunkOffset) : 0;
                                                    ULONG64 copyLen = blockSize - chunkDataOffset;
                                                    if (chunkStartInRead + copyLen > length) {
                                                        copyLen = length - chunkStartInRead;
                                                    }
                                                    ULONG64 exactStart = offset + chunkStartInRead;
                                                    ULONG32 exactLen = (ULONG32)copyLen;

                                                    BOOLEAN fromLookaside = (blockSize == 65536 && gL2LookasideInitialized);
                                                    PVOID l2Buf = fromLookaside
                                                        ? ExAllocateFromNPagedLookasideList(&gL2ReadLookaside)
                                                        : ExAllocatePool2(POOL_FLAG_NON_PAGED, blockSize, NOVACACHE_TAG);
                                                    if (l2Buf == NULL) {
                                                        ReleaseL2BackendReference(backendId);
                                                        copySuccess = FALSE;
                                                        break;
                                                    }

                                                    LARGE_INTEGER blockOffset;
                                                    blockOffset.QuadPart = (LONGLONG)l2_slot_index * blockSize;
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

                                                    ULONG64 sliceOff = exactStart % blockSize;
                                                    PVOID decompBuf = NULL;
                                                    BOOLEAN decompFromLookaside = FALSE;
                                                    __try {
                                                        ULONG64 minNeeded = isComp ? compLen : (sliceOff + copyLen);
                                                        if (!NT_SUCCESS(readStatus) || ioStatus.Information < minNeeded) {
                                                            copySuccess = FALSE;
                                                        } else {
                                                            PVOID srcPayload = l2Buf;
                                                            ULONG32 payloadLen = blockSize;
                                                            if (isComp) {
                                                                decompFromLookaside = (blockSize == 65536 && gL2LookasideInitialized);
                                                                decompBuf = decompFromLookaside
                                                                    ? ExAllocateFromNPagedLookasideList(&gL2ReadLookaside)
                                                                    : ExAllocatePool2(POOL_FLAG_NON_PAGED, blockSize, NOVACACHE_TAG);
                                                                ULONG32 outSize = 0;
                                                                if (decompBuf == NULL ||
                                                                    !NT_SUCCESS(NovacacheLz4DecompressBlock((const UCHAR *)l2Buf, compLen, (UCHAR *)decompBuf, blockSize, &outSize)) ||
                                                                    outSize < sliceOff + copyLen) {
                                                                    copySuccess = FALSE;
                                                                } else {
                                                                    srcPayload = decompBuf;
                                                                    payloadLen = outSize;
                                                                }
                                                            }
                                                            if (copySuccess) {
                                                                RtlCopyMemory((PUCHAR)userBuffer + chunkStartInRead, (PUCHAR)srcPayload + sliceOff, (SIZE_T)copyLen);
                                                                KeMemoryBarrier();
                                                                volatile ULONG64 seqAfter = l2Dir[slot].SequenceNum;
                                                                if (seqBefore != seqAfter || !CACHE_DIR_IS_VALID(l2Dir[slot].Valid) || l2Dir[slot].VolumeId != volId || l2Dir[slot].FileObject != fileObject ||
                                                                    l2Dir[slot].Offset > exactStart || (l2Dir[slot].Offset + l2Dir[slot].Length) < (exactStart + exactLen)) {
                                                                    copySuccess = FALSE;
                                                                } else {
                                                                    bytesCopied += (ULONG)copyLen;
                                                                    if (CACHE_DIR_GET_FREQ(l2Dir[slot].Valid) == 0 && payloadLen == blockSize && l2Dir[slot].Offset == chunkOffset && l2Dir[slot].Length == blockSize) {
                                                                        NovacacheWriteToSharedRing(volId, chunkOffset, blockSize, l2HitFlags, 0, 0, fileObject, streamEpoch, srcPayload);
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
                                                while (copySuccess && chunkIdx < numChunks) {
                                                    ULONG batchCount = 0;
                                                    ULONG batchChunkIndices[NOVACACHE_MAX_ASYNC_L2_BATCH];
                                                    while (chunkIdx < numChunks && batchCount < NOVACACHE_MAX_ASYNC_L2_BATCH) {
                                                        if ((chunkSlots[chunkIdx] & 0x80000000) != 0) {
                                                            batchChunkIndices[batchCount++] = chunkIdx;
                                                        }
                                                        chunkIdx++;
                                                    }
                                                    if (batchCount == 0) {
                                                        break;
                                                    }

                                                    PNOVACACHE_L2_ASYNC_SLOT slots = (PNOVACACHE_L2_ASYNC_SLOT)ExAllocatePool2(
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
                                                        ULONG32 s = chunkSlots[ci] & ~0x80000000;
                                                        ULONG64 chunkOffset = (startChunk + ci) * blockSize;
                                                        ULONG64 chunkStartInRead = (chunkOffset > offset) ? (chunkOffset - offset) : 0;
                                                        ULONG64 chunkDataOffset = (offset > chunkOffset) ? (offset - chunkOffset) : 0;
                                                        ULONG64 copyLen = blockSize - chunkDataOffset;
                                                        if (chunkStartInRead + copyLen > length) {
                                                            copyLen = length - chunkStartInRead;
                                                        }

                                                        slots[b].Batch = &batch;
                                                        slots[b].L2DirSlot = s;
                                                        slots[b].SeqBefore = l2Dir[s].SequenceNum;
                                                        slots[b].ChunkOffset = chunkOffset;
                                                        slots[b].ExactStart = offset + chunkStartInRead;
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
                                                        if (isComp && (compLen == 0 || compLen > blockSize)) {
                                                            isComp = FALSE;
                                                            compLen = 0;
                                                        }
                                                        ULONG32 readLen = isComp ? ((compLen + 4095) & ~4095) : blockSize;
                                                        if (readLen > blockSize) readLen = blockSize;
                                                        slots[b].IsCompressed = isComp;
                                                        slots[b].CompLen = compLen;
                                                        slots[b].ReadLen = readLen;
                                                        ULONG32 l2_slot_index = l2Dir[s].SlotIndex;

                                                        BOOLEAN fromLookaside = (blockSize == 65536 && gL2LookasideInitialized);
                                                        PVOID l2Buf = fromLookaside
                                                            ? ExAllocateFromNPagedLookasideList(&gL2ReadLookaside)
                                                            : ExAllocatePool2(POOL_FLAG_NON_PAGED, blockSize, NOVACACHE_TAG);
                                                        if (l2Buf == NULL) {
                                                            copySuccess = FALSE;
                                                            break;
                                                        }
                                                        slots[b].Buffer = l2Buf;
                                                        slots[b].FromLookaside = fromLookaside;

                                                        if ((targetDev->Flags & DO_BUFFERED_IO) != 0) {
                                                            LARGE_INTEGER blockOffset;
                                                            blockOffset.QuadPart = (LONGLONG)l2_slot_index * blockSize;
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
                                                            NTSTATUS sSt = IoCallDriver(targetDev, syncIrp);
                                                            if (sSt == STATUS_PENDING) {
                                                                KeWaitForSingleObject(&syncEv, Executive, KernelMode, FALSE, NULL);
                                                            } else if (!NT_SUCCESS(sSt)) {
                                                                slots[b].IoStatus.Status = sSt;
                                                            }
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
                                                        irpSp->Parameters.Read.ByteOffset.QuadPart = (LONGLONG)l2_slot_index * blockSize;

                                                        IoSetCompletionRoutine(irp, NovacacheL2AsyncReadCompletion, &slots[b], TRUE, TRUE, TRUE);
                                                        InterlockedIncrement(&batch.Remaining);
                                                        slots[b].Dispatched = TRUE;
                                                        (VOID)IoCallDriver(targetDev, irp);
                                                    }

                                                    if (InterlockedDecrement(&batch.Remaining) > 0) {
                                                        KeWaitForSingleObject(&batch.DoneEvent, Executive, KernelMode, FALSE, NULL);
                                                    }
                                                    LARGE_INTEGER l2BatchPostTick = KeQueryPerformanceCounter(NULL);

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
                                                                NovacacheRecordL2ReadLatency(slots[b].BackendId, l2BatchPreTick.QuadPart, l2BatchPostTick.QuadPart);
                                                            } else if (NovacacheIsL2DeviceError(slots[b].IoStatus.Status)) {
                                                                failedBackendMask |= (1u << slots[b].BackendId);
                                                            }
                                                        }

                                                        if (copySuccess && slots[b].Dispatched) {
                                                            ULONG64 sliceOff = slots[b].ExactStart % blockSize;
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
                                                                    ULONG32 payloadLen = blockSize;
                                                                    if (isComp) {
                                                                        decompFromLookaside = (blockSize == 65536 && gL2LookasideInitialized);
                                                                        decompBuf = decompFromLookaside
                                                                            ? ExAllocateFromNPagedLookasideList(&gL2ReadLookaside)
                                                                            : ExAllocatePool2(POOL_FLAG_NON_PAGED, blockSize, NOVACACHE_TAG);
                                                                        ULONG32 outSize = 0;
                                                                        if (decompBuf == NULL ||
                                                                            !NT_SUCCESS(NovacacheLz4DecompressBlock((const UCHAR *)slots[b].Buffer, compLen, (UCHAR *)decompBuf, blockSize, &outSize)) ||
                                                                            outSize < sliceOff + slots[b].CopyLen) {
                                                                            copySuccess = FALSE;
                                                                        } else {
                                                                            srcPayload = decompBuf;
                                                                            payloadLen = outSize;
                                                                        }
                                                                    }
                                                                    if (copySuccess) {
                                                                        RtlCopyMemory((PUCHAR)userBuffer + slots[b].ChunkStartInRead, (PUCHAR)srcPayload + sliceOff, (SIZE_T)slots[b].CopyLen);
                                                                        KeMemoryBarrier();
                                                                        volatile ULONG64 seqAfter = l2Dir[s].SequenceNum;
                                                                        if (slots[b].SeqBefore != seqAfter || !CACHE_DIR_IS_VALID(l2Dir[s].Valid) || l2Dir[s].VolumeId != volId || l2Dir[s].FileObject != fileObject ||
                                                                            l2Dir[s].Offset > slots[b].ExactStart || (l2Dir[s].Offset + l2Dir[s].Length) < (slots[b].ExactStart + exactLen)) {
                                                                            copySuccess = FALSE;
                                                                        } else {
                                                                            bytesCopied += exactLen;
                                                                            if (CACHE_DIR_GET_FREQ(l2Dir[s].Valid) == 0 && payloadLen == blockSize && l2Dir[s].Offset == slots[b].ChunkOffset && l2Dir[s].Length == blockSize) {
                                                                                NovacacheWriteToSharedRing(volId, slots[b].ChunkOffset, blockSize, l2HitFlags, 0, 0, fileObject, streamEpoch, srcPayload);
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

                                                    ExFreePoolWithTag(slots, NOVACACHE_TAG);
                                                }
                                            }
                                        }

                                        if (failedBackendMask != 0) {
                                            // All backend refs are released above; atomically trip only the faulted backends.
                                            for (ULONG32 bi = 0; bi < NOVACACHE_MAX_L2_BACKENDS; bi++) {
                                                if ((failedBackendMask & (1u << bi)) != 0) {
                                                    InterlockedAnd(&gL2Backends[bi].RefAndState, 0x7FFFFFFF);
                                                    InterlockedExchange(&gL2Backends[bi].DetachedByDriver, 1);
                                                    KdPrint(("Novacache: L2 backend %lu device error during read — isolated backend\n", bi));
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
                                        if (FlagOn(FltObjects->FileObject->Flags, FO_SYNCHRONOUS_IO) &&
                                            !FlagOn(Data->Iopb->IrpFlags, IRP_PAGING_IO)) {
                                            FltObjects->FileObject->CurrentByteOffset.QuadPart = (LONGLONG)(offset + length);
                                        }
                                        InterlockedAdd64(&gSharedMemHeader->CachedHits, numChunks);
                                        Data->IoStatus.Status = STATUS_SUCCESS;
                                        Data->IoStatus.Information = length;

                                        FltReleaseContext(ctx);
                                        ReleaseSharedMemReference();
                                        return FLT_PREOP_COMPLETE;
                                    }
                                }
                            }
                        }
                    }
                }
                ReleaseSharedMemReference();
            }

            InterlockedIncrement64(&ctx->ReadOps);
            FltReleaseContext(ctx);

            return FLT_PREOP_SUCCESS_WITH_CALLBACK;
        }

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
    if (Flags & FLTFL_POST_OPERATION_DRAINING) {
        return FLT_POSTOP_FINISHED_PROCESSING;
    }

    if (!NT_SUCCESS(Data->IoStatus.Status) || Data->IoStatus.Information == 0) {
        return FLT_POSTOP_FINISHED_PROCESSING;
    }

    if (!NovacacheIsCacheableFileObject(FltObjects)) {
        return FLT_POSTOP_FINISHED_PROCESSING;
    }

    if (Data->Iopb->MajorFunction == IRP_MJ_READ) {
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
            return FLT_POSTOP_FINISHED_PROCESSING;
        } else {
            return NovacacheSafePostOperationReadWrite(Data, FltObjects, CompletionContext, Flags);
        }
    }

    return FLT_POSTOP_FINISHED_PROCESSING;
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

    if (!NT_SUCCESS(Data->IoStatus.Status) || Data->IoStatus.Information == 0) {
        return FLT_POSTOP_FINISHED_PROCESSING;
    }

    PVOID fileObject = NULL;
    ULONG64 fileId = 0;
    if (Data->Iopb->TargetFileObject == NULL) {
        return FLT_POSTOP_FINISHED_PROCESSING;
    }
    UCHAR ioClass = IO_CLASS_NORMAL;
    ULONG32 streamEpoch = 0;
    if (!NT_SUCCESS(NovacacheGetFileIdAndClass(Data->Iopb->TargetInstance, Data->Iopb->TargetFileObject, TRUE, &fileId, &ioClass, &streamEpoch))) {
        return FLT_POSTOP_FINISHED_PROCESSING;
    }
    fileObject = (PVOID)fileId;

    PNOVACACHE_INSTANCE_CONTEXT ctx = NULL;
    NTSTATUS ctxStatus = FltGetInstanceContext(Data->Iopb->TargetInstance, (PFLT_CONTEXT *)&ctx);
    ULONG32 volId = 0;
    if (NT_SUCCESS(ctxStatus) && ctx != NULL) {
        volId = ctx->VolumeId;
        FltReleaseContext(ctx);
    }

    if (!IsVolumeEnabled(volId)) {
        return FLT_POSTOP_FINISHED_PROCESSING;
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
                // User-mode buffers are dangerous here because PostOp can run in an arbitrary thread context (e.g. System process).
                if ((ULONG_PTR)rawBuffer >= MmUserProbeAddress) {
                    buffer = rawBuffer;
                }
            }
        }

        if (buffer != NULL) {
            if (Data->Iopb->Parameters.Read.ByteOffset.QuadPart < 0) {
                ReleaseSharedMemReference();
                return FLT_POSTOP_FINISHED_PROCESSING;
            }

            ULONG64 offset = Data->Iopb->Parameters.Read.ByteOffset.QuadPart;

            if (CompletionContext != NULL && length > 0) {
                LARGE_INTEGER perfFreq;
                LARGE_INTEGER postOpTick = KeQueryPerformanceCounter(&perfFreq);

                ULONG64 startChunk = offset / CACHE_BLOCK_SIZE;
                ULONG64 endChunk = (offset + length - 1) / CACHE_BLOCK_SIZE;
                ULONG numChunks = (ULONG)(endChunk - startChunk + 1);

                /* Zero-overhead cold-miss ring backpressure fast-skip: never stall or memcpy
                 * under read bursts when the ring is near capacity. */
                {
                    ULONG64 ringUsed = gSharedMemHeader->Head - gSharedMemHeader->Tail;
                    ULONG32 ringCap = gSharedMemHeader->RingCapacity;
                    if (ringCap <= 128 || ringUsed + numChunks + 64 >= (ULONG64)ringCap) {
                        ReleaseSharedMemReference();
                        return FLT_POSTOP_FINISHED_PROCESSING;
                    }
                }

                for (ULONG i = 0; i < numChunks; i++) {
                    ULONG64 chunkOffset = (startChunk + i) * CACHE_BLOCK_SIZE;
                    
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
                                    ULONG32 bucket = NovacacheHashBucket(volId, fileId, chunkOffset / CACHE_BLOCK_SIZE, numBuckets);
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
                                NovacacheWriteToSharedRing(volId, offset + chunkStartInRead, (ULONG32)copyLen, ringFlags,
                                                           (ULONG64)CompletionContext, postOpTick.QuadPart, 
                                                           fileObject, streamEpoch, (PUCHAR)buffer + chunkStartInRead);
                                InterlockedIncrement64(&gSharedMemHeader->CachedReadsTotal);
                            } __except (EXCEPTION_EXECUTE_HANDLER) {
                                KdPrint(("Novacache: Exception in PostOp ring write: 0x%08x\n", GetExceptionCode()));
                            }
                        }
                    }
                }
            }
        }
        ReleaseSharedMemReference();
    }

    return FLT_POSTOP_FINISHED_PROCESSING;
}

/*-------------------------------------------------
   Helper – collect stats from a given instance context
-------------------------------------------------*/
NTSTATUS
NovacacheGetStats(
    _In_ PNOVACACHE_INSTANCE_CONTEXT InstanceCtx,
    _Out_ PNOVACACHE_STATS Stats
    )
{
    if (!InstanceCtx || !Stats)
        return STATUS_INVALID_PARAMETER;

    Stats->ReadOperations  = InstanceCtx->ReadOps;
    Stats->WriteOperations = InstanceCtx->WriteOps;
    return STATUS_SUCCESS;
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
    gSharedMemHeader->CachedHits = 0;
    gSharedMemHeader->CachedReadsTotal = 0;
    gSharedMemHeader->CachedWritesTotal = 0;
    gSharedMemHeader->DirtyCount = 0;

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

    // Reset any stale file fences from previous sessions before enabling accesses
    NovacacheResetAllFileFences();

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
                        LONG stRef = InterlockedCompareExchange(&gL2Backends[bi].RefAndState, 0, 0);
                        LONG tripped = InterlockedCompareExchange(&gL2Backends[bi].DetachedByDriver, 0, 0);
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
                        LONG stRef = InterlockedCompareExchange(&gL2Backends[bi].RefAndState, 0, 0);
                        LONG tripped = InterlockedCompareExchange(&gL2Backends[bi].DetachedByDriver, 0, 0);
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

    status = FltGetInstanceContext(FltObjects->Instance,
                                   (PFLT_CONTEXT *)&ctx);
    if (!NT_SUCCESS(status) || ctx == NULL) {
        return FLT_PREOP_SUCCESS_NO_CALLBACK;
    }

    if (!NovacacheIsCacheableFileObject(FltObjects)) {
        InterlockedIncrement64(&ctx->WriteOps);
        FltReleaseContext(ctx);
        return FLT_PREOP_SUCCESS_NO_CALLBACK;
    }

    // For paging writes, we must invalidate the cache entries in the written range to prevent cache incoherency!
    if (FlagOn(Data->Iopb->IrpFlags, IRP_PAGING_IO)) {
        InterlockedIncrement64(&ctx->WriteOps);
        ULONG32 volId = ctx->VolumeId;
        ULONG64 offset = Data->Iopb->Parameters.Write.ByteOffset.QuadPart;
        ULONG length = Data->Iopb->Parameters.Write.Length;

        if (length > 0 && AcquireSharedMemReference()) {
            ULONG32 capacity = gSharedMemHeader->Capacity;
            PCACHE_DIRECTORY_ENTRY dir = gCacheDirectory;
            if (capacity > 0 && dir != NULL) {
                ULONG32 numBuckets = capacity / 4;
                ULONG64 startChunk = offset / CACHE_BLOCK_SIZE;
                ULONG64 endChunk = (offset + length - 1) / CACHE_BLOCK_SIZE;
                ULONG numChunks = (ULONG)(endChunk - startChunk + 1);

                ULONG64 fileId = 0;
                // QueryIfMissing = FALSE to avoid deadlocks at paging IRQL
                if (NT_SUCCESS(NovacacheGetFileId(FltObjects->Instance, FltObjects->FileObject, FALSE, &fileId))) {
                    PVOID fileObject = (PVOID)fileId;
                    InterlockedIncrement((volatile LONG *)&gSharedMemHeader->Reserved[0]);

                    if (numBuckets > 0) {
                        for (ULONG i = 0; i < numChunks; i++) {
                            ULONG64 chunkOffset = (startChunk + i) * CACHE_BLOCK_SIZE;
                            ULONG32 bucket = NovacacheHashBucket(volId, fileId, chunkOffset / CACHE_BLOCK_SIZE, numBuckets);
                            for (ULONG w = 0; w < 4; w++) {
                                ULONG32 si = bucket * 4 + w;
                                if (si < capacity && CACHE_DIR_IS_VALID(dir[si].Valid) &&
                                    dir[si].VolumeId == volId &&
                                    (dir[si].Offset / CACHE_BLOCK_SIZE) == (chunkOffset / CACHE_BLOCK_SIZE) &&
                                    dir[si].FileObject == fileObject)
                                {
                                    InterlockedExchange((LONG *)&dir[si].Valid, 0);
                                }
                            }
                        }
                    }

                    // Also invalidate dynamic L2 cache entries matching this chunk range
                    ULONG32 l2Capacity = gSharedMemHeader->L2Capacity;
                    PCACHE_DIRECTORY_ENTRY l2Dir = gL2CacheDirectory;
                    if (l2Capacity > 0 && l2Dir != NULL) {
                        ULONG32 numL2Buckets = l2Capacity / 4;
                        if (numL2Buckets > 0) {
                            for (ULONG i = 0; i < numChunks; i++) {
                                ULONG64 chunkOffset = (startChunk + i) * CACHE_BLOCK_SIZE;
                                ULONG32 l2Bucket = NovacacheHashBucket(volId, fileId, chunkOffset / CACHE_BLOCK_SIZE, numL2Buckets);
                                for (ULONG j = 0; j < 4; j++) {
                                    ULONG32 s = l2Bucket * 4 + j;
                                    if (s < l2Capacity && CACHE_DIR_IS_VALID(l2Dir[s].Valid) &&
                                        l2Dir[s].VolumeId == volId &&
                                        (l2Dir[s].Offset / CACHE_BLOCK_SIZE) == (chunkOffset / CACHE_BLOCK_SIZE) &&
                                        l2Dir[s].FileObject == fileObject)
                                    {
                                        InterlockedExchange((LONG *)&l2Dir[s].Valid, 0);
                                    }
                                }
                            }
                        }
                    }
                }
            }
            ReleaseSharedMemReference();
        }

        FltReleaseContext(ctx);
        return FLT_PREOP_SUCCESS_NO_CALLBACK;
    }

    ULONG32 volId = ctx->VolumeId;

    // Skip caching for disabled volumes
    if (!IsVolumeEnabled(volId)) {
        InterlockedIncrement64(&ctx->WriteOps);
        FltReleaseContext(ctx);
        return FLT_PREOP_SUCCESS_NO_CALLBACK;
    }

    // Lock user buffer if it's user-mode and we don't have MDL yet, so it is safe in PostOp
    ULONG length = Data->Iopb->Parameters.Write.Length;
    if (length > 0 && FLT_IS_IRP_OPERATION(Data)) {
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

    LARGE_INTEGER perfFreq;
    LARGE_INTEGER now = KeQueryPerformanceCounter(&perfFreq);

    *CompletionContext = (PVOID)now.QuadPart;
    return FLT_PREOP_SUCCESS_WITH_CALLBACK;
}

/*-------------------------------------------------
   Post-operation callback for IRP_MJ_WRITE
   After disk write succeeds, write-allocate to L1 cache
   and push to ring. Uses WRITE_BACK flag when write-back
   mode is enabled (dirty tracking), WRITE_THROUGH otherwise.
-------------------------------------------------*/
FLT_POSTOP_CALLBACK_STATUS
NovacachePostOperationWrite(
    _Inout_ PFLT_CALLBACK_DATA Data,
    _In_ PCFLT_RELATED_OBJECTS FltObjects,
    _In_ PVOID CompletionContext,
    _In_ FLT_POST_OPERATION_FLAGS Flags
    )
{
    if (Flags & FLTFL_POST_OPERATION_DRAINING) {
        return FLT_POSTOP_FINISHED_PROCESSING;
    }

    if (!NT_SUCCESS(Data->IoStatus.Status) || Data->IoStatus.Information == 0) {
        return FLT_POSTOP_FINISHED_PROCESSING;
    }

    if (!NovacacheIsCacheableFileObject(FltObjects)) {
        return FLT_POSTOP_FINISHED_PROCESSING;
    }

    if (Data->Iopb->MajorFunction == IRP_MJ_WRITE) {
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
            return FLT_POSTOP_FINISHED_PROCESSING;
        } else {
            return NovacacheSafePostOperationWrite(Data, FltObjects, CompletionContext, Flags);
        }
    }

    return FLT_POSTOP_FINISHED_PROCESSING;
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

    if (!NT_SUCCESS(Data->IoStatus.Status) || Data->IoStatus.Information == 0) {
        return FLT_POSTOP_FINISHED_PROCESSING;
    }

    PVOID fileObject = NULL;
    ULONG64 fileId = 0;
    if (Data->Iopb->TargetFileObject == NULL) {
        return FLT_POSTOP_FINISHED_PROCESSING;
    }
    UCHAR ioClass = IO_CLASS_NORMAL;
    ULONG32 streamEpoch = 0;
    if (!NT_SUCCESS(NovacacheGetFileIdAndClass(Data->Iopb->TargetInstance, Data->Iopb->TargetFileObject, TRUE, &fileId, &ioClass, &streamEpoch))) {
        return FLT_POSTOP_FINISHED_PROCESSING;
    }
    fileObject = (PVOID)fileId;

    PNOVACACHE_INSTANCE_CONTEXT ctx = NULL;
    NTSTATUS ctxStatus = FltGetInstanceContext(Data->Iopb->TargetInstance, (PFLT_CONTEXT *)&ctx);
    ULONG32 volId = 0;
    if (NT_SUCCESS(ctxStatus) && ctx != NULL) {
        volId = ctx->VolumeId;
        FltReleaseContext(ctx);
    }

    if (!IsVolumeEnabled(volId)) {
        return FLT_POSTOP_FINISHED_PROCESSING;
    }

    if (AcquireSharedMemReference()) {
        PVOID buffer = NULL;
        ULONG length = (ULONG)Data->IoStatus.Information;
        BOOLEAN writeBackEnabled = (gSharedMemHeader->WriteBackEnabled != 0);

        if (Data->Iopb->Parameters.Write.MdlAddress != NULL) {
            buffer = MmGetSystemAddressForMdlSafe(Data->Iopb->Parameters.Write.MdlAddress, NormalPagePriority | MdlMappingNoExecute);
        } else {
            PVOID rawBuffer = Data->Iopb->Parameters.Write.WriteBuffer;
            if (!FLT_IS_IRP_OPERATION(Data)) {
                // FastIo runs in original thread context; safe inside __try
                buffer = rawBuffer;
            } else if (rawBuffer != NULL && (ULONG_PTR)rawBuffer >= MmUserProbeAddress) {
                buffer = rawBuffer;
            }
        }

        if (length > 0) {
            ULONG64 offset = Data->Iopb->Parameters.Write.ByteOffset.QuadPart;
            if ((LONGLONG)offset >= 0) {
                NovacacheSetStreamEof(Data->Iopb->TargetInstance, Data->Iopb->TargetFileObject, (LONGLONG)(offset + length), TRUE);
            }
            ULONG64 startChunk = offset / CACHE_BLOCK_SIZE;
            ULONG64 endChunk = (offset + length - 1) / CACHE_BLOCK_SIZE;
            ULONG numChunks = (ULONG)(endChunk - startChunk + 1);
            UCHAR dummyData = 0;

            for (ULONG i = 0; i < numChunks; i++) {
                ULONG64 chunkOffset = (startChunk + i) * CACHE_BLOCK_SIZE;
                
                ULONG64 chunkStartInWrite = 0;
                if (chunkOffset > offset) {
                    chunkStartInWrite = chunkOffset - offset;
                }
                
                ULONG64 chunkDataOffset = 0;
                if (offset > chunkOffset) {
                    chunkDataOffset = offset - chunkOffset;
                }
                
                ULONG64 copyLen = CACHE_BLOCK_SIZE - chunkDataOffset;
                if (chunkStartInWrite + copyLen > length) {
                    copyLen = length - chunkStartInWrite;
                }

                if (copyLen > 0) {
                    // Update L1 cache in shared memory if chunk is block-aligned AND we have valid buffer
                    if (buffer != NULL && copyLen == CACHE_BLOCK_SIZE && chunkDataOffset == 0) {
                        PCACHE_DIRECTORY_ENTRY dir = gCacheDirectory;
                        PUCHAR cacheData = gCacheData;
                        ULONG32 capacity = gSharedMemHeader->Capacity;
                        if (dir && cacheData && capacity > 0) {
                            ULONG32 numBuckets = capacity / 4;
                            if (numBuckets > 0) {
                                ULONG32 bucket = NovacacheHashBucket(volId, fileId, chunkOffset / CACHE_BLOCK_SIZE, numBuckets);
                                ULONG32 l1Base = bucket * 4;
                                ULONG32 targetSlot = l1Base;
                                BOOLEAN foundSlot = FALSE;
                                ULONG32 minFreq = 0xFFFFFFFF;
                                ULONG64 minSeq = 0xFFFFFFFFFFFFFFFFULL;

                                for (ULONG32 w = 0; w < 4; w++) {
                                    ULONG32 si = l1Base + w;
                                    if (si < capacity) {
                                        ULONG32 v = dir[si].Valid;
                                        if (CACHE_DIR_IS_VALID(v) &&
                                            dir[si].VolumeId == volId &&
                                            dir[si].Offset == chunkOffset &&
                                            dir[si].FileObject == fileObject)
                                        {
                                            targetSlot = si;
                                            foundSlot = TRUE;
                                            break;
                                        }
                                        if (!CACHE_DIR_IS_VALID(v)) {
                                            targetSlot = si;
                                            foundSlot = TRUE;
                                        } else if (!foundSlot) {
                                            ULONG32 freq = CACHE_DIR_GET_FREQ(v);
                                            ULONG64 seq = dir[si].SequenceNum;
                                            if (freq < minFreq || (freq == minFreq && seq < minSeq)) {
                                                minFreq = freq;
                                                minSeq = seq;
                                                targetSlot = si;
                                            }
                                        }
                                    }
                                }

                                PUCHAR slotPtr = cacheData + ((ULONG64)targetSlot * CACHE_BLOCK_SIZE);

                                __try {
                                    InterlockedExchange((LONG *)&dir[targetSlot].Valid, 0);
                                    InterlockedIncrement64((volatile LONG64 *)&dir[targetSlot].SequenceNum);
                                    KeMemoryBarrier();
                                    RtlCopyMemory(slotPtr, (PUCHAR)buffer + chunkStartInWrite, (SIZE_T)copyLen);
                                    dir[targetSlot].Offset = chunkOffset;
                                    dir[targetSlot].VolumeId = volId;
                                    dir[targetSlot].SlotIndex = targetSlot;
                                    dir[targetSlot].Length = (ULONG32)copyLen;
                                    dir[targetSlot].FileObject = fileObject;
                                    InterlockedIncrement64((volatile LONG64 *)&dir[targetSlot].SequenceNum);
                                    KeMemoryBarrier();
                                    InterlockedExchange((LONG *)&dir[targetSlot].Valid, 1);
                                } __except (EXCEPTION_EXECUTE_HANDLER) {
                                    InterlockedExchange((LONG *)&dir[targetSlot].Valid, 0);
                                }
                            }
                        }
                    } else {
                        // Sub-block write OR null buffer: invalidate L1 slot if it exists
                        PCACHE_DIRECTORY_ENTRY dir = gCacheDirectory;
                        ULONG32 capacity = gSharedMemHeader->Capacity;
                        if (dir && capacity > 0) {
                            ULONG32 numBuckets = capacity / 4;
                            if (numBuckets > 0) {
                                ULONG32 bucket = NovacacheHashBucket(volId, fileId, chunkOffset / CACHE_BLOCK_SIZE, numBuckets);
                                for (ULONG32 w = 0; w < 4; w++) {
                                    ULONG32 si = bucket * 4 + w;
                                    if (si < capacity && CACHE_DIR_IS_VALID(dir[si].Valid) &&
                                        dir[si].VolumeId == volId &&
                                        (dir[si].Offset / CACHE_BLOCK_SIZE) == (chunkOffset / CACHE_BLOCK_SIZE) &&
                                        dir[si].FileObject == fileObject)
                                    {
                                        InterlockedExchange((LONG *)&dir[si].Valid, 0);
                                    }
                                }
                            }
                        }
                    }

                    // Synchronously invalidate matching 4-way L2 bucket so stale L2 blocks are never served
                    {
                        ULONG32 l2Cap = gSharedMemHeader->L2Capacity;
                        PCACHE_DIRECTORY_ENTRY l2Dir = gL2CacheDirectory;
                        if (l2Dir != NULL && l2Cap >= 4) {
                            ULONG32 numL2Buckets = l2Cap / 4;
                            ULONG64 blkIdx = chunkOffset / CACHE_BLOCK_SIZE;
                            ULONG32 l2Bucket = NovacacheHashBucket(volId, fileId, blkIdx, numL2Buckets);
                            for (ULONG32 w = 0; w < 4; w++) {
                                ULONG32 si = l2Bucket * 4 + w;
                                if (si < l2Cap && CACHE_DIR_IS_VALID(l2Dir[si].Valid) &&
                                    l2Dir[si].VolumeId == volId &&
                                    (l2Dir[si].Offset / CACHE_BLOCK_SIZE) == blkIdx &&
                                    l2Dir[si].FileObject == fileObject)
                                {
                                    InterlockedExchange((volatile LONG *)&l2Dir[si].Valid, 0);
                                }
                            }
                        }
                    }

                    // Push to shared memory ring buffer
                    {
                        LARGE_INTEGER perfFreq;
                        LARGE_INTEGER postOpTick = KeQueryPerformanceCounter(&perfFreq);

                        ULONG32 ringFlags = writeBackEnabled ?
                            SHARED_MEM_FLAG_WRITE_BACK : SHARED_MEM_FLAG_WRITE_THROUGH;
                        ringFlags |= ((ULONG32)ioClass << SHARED_MEM_IO_CLASS_SHIFT) & SHARED_MEM_IO_CLASS_MASK;

                        __try {
                            if (buffer != NULL) {
                                NovacacheWriteToSharedRing(volId, chunkOffset, (ULONG32)copyLen, ringFlags,
                                                           (ULONG64)CompletionContext, postOpTick.QuadPart,
                                                           fileObject, streamEpoch, (PUCHAR)buffer + chunkStartInWrite);
                            } else {
                                // If buffer is NULL, send a 1-byte dummy write to force the Rust service to invalidate L2
                                NovacacheWriteToSharedRing(volId, chunkOffset, 1, ringFlags,
                                                           (ULONG64)CompletionContext, postOpTick.QuadPart,
                                                           fileObject, streamEpoch, &dummyData);
                            }
                            InterlockedIncrement64(&gSharedMemHeader->CachedWritesTotal);
                            if (writeBackEnabled) {
                                InterlockedIncrement((volatile LONG *)&gSharedMemHeader->DirtyCount);
                            }
                        } __except (EXCEPTION_EXECUTE_HANDLER) {
                        }
                    }
                }
            }
        }
        ReleaseSharedMemReference();
    }

    return FLT_POSTOP_FINISHED_PROCESSING;
}

/*-------------------------------------------------
   Pre-operation callback for IRP_MJ_ACQUIRE_FOR_SECTION_SYNCHRONIZATION
   Intercepts memory-mapped I/O: when a file section is about to be
   synchronized, we treat the underlying read as a cacheable event.
   For non-cached reads that back mmap, we push data to the ring.
-------------------------------------------------*/
FLT_PREOP_CALLBACK_STATUS
NovacachePreOperationSectionSync(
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

    InterlockedIncrement64(&ctx->ReadOps);
    FltReleaseContext(ctx);

    // Let the section sync proceed — the actual page-in will flow through
    // normal IRP_MJ_READ / IRP_MJ_MDL_READ paths that we already cache.
    return FLT_PREOP_SUCCESS_NO_CALLBACK;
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
                FltReleaseContext(streamCtx);
            }
        }
        FltReleaseContext(ctx);
        return FLT_PREOP_SUCCESS_NO_CALLBACK;
    }

    if (infoClass == FileEndOfFileInformation ||
        infoClass == FileAllocationInformation ||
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
            eofValid = (InterlockedCompareExchange(&streamCtx->EofValid, 0, 0) != 0);
            cachedEof = eofValid ? InterlockedCompareExchange64(&streamCtx->CachedEof, 0, 0) : 0;
        } else {
            (VOID)NovacacheGetFileId(FltObjects->Instance, FltObjects->FileObject, TRUE, &fileId);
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
                                (VOID)NovacacheInvalidateFileRangeFast(volId, fileId, tailBlk, tailBlk);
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
                BOOLEAN sentFullInvalidation = FALSE;
                if (AcquireSharedMemReference()) {
                    ULONG32 bs = gSharedMemHeader->BlockSize;
                    if (bs > 0 && cachedEof > 0) {
                        ULONG64 startBlk = (ULONG64)newSize / bs;
                        ULONG64 endBlk = ((ULONG64)cachedEof - 1) / bs;
                        if (startBlk <= endBlk) {
                            if ((endBlk - startBlk + 1) <= NOVACACHE_FAST_INVAL_MAX_BLOCKS) {
                                (VOID)NovacacheInvalidateFileRangeFast(volId, fileId, startBlk, endBlk);
                            } else {
                                NovacacheAddFileFence(volId, fileId);
                                ULONG32 newStreamEpoch = (streamCtx != NULL)
                                    ? (ULONG32)InterlockedIncrement(&streamCtx->StreamEpoch)
                                    : 0;
                                InterlockedIncrement((volatile LONG *)&gSharedMemHeader->Reserved[0]);
                                UCHAR dummyData = 0;
                                NovacacheWriteToSharedRing(volId, 0, 0, SHARED_MEM_FLAG_INVALIDATE, 0, 0, (PVOID)fileId, newStreamEpoch, &dummyData);
                                sentFullInvalidation = TRUE;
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
                UNREFERENCED_PARAMETER(sentFullInvalidation);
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
    PSHARED_MEM_HEADER hdr = gSharedMemHeader;
    PSHARED_MEM_BLOCK_DESC descs = gSharedMemDescriptors;
    PUCHAR ringData = gSharedMemData;

    if (!hdr || !descs || !ringData || (Length == 0 && !(Flags & SHARED_MEM_FLAG_INVALIDATE)) || Length > CACHE_BLOCK_SIZE || FileObject == NULL) {
        return;
    }

    ULONG32 ringCapacity = hdr->RingCapacity;
    if (ringCapacity == 0) {
        return;
    }

    BOOLEAN isCritical = (Flags & SHARED_MEM_FLAG_INVALIDATE) != 0;
    ULONG32 attempts = 0;
    const ULONG32 maxAttempts = (isCritical && KeGetCurrentIrql() <= APC_LEVEL) ? 50 : 1;
    BOOLEAN written = FALSE;

    while (attempts < maxAttempts) {
        KeEnterCriticalRegion();
        ExAcquirePushLockExclusive(&gRingBufferLock);

        __try {
            ULONG64 head = hdr->Head;
            ULONG64 tail = hdr->Tail;
            ULONG64 used = head - tail;

            if (!isCritical && ringCapacity > 64 && used >= (ULONG64)(ringCapacity - 64)) {
                // Reserve headroom for critical INVALIDATE/write events
                ExReleasePushLockExclusive(&gRingBufferLock);
                KeLeaveCriticalRegion();
                return;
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
                    InterlockedIncrement(&gDroppedCriticalEvents);
                    KdPrint(("Novacache: WARNING: Ring buffer full, dropped critical event (Flags=0x%x, volId=%u, offset=%llu)\n",
                             Flags, VolumeId, (unsigned long long)Offset));
                }
                return;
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
            InterlockedExchange64((volatile LONG64*)&hdr->Head, head + 1);
            written = TRUE;
        } __except (EXCEPTION_EXECUTE_HANDLER) {
            KdPrint(("Novacache: Exception in WriteToSharedRing: 0x%08x\n", GetExceptionCode()));
        }

        ExReleasePushLockExclusive(&gRingBufferLock);
        KeLeaveCriticalRegion();
        break;
    }

    if (written && gSharedMemEvent) {
        KeSetEvent(gSharedMemEvent, 0, FALSE);
    }
}
