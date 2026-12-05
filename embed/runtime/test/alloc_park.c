/* Test of series patch 5 (lean-819816b-alloc-slow-park.patch + mimalloc-2.2.3-alloc-slow-park.patch):
   a thread whose check the host has given up stops growing at its next allocator slow-path call.
   Built and run by test/run.sh. The host side is this file's lf_alloc_slow_hook: a bit per tag.

   1. Two dedicated threads, tags 1 and 2, allocate and keep 32-byte objects in a loop. Tag 1's bit is
      set: within one slow-path call (one mimalloc page, at most 2048 objects of that size) it parks;
      over the next 300 ms it allocates nothing more, while tag 2 goes on growing.
   2. Deferral: tag 3 takes an MT ST.Ref (a `modify` in progress) and its bit is set; it goes on
      allocating (slow-path calls are deferred, lean_alloc_park_deferrals grows) until it sets the
      ref again, then parks; another thread can still read the ref. The same for a BaseMutex held.
   3. Pool: with one standard worker, a pool task of tag 5 parks; pool tasks spawned afterwards
      still run (the parked worker was replaced).
   4. Untagged work (tag 0) never calls the hook. */
#include <lean/lean.h>

int printf(const char *, ...);
int usleep(unsigned);
void lean_initialize_runtime_module(void);
uint64_t lean_task_check_set(uint64_t);
uint64_t lean_alloc_parked_threads(void);
uint64_t lean_alloc_park_deferrals(void);
lean_object * lean_st_ref_take(lean_object *);
lean_object * lean_io_basemutex_new(void);
lean_object * lean_io_basemutex_lock(lean_object *);
lean_object * lean_io_basemutex_unlock(lean_object *);

static int failures = 0;
#define CHECK(c, ...) do { if (c) printf("ok   "); else { printf("FAIL "); failures++; } printf(__VA_ARGS__); printf("\n"); } while (0)

static volatile int g_given_up[8];
static volatile long g_hook_calls[8];
static volatile int g_tag0_hook_calls;
int lf_alloc_slow_hook(uint64_t tag) {
    if (tag == 0) { __atomic_add_fetch(&g_tag0_hook_calls, 1, __ATOMIC_RELAXED); return 0; }
    __atomic_add_fetch(&g_hook_calls[tag & 7], 1, __ATOMIC_RELAXED);
    return __atomic_load_n(&g_given_up[tag & 7], __ATOMIC_ACQUIRE);
}

static volatile long g_count[8];   /* objects allocated (and kept) by tag */
static volatile int g_phase[8];

static lean_object * keep(lean_object * list) {
    lean_object * c = lean_alloc_ctor(1, 2, 0);   /* 8 + 16 = 24 -> 32-byte class */
    lean_ctor_set(c, 0, lean_box(0));
    lean_ctor_set(c, 1, list);
    return c;
}

static lean_object * grower(lean_object * tagb, lean_object * unit) {
    (void)unit;
    uint64_t tag = lean_unbox(tagb);
    lean_task_check_set(tag);
    lean_object * list = lean_box(0);
    for (;;) {
        list = keep(list);
        __atomic_add_fetch(&g_count[tag], 1, __ATOMIC_RELAXED);
        if (g_count[tag] > 50000000) break;   /* never reached in the test */
    }
    return list;
}

static lean_object * g_ref;
static lean_object * g_mtx;
static lean_object * modifier(lean_object * tagb, lean_object * unit) {   /* tag 3: take, allocate, set; tag 4: BaseMutex */
    (void)unit;
    uint64_t tag = lean_unbox(tagb);
    lean_task_check_set(tag);
    lean_object * list = lean_box(0);
    if (tag == 3) {
        lean_object * v = lean_st_ref_take(g_ref);
        g_phase[tag] = 1;
        while (g_phase[tag] == 1) { list = keep(list); __atomic_add_fetch(&g_count[tag], 1, __ATOMIC_RELAXED); }
        lean_st_ref_set(g_ref, v);
    } else {
        lean_io_basemutex_lock(g_mtx);
        g_phase[tag] = 1;
        while (g_phase[tag] == 1) { list = keep(list); __atomic_add_fetch(&g_count[tag], 1, __ATOMIC_RELAXED); }
        lean_io_basemutex_unlock(g_mtx);
    }
    for (;;) { list = keep(list); __atomic_add_fetch(&g_count[tag], 1, __ATOMIC_RELAXED); }
    return list;
}

static volatile int g_pool_ran;
static lean_object * pool_small(lean_object * u) { (void)u; __atomic_add_fetch(&g_pool_ran, 1, __ATOMIC_RELAXED); return lean_box(0); }

