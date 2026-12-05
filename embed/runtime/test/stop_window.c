/* Test of series patch 6 (lean-819816b-stop-window.patch): a thread stopped by a signal at a random
   moment never leaves a shared MT ST.Ref taken out, when its handler refuses the stop wherever
   lean_stop_unsafe_here(pc) says so (as the host's careful stop does, embed/src/engine.rs).
   Built and run by test/run.sh (x86_64 and aarch64 Linux).

   1. A dedicated thread hammers `modify` (take, allocate the new value, set; and get, swap) on one
      MT ref. The main thread stops it 1,000 times at random moments (SIGUSR2 after 0-2 ms; a
      refused stop is retried at once). While it is stopped, a second thread must read the ref
      within 1 s and see a value no older than the last one the hammer set before. Then the hammer
      is let go.
   2. The same with a BaseMutex (IO.Mutex): the hammer locks, allocates, unlocks; while it is
      stopped the second thread must take the mutex within 1 s.
   STOP_WINDOW_OFF=1 makes the handler take every stop (the contrast: it should fail);
   STOP_WINDOW_KIND=0 or 1 runs part 1 or 2 alone. */
#include <lean/lean.h>

int printf(const char *, ...);
int usleep(unsigned);
char *getenv(const char *);
int sched_yield(void);
unsigned long pthread_self(void);
int pthread_kill(unsigned long, int);
struct lf_sigaction { void (*h)(int, void *, void *); unsigned long mask[16]; int flags; void (*restorer)(void); };
int sigaction(int, const struct lf_sigaction *, struct lf_sigaction *);
struct lf_timespec { long s, ns; };
int clock_gettime(int, struct lf_timespec *);
void lean_initialize_runtime_module(void);
int lean_stop_unsafe_here(uintptr_t);
lean_object * lean_st_ref_take(lean_object *);
lean_object * lean_st_ref_swap(lean_object *, lean_object *);
lean_object * lean_io_basemutex_new(void);
lean_object * lean_io_basemutex_lock(lean_object *);
lean_object * lean_io_basemutex_unlock(lean_object *);

#define SIGUSR2_ 12
#define SA_SIGINFO_ 4
#define STOPS 1000

static int failures = 0;
#define CHECK(c, ...) do { if (c) printf("ok   "); else { printf("FAIL "); failures++; } printf(__VA_ARGS__); printf("\n"); } while (0)

static double now(void) { struct lf_timespec t; clock_gettime(1 /* MONOTONIC */, &t); return t.s + t.ns * 1e-9; }

static uintptr_t pc_of(void * ctx) {
#if defined(__x86_64__)
    return *(uintptr_t *)((char *)ctx + 40 + 16 * 8);          /* uc_mcontext.gregs[REG_RIP] */
#elif defined(__aarch64__)
    return *(uintptr_t *)((char *)ctx + 176 + 8 + 31 * 8 + 8); /* uc_mcontext.pc */
#else
#error "x86_64 or aarch64 Linux only"
#endif
}

static lean_object * g_ref;
static lean_object * g_mtx;
static volatile int g_kind;               /* 0: the ref; 1: the mutex */
static unsigned long g_hammer;
static volatile int g_hammer_ready;
static volatile uint64_t g_last_set;      /* the last value the hammer set (before it was stopped) */
static volatile int g_stopped, g_release, g_window_off;
static volatile long g_refused[4];

static void on_stop(int sig, void * info, void * ctx) {
    (void)sig; (void)info;
    if (!g_window_off) {
        int why = lean_stop_unsafe_here(pc_of(ctx));
        if (why) { __atomic_add_fetch(&g_refused[why & 3], 1, __ATOMIC_SEQ_CST); return; }
    }
    __atomic_store_n(&g_stopped, 1, __ATOMIC_SEQ_CST);
    while (!__atomic_load_n(&g_release, __ATOMIC_SEQ_CST)) sched_yield();
    __atomic_store_n(&g_release, 0, __ATOMIC_SEQ_CST);
    __atomic_store_n(&g_stopped, 0, __ATOMIC_SEQ_CST);
}

static lean_object * boxed(uint64_t n) {   /* a fresh heap value, so modify allocates */
    lean_object * c = lean_alloc_ctor(0, 1, 0);
    lean_ctor_set(c, 0, lean_box(n));
    return c;
}
static uint64_t value(lean_object * v) { return lean_unbox(lean_ctor_get(v, 0)); }

static lean_object * hammer(lean_object * unit, lean_object * unit2) {
    (void)unit; (void)unit2;
    g_hammer = pthread_self();
    __atomic_store_n(&g_hammer_ready, 1, __ATOMIC_SEQ_CST);
    lean_object * keep = lean_box(0);
    for (uint64_t i = 1;; i++) {
        if (g_kind == 1) {                                   /* lock, allocate, unlock */
            lean_io_basemutex_lock(g_mtx);
            lean_dec(keep); keep = boxed(i);
            lean_io_basemutex_unlock(g_mtx);
            continue;
        }
        lean_object * v = lean_st_ref_take(g_ref);          /* modify */
        uint64_t n = value(v) + 1;
        lean_dec(v);
        lean_st_ref_set(g_ref, boxed(n));
        g_last_set = n;
        if ((i & 7) == 0) { lean_dec(lean_st_ref_get(g_ref)); }
        if ((i & 63) == 0) {                                 /* swap */
            lean_object * old = lean_st_ref_swap(g_ref, boxed(n + 1));
            lean_dec(old);
            g_last_set = n + 1;
        }
    }
    return lean_box(0);
}

