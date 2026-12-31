#define NDEBUG 1
#define MI_DEBUG 0
#define MI_STAT 0
#define MI_NO_GETENV 1
#define MI_NO_ALIGNED_HINT 1
#define MI_USE_BUILTIN_THREAD_POINTER 0
#define MI_DEFAULT_EAGER_COMMIT 0
#define MI_DEFAULT_ARENA_EAGER_COMMIT 0
#define MI_DEFAULT_ARENA_RESERVE (64L * 1024L)

#include <errno.h>
#include <stdbool.h>
#include <stdint.h>
#include "platform.h"
#include "mimalloc.h"
#include "mimalloc/internal.h"

#include "alloc.c"
#include "alloc-aligned.c"
#include "arena.c"
#include "bitmap.c"
#include "heap.c"
#include "init.c"
#include "libc.c"
#include "options.c"
#include "os.c"
#include "page.c"
#include "random.c"
#include "segment.c"
#include "segment-map.c"
#include "stats.c"

#include "leeward_libc.c"

uint32_t _tls_index;
__attribute__((section(".tls"))) static uintptr_t tls_start;
__attribute__((section(".tls$ZZZ"))) static uintptr_t tls_end;

__attribute__((section(".rdata$T"))) const struct {
    const void* start;
    const void* end;
    const void* index;
    const void* callbacks;
    uint32_t zero_fill;
    uint32_t characteristics;
} _tls_used = { &tls_start, &tls_end, &_tls_index, NULL, 0, 0 };

static const Platform* os;
static size_t page_size;

void windward_mi_init(const Platform* platform, size_t page) {
    os = platform;
    page_size = page;
    _mi_auto_process_init();
}

void _mi_prim_mem_init(mi_os_mem_config_t* config) {
    config->page_size = page_size;
    config->alloc_granularity = page_size;
    config->has_overcommit = false;
    config->has_partial_free = false;
    config->has_virtual_reserve = true;
}

int _mi_prim_alloc(void* hint, size_t size, size_t alignment, bool commit, bool allow_large,
                   bool* large, bool* zero, void** address) {
    *large = false;
    *zero = false;
    *address = os->reserve(size, commit);
    return *address == NULL ? ENOMEM : 0;
}

int _mi_prim_free(void* address, size_t size) {
    return os->release(address) ? 0 : EINVAL;
}

int _mi_prim_commit(void* address, size_t size, bool* zero) {
    if (zero != NULL) *zero = false;
    return os->commit(address, size) ? 0 : ENOMEM;
}

int _mi_prim_decommit(void* address, size_t size, bool* needs_recommit) {
    *needs_recommit = true;
    return os->decommit(address, size) ? 0 : EINVAL;
}

int _mi_prim_reset(void* address, size_t size) { return 0; }
int _mi_prim_reuse(void* address, size_t size) { return 0; }
int _mi_prim_protect(void* address, size_t size, bool protect) { return ENOTSUP; }

int _mi_prim_alloc_huge_os_pages(void* hint, size_t size, int node, bool* zero, void** address) {
    *zero = false;
    *address = NULL;
    return ENOTSUP;
}

size_t _mi_prim_numa_node(void) { return 0; }
size_t _mi_prim_numa_node_count(void) { return 1; }
mi_msecs_t _mi_prim_clock_now(void) { return os->clock_ms(); }
bool _mi_prim_random_buf(void* buf, size_t len) { return os->random(buf, len); }
void _mi_prim_thread_yield(void) { os->yield_thread(); }
void _mi_prim_thread_init_auto_done(void) {}
void _mi_prim_thread_done_auto_done(void) {}
void _mi_prim_thread_associate_default_heap(mi_heap_t* heap) {}
void _mi_prim_process_info(mi_process_info_t* info) {}
void _mi_prim_out_stderr(const char* msg) {}
bool _mi_prim_getenv(const char* name, char* out, size_t len) { return false; }
bool _mi_is_redirected(void) { return false; }
bool _mi_allocator_init(const char** msg) { *msg = NULL; return true; }
void _mi_allocator_done(void) {}