static long settled(int tag) {   /* the count once it stops changing for 300 ms (or the last seen) */
    long last = -1;
    for (int i = 0; i < 50; i++) {
        long c = g_count[tag];
        if (c == last) return c;
        last = c;
        usleep(300000);
    }
    return -1;
}

int main(void) {
    lean_initialize_runtime_module();
    lean_init_task_manager_using(1);

    /* 1 */
    lean_object * c1 = lean_alloc_closure((void *)grower, 2, 1); lean_closure_set(c1, 0, lean_box(1));
    lean_object * c2 = lean_alloc_closure((void *)grower, 2, 1); lean_closure_set(c2, 0, lean_box(2));
    lean_task_spawn_core(c1, 9, false);
    lean_task_spawn_core(c2, 9, false);
    while (g_count[1] < 200000 || g_count[2] < 200000) usleep(1000);
    long at = g_count[1];
    __atomic_store_n(&g_given_up[1], 1, __ATOMIC_RELEASE);
    long stop = settled(1);
    long b0 = g_count[2]; usleep(300000); long b1 = g_count[2];
    CHECK(stop >= 0 && stop - at <= 2048 + 64, "1. tag 1 stopped %ld objects after its bit was set (at most one 64 KiB page of 32-byte objects)", stop - at);
    CHECK(b1 > b0, "1. tag 2 goes on growing (%ld objects in 300 ms)", b1 - b0);
    CHECK(lean_alloc_parked_threads() == 1, "1. one thread parked (%lu)", (unsigned long)lean_alloc_parked_threads());

    /* 2: an MT ref taken, then a BaseMutex held */
    lean_object * r = lean_st_mk_ref(lean_box(7)); lean_mark_mt(r); g_ref = r;
    g_mtx = lean_io_basemutex_new(); lean_mark_mt(g_mtx);
    uint64_t d0 = lean_alloc_park_deferrals();
    for (int tag = 3; tag <= 4; tag++) {
        lean_object * c = lean_alloc_closure((void *)modifier, 2, 1); lean_closure_set(c, 0, lean_box(tag));
        lean_task_spawn_core(c, 9, false);
        while (g_phase[tag] != 1) usleep(1000);
        __atomic_store_n(&g_given_up[tag], 1, __ATOMIC_RELEASE);
        long a0 = g_count[tag]; usleep(300000); long a1 = g_count[tag];
        CHECK(a1 - a0 > 20000, "2. tag %d keeps allocating while it holds the %s (%ld objects in 300 ms)", tag, tag == 3 ? "taken ref" : "BaseMutex", a1 - a0);
        g_phase[tag] = 2;
        long s = settled(tag);
        CHECK(s >= 0, "2. tag %d parks once it has released it", tag);
    }
    CHECK(lean_alloc_park_deferrals() > d0, "2. slow-path parks were deferred (%lu)", (unsigned long)(lean_alloc_park_deferrals() - d0));
    lean_object * v = lean_st_ref_get(r);
    CHECK(lean_unbox(v) == 7, "2. the ref can be read again (%lu)", (unsigned long)lean_unbox(v));
    lean_io_basemutex_lock(g_mtx); lean_io_basemutex_unlock(g_mtx);
    CHECK(1, "2. the BaseMutex can be taken again");
    CHECK(lean_alloc_parked_threads() == 3, "2. three threads parked so far (%lu)", (unsigned long)lean_alloc_parked_threads());

    /* 3: the pool's only worker parks; later pool tasks still run */
    lean_task_check_set(5);
    __atomic_store_n(&g_given_up[5], 1, __ATOMIC_RELEASE);
    lean_object * c5 = lean_alloc_closure((void *)grower, 2, 1); lean_closure_set(c5, 0, lean_box(5));
    lean_task_spawn_core(c5, 0, false);
    lean_task_check_set(0);
    while (lean_alloc_parked_threads() < 4) usleep(1000);
    lean_object * ts[4];
    for (int i = 0; i < 4; i++) ts[i] = lean_task_spawn_core(lean_alloc_closure((void *)pool_small, 1, 0), 0, false);
    for (int i = 0; i < 4; i++) lean_dec(lean_task_get_own(ts[i]));
    CHECK(g_pool_ran == 4, "3. a pool task parked (%lu parked); 4 pool tasks after it ran (%d)", (unsigned long)lean_alloc_parked_threads(), g_pool_ran);

    /* 4 */
    CHECK(g_tag0_hook_calls == 0 && g_hook_calls[2] > 0, "4. the hook is never called for tag 0 (%d); tag 2 called it %ld times", g_tag0_hook_calls, g_hook_calls[2]);
    printf(failures ? "FAILED: %d\n" : "all ok\n", failures);
    return failures ? 1 : 0;   /* no lean_finalize_task_manager: it would join the parked worker */
}