static volatile int g_read_req, g_read_done;
static volatile uint64_t g_read_value;
static lean_object * reader(lean_object * unit, lean_object * unit2) {
    (void)unit; (void)unit2;
    for (int seen = 0;;) {
        while (__atomic_load_n(&g_read_req, __ATOMIC_SEQ_CST) == seen) sched_yield();
        seen = g_read_req;
        if (g_kind == 1) {
            lean_io_basemutex_lock(g_mtx);
            lean_io_basemutex_unlock(g_mtx);
            g_read_value = (uint64_t)-1;
        } else {
            lean_object * v = lean_st_ref_get(g_ref);
            g_read_value = value(v);
            lean_dec(v);
        }
        __atomic_store_n(&g_read_done, seen, __ATOMIC_SEQ_CST);
    }
    return lean_box(0);
}

static void run(int kind) {
    g_kind = kind; usleep(10000);
    uint64_t rng = 0x9e3779b97f4a7c15ull;   /* fixed seed: the same delays every run */
    int stops = 0, ok_reads = 0; long signals = 0; double worst = 0, t0 = now();
    for (int k = 0; stops < STOPS; k++) {
        rng ^= rng << 13; rng ^= rng >> 7; rng ^= rng << 17;
        usleep((unsigned)(rng % 2000));
        for (;;) {   /* one stop: refused stops are retried at once */
            long r0 = g_refused[1] + g_refused[2] + g_refused[3];
            pthread_kill(g_hammer, SIGUSR2_); signals++;
            while (!g_stopped && g_refused[1] + g_refused[2] + g_refused[3] == r0) sched_yield();
            if (g_stopped) break;
        }
        stops++;
        uint64_t before = g_last_set;
        double t = now();
        int req = g_read_req + 1; g_read_req = req;
        while (g_read_done != req && now() - t < 1.0) sched_yield();
        double took = now() - t;
        if (took > worst) worst = took;
        if (g_read_done != req) {
            printf("FAIL %d. stop %d: the %s could not be %s within 1 s (the stopped thread holds it)\n", kind + 1, stops, kind ? "mutex" : "ref", kind ? "taken" : "read");
            failures++;
            break;   /* the reader is stuck for good */
        }
        if (kind || g_read_value + 1 >= before) ok_reads++;   /* a swap may be one past g_last_set's update */
        else printf("FAIL stop %d: read %lu, older than %lu\n", stops, (unsigned long)g_read_value, (unsigned long)before);
        __atomic_store_n(&g_release, 1, __ATOMIC_SEQ_CST);
        while (g_stopped) sched_yield();
    }
    double el = now() - t0;
    CHECK(stops == STOPS && ok_reads == STOPS, "%d. %d of %d stops: the %s was %s every time (worst %.3f ms)",
          kind + 1, ok_reads, STOPS, kind ? "mutex" : "ref", kind ? "taken" : "read", worst * 1e3);
    printf("     %ld signals, refused: %ld defer count, %ld ref window, %ld task-manager lock; %.1f s%s\n",
           signals, g_refused[1], g_refused[2], g_refused[3], el, g_window_off ? " (STOP_WINDOW_OFF)" : "");
    if (!g_window_off) CHECK(g_refused[1] + g_refused[2] > 0, "%d. stops were refused inside the window", kind + 1);
    for (int i = 0; i < 4; i++) g_refused[i] = 0;
}

int main(void) {
    lean_initialize_runtime_module();
    lean_init_task_manager_using(1);
    const char * off = getenv("STOP_WINDOW_OFF");
    g_window_off = off && off[0] == '1';
    struct lf_sigaction sa = {0};
    sa.h = on_stop; sa.flags = SA_SIGINFO_;
    sigaction(SIGUSR2_, &sa, 0);

    g_ref = lean_st_mk_ref(boxed(0)); lean_mark_mt(g_ref);
    g_mtx = lean_io_basemutex_new(); lean_mark_mt(g_mtx);
    lean_object * ch = lean_alloc_closure((void *)hammer, 2, 1); lean_closure_set(ch, 0, lean_box(0));
    lean_object * cr = lean_alloc_closure((void *)reader, 2, 1); lean_closure_set(cr, 0, lean_box(0));
    lean_task_spawn_core(ch, 9, false);
    lean_task_spawn_core(cr, 9, false);
    while (!g_hammer_ready) usleep(1000);
    usleep(10000);

    const char * only = getenv("STOP_WINDOW_KIND");   /* 0 or 1: run that part alone */
    if (!only || only[0] == '0') run(0);
    if (!failures && (!only || only[0] == '1')) run(1);
    printf(failures ? "FAILED: %d\n" : "all ok\n", failures);
    return failures ? 1 : 0;   /* no finalize: the hammer and the reader never end */
}
