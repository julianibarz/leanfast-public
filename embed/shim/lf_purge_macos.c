/*
 * macOS only; not part of any build. Makes memory the allocator gives back leave the process's
 * footprint.
 *
 * The toolchain's allocator (mimalloc 2.2.3 inside libleanshared) decommits with
 * madvise(MADV_DONTNEED) (its src/prim/unix/prim.c). On Linux that frees the pages. XNU only
 * deactivates them: they stay dirty and stay in the task's phys_footprint until the system is
 * short of memory, and then they are compressed, not dropped. Here that call, for ranges inside
 * the allocator's heap, maps fresh zero-fill memory over the range instead, which frees the old
 * pages at once. A release build of the allocator does not commit again after a decommit
 * (needs_recommit = false), so the new mapping has to be readable and writable, as it is.
 *
 * Build:  clang -O2 -dynamiclib -undefined dynamic_lookup -o liblfpurge.dylib lf_purge_macos.c
 * Use:    DYLD_INSERT_LIBRARIES=/abs/path/liblfpurge.dylib LF_PURGE_REPORT=1 leanfastd ...
 *         (LF_PURGE_REPORT: one line on stderr at exit with the number of ranges and bytes.)
 *
 * Not run on macOS. The same replacement was run on Linux through LD_PRELOAD (37 scenarios of
 * tests/scen identical to stock, memory after a release as without it).
 */
#include <dlfcn.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/mman.h>

extern bool mi_is_in_heap_region(const void *p) __attribute__((weak_import));

typedef bool (*lf_in_heap_fn)(const void *);
/* Set once, before the program's own code runs; until then every call goes to madvise unchanged. */
static lf_in_heap_fn lf_in_heap;
static unsigned long lf_purge_ranges, lf_purge_bytes;

/* All images are loaded and bound when this runs, so the lookup by name finds the allocator's
 * function even where the weak reference above was left unbound. */
__attribute__((constructor)) static void lf_purge_init(void) {
    lf_in_heap = mi_is_in_heap_region != NULL ? mi_is_in_heap_region
                                              : (lf_in_heap_fn)dlsym(RTLD_DEFAULT, "mi_is_in_heap_region");
}

static int lf_madvise(void *addr, size_t len, int advice) {
    lf_in_heap_fn in_heap = lf_in_heap;
    if (advice == MADV_DONTNEED && in_heap != NULL && in_heap(addr)) {
        __atomic_add_fetch(&lf_purge_ranges, 1, __ATOMIC_RELAXED);
        __atomic_add_fetch(&lf_purge_bytes, len, __ATOMIC_RELAXED);
        void *p = mmap(addr, len, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_FIXED | MAP_ANON, -1, 0);
        return p == addr ? 0 : -1;
    }
    return madvise(addr, len, advice);
}

__attribute__((used)) static const struct {
    const void *replacement;
    const void *replacee;
} lf_interpose_madvise __attribute__((section("__DATA,__interpose"))) = {
    (const void *)(unsigned long)&lf_madvise,
    (const void *)(unsigned long)&madvise,
};

__attribute__((destructor)) static void lf_purge_report(void) {
    if (getenv("LF_PURGE_REPORT"))
        fprintf(stderr, "lf_purge: %lu ranges, %lu MB given back%s\n", lf_purge_ranges, lf_purge_bytes >> 20,
                lf_in_heap == NULL ? " (inactive: the allocator's symbol was not found)" : "");
}
