/* The stock index builds of `exact?`, `apply?` and `rw?` made stoppable (Leanfast/Image.lean, "A cancelled
   check's own index build").

   Static link (LF_STATIC_LEAN=1): `-Wl,--wrap=l_Lean_Meta_LazyDiscrTree_findMatches___redArg` and
   `..._findMatchesExt___redArg` send their callers in libLean.a (LibrarySearch.c.o, Rewrites.c.o, and stock
   `findMatches` itself, whose call of `findMatchesExt` lld redirects as well) here, and `__real_` is the
   stock function. Elsewhere (libleanshared) nothing is wrapped and the stock functions run as they are.

   The stock functions take `ref` and the four monad arguments (Meta.Context, Meta.State, Core.Context,
   Core.State) borrowed and the others owned; the Lean side (`@[export]`) takes all of them owned, and calls
   the stock function back through `lf_dt_real_*`, which takes them as the stock function does. */
#include <lean/lean.h>

typedef lean_object *o;

extern o __real_l_Lean_Meta_LazyDiscrTree_findMatches___redArg(o, o, o, o, o, o, o, o, o, o) __attribute__((weak));
extern o __real_l_Lean_Meta_LazyDiscrTree_findMatchesExt___redArg(o, o, o, o, o, o, o, o, o, o, o, o)
    __attribute__((weak));
/* Leanfast/Image.lean; the first argument is the erased type (α; α and β). */
extern o lf_dt_find_matches(o, o, o, o, o, o, o, o, o, o, o);
extern o lf_dt_find_matches_ext(o, o, o, o, o, o, o, o, o, o, o, o, o, o);

/* ref, addEntry, droppedKeys, constantsPerTask, droppedEntriesRef, ty; then the four monad arguments */
LEAN_EXPORT o __wrap_l_Lean_Meta_LazyDiscrTree_findMatches___redArg(o ref, o add, o dk, o n, o d, o ty, o mctx,
                                                                    o ms, o cctx, o cs) {
    lean_inc(ref); lean_inc(mctx); lean_inc(ms); lean_inc(cctx); lean_inc(cs);
    return lf_dt_find_matches(lean_box(0), ref, add, dk, n, d, ty, mctx, ms, cctx, cs);
}

/* LibrarySearch's and Rewrites' references (lf_ix_set_refs); the calling thread measures stock's build. */
static lean_object *lf_ix_exact_ref, *lf_ix_rw_ref;
static __thread int lf_ix_measuring;

/* moduleTreeRef, ref, addEntry, droppedKeys, constantsPerTask, droppedEntriesRef, adjustResult, ty; then the
   four monad arguments. lld wraps the call of stock `findMatches` (in the same object) too: there, with
   LibrarySearch's reference, the caller's wrapper has done what is to be done; while measuring, nothing is. */
LEAN_EXPORT o __wrap_l_Lean_Meta_LazyDiscrTree_findMatchesExt___redArg(o m, o ref, o add, o dk, o n, o d, o adj,
                                                                       o ty, o mctx, o ms, o cctx, o cs) {
    if (ref == lf_ix_exact_ref || lf_ix_measuring)
        return __real_l_Lean_Meta_LazyDiscrTree_findMatchesExt___redArg(m, ref, add, dk, n, d, adj, ty, mctx, ms, cctx,
                                                                        cs);
    lean_inc(ref); lean_inc(mctx); lean_inc(ms); lean_inc(cctx); lean_inc(cs);
    return lf_dt_find_matches_ext(lean_box(0), lean_box(0), m, ref, add, dk, n, d, adj, ty, mctx, ms, cctx, cs);
}

LEAN_EXPORT o lf_dt_real_find_matches(o ref, o add, o dk, o n, o d, o ty, o mctx, o ms, o cctx, o cs) {
    return __real_l_Lean_Meta_LazyDiscrTree_findMatches___redArg(ref, add, dk, n, d, ty, mctx, ms, cctx, cs);
}

LEAN_EXPORT o lf_dt_real_find_matches_ext(o m, o ref, o add, o dk, o n, o d, o adj, o ty, o mctx, o ms, o cctx,
                                          o cs) {
    return __real_l_Lean_Meta_LazyDiscrTree_findMatchesExt___redArg(m, ref, add, dk, n, d, adj, ty, mctx, ms, cctx,
                                                                    cs);
}

/* Whether the wrap is in this link (1) or the stock functions run unwrapped (0). */
LEAN_EXPORT uint8_t lf_dt_wrapped(void) {
    return &__real_l_Lean_Meta_LazyDiscrTree_findMatches___redArg != 0 &&
           &__real_l_Lean_Meta_LazyDiscrTree_findMatchesExt___redArg != 0;
}

/* ---- The heartbeats of a first use (Leanfast/Image.lean, "What a first use costs").

   Stock Lean fills each process-wide index on a file's first use of it, on the thread that uses it, and
   every small allocation of that build is a heartbeat of that thread. With an index installed ready-made
   nothing is built: the thread that makes a check's first use of an installed index is charged what the
   build costs stock instead (`lf_ix_first`). Bits per index: */
enum { LF_IX_EXACT = 1, LF_IX_RW = 2, LF_IX_SF = 4, LF_IX_SQN = 8 };

/* Heartbeats of each index's first use for the set installed now; all 0 when none is installed. And how
   long stock's build of each tree takes (ns). */
static uint64_t lf_ix_charge[4], lf_ix_window[4];

/* In stock a use that starts while the reference is still empty builds the index again: theorem bodies are
   elaborated in parallel with each other and with the commands after them, so a use in one can start while
   another one's build runs. Such a use is charged too. To tell, each check's uses are placed on stock's
   clock: here a build takes no time, so stock's time in an elaboration branch is the time here plus what
   the builds charged in that branch took stock, plus, for a theorem body, how long it would have waited for
   the build that filled the task pool when its command started. Branches are `Environment.asyncPrefix?`
   (odd keys) and the commands' own (key 2).

   Per check, in its current pass: */
#define LF_IX_BRANCHES 16
#define LF_IX_BUILDS 16
#define LF_IX_COMMANDS 32
typedef struct {
    uint64_t id;
    uint32_t bits;            /* indexes used */
    int lock;
    uint64_t end[4];          /* stock's time when the earliest build of each index ended (0: none; 1: long ago) */
    uint32_t nbr;
    uint64_t brKey[LF_IX_BRANCHES], brDelay[LF_IX_BRANCHES];
    uint32_t nb;              /* builds: stock's start and end */
    uint64_t bStart[LF_IX_BUILDS], bEnd[LF_IX_BUILDS];
    uint32_t ncmd;            /* the last commands naming an index: position, stock's start and delay */
    uint64_t cmdPos[LF_IX_COMMANDS], cmdTime[LF_IX_COMMANDS], cmdDelay[LF_IX_COMMANDS];
} lf_ix_uses;
/* For threads that work for no registered check (an engine without the host): since the last pass began. */
static lf_ix_uses lf_ix_install_uses;
/* Each running check (embed/src/threadmem.rs ids). */
#define LF_IX_SLOTS 256
static lf_ix_uses lf_ix_slots[LF_IX_SLOTS];
/* symbolFrequencyMapRef and sineQuaNonTriggersRef */
static lean_object *lf_ix_sf_ref, *lf_ix_sqn_ref;

extern uint64_t lf_tm_current(void) __attribute__((weak));
/* io.cpp */
extern lean_object *lean_io_get_num_heartbeats(void);
extern lean_object *lean_io_set_heartbeats(lean_object *);

/* compiled without the C library's headers */
struct lf_ix_timespec { long tv_sec, tv_nsec; };
extern int clock_gettime(int, struct lf_ix_timespec *);
#ifdef __APPLE__
#define LF_IX_CLOCK_MONOTONIC 6
#else
#define LF_IX_CLOCK_MONOTONIC 1
#endif

static uint64_t lf_ix_now(void) {
    struct lf_ix_timespec t;
    clock_gettime(LF_IX_CLOCK_MONOTONIC, &t);
    return (uint64_t)t.tv_sec * 1000000000u + (uint64_t)t.tv_nsec + 2;
}

static void lf_ix_lock(lf_ix_uses *u) {
    while (__atomic_exchange_n(&u->lock, 1, __ATOMIC_ACQUIRE)) {}
}
static void lf_ix_unlock(lf_ix_uses *u) { __atomic_store_n(&u->lock, 0, __ATOMIC_RELEASE); }

static lf_ix_uses *lf_ix_uses_of(uint64_t id) {
    if (id != 0)
        for (int i = 0; i < LF_IX_SLOTS; i++)
            if (__atomic_load_n(&lf_ix_slots[i].id, __ATOMIC_ACQUIRE) == id) return &lf_ix_slots[i];
    return &lf_ix_install_uses;
}

static void lf_ix_reset(lf_ix_uses *u) {
    lf_ix_lock(u);
    __atomic_store_n(&u->bits, 0, __ATOMIC_RELEASE);
    for (int i = 0; i < 4; i++) u->end[i] = 0;
    u->nbr = u->nb = u->ncmd = 0;
    lf_ix_unlock(u);
}

LEAN_EXPORT lean_object *lf_ix_install(uint64_t e, uint64_t r, uint64_t sf, uint64_t sqn, uint64_t we, uint64_t wr) {
    uint64_t c[4] = {e, r, sf, sqn}, w[4] = {we, wr, 0, 0};
    for (int i = 0; i < 4; i++) {
        __atomic_store_n(&lf_ix_charge[i], c[i], __ATOMIC_RELAXED);
        __atomic_store_n(&lf_ix_window[i], w[i], __ATOMIC_RELAXED);
    }
    return lean_box(0);
}

/* Check `id` starts a pass: it has used no index yet. */
LEAN_EXPORT lean_object *lf_ix_begin(uint64_t id) {
    if (id == 0) {
        lf_ix_reset(&lf_ix_install_uses);
        return lean_box(0);
    }
    for (int i = 0; i < LF_IX_SLOTS; i++)
        if (__atomic_load_n(&lf_ix_slots[i].id, __ATOMIC_ACQUIRE) == id) {
            lf_ix_reset(&lf_ix_slots[i]);
            return lean_box(0);
        }
    for (int i = 0; i < LF_IX_SLOTS; i++) {
        uint64_t z = 0;
        if (__atomic_load_n(&lf_ix_slots[i].id, __ATOMIC_ACQUIRE) != 0) continue;
        lf_ix_reset(&lf_ix_slots[i]);
        if (__atomic_compare_exchange_n(&lf_ix_slots[i].id, &z, id, 0, __ATOMIC_ACQ_REL, __ATOMIC_ACQUIRE))
            return lean_box(0);
    }
    return lean_box(0);
}

LEAN_EXPORT lean_object *lf_ix_end(uint64_t id) {
    if (id == 0) return lean_box(0);
    for (int i = 0; i < LF_IX_SLOTS; i++)
        if (__atomic_load_n(&lf_ix_slots[i].id, __ATOMIC_ACQUIRE) == id) __atomic_store_n(&lf_ix_slots[i].id, 0, __ATOMIC_RELEASE);
    return lean_box(0);
}

/* Check `id` used the indexes of `mask` (a command replayed from the store). */
LEAN_EXPORT lean_object *lf_ix_mark(uint64_t id, uint32_t mask) {
    lf_ix_uses *u = lf_ix_uses_of(id);
    lf_ix_lock(u);
    __atomic_fetch_or(&u->bits, mask, __ATOMIC_ACQ_REL);
    for (int i = 0; i < 4; i++)
        if (mask & (1u << i)) u->end[i] = 1;
    lf_ix_unlock(u);
    return lean_box(0);
}

/* The delay of branch `key` on stock's clock (call with the lock). */
static uint64_t *lf_ix_delay(lf_ix_uses *u, uint64_t key, uint64_t pos) {
    for (uint32_t j = 0; j < u->nbr; j++)
        if (u->brKey[j] == key) return &u->brDelay[j];
    uint64_t d = 0;
    if (key != 2) {
        /* a theorem body: the pool task starts when its command does, unless a build fills the pool */
        uint64_t spawn = 0, best = 0;
        uint32_t lo = u->ncmd > LF_IX_COMMANDS ? u->ncmd - LF_IX_COMMANDS : 0;
        for (uint32_t j = lo; j < u->ncmd; j++) {
            uint64_t p = u->cmdPos[j % LF_IX_COMMANDS];
            if (p <= pos && p >= best) {
                best = p;
                spawn = u->cmdTime[j % LF_IX_COMMANDS];
                d = u->cmdDelay[j % LF_IX_COMMANDS];
            }
        }
        if (spawn != 0) {
            uint64_t ready = spawn;
            for (uint32_t b = 0; b < u->nb && b < LF_IX_BUILDS; b++)
                if (u->bStart[b] <= spawn && spawn < u->bEnd[b] && u->bEnd[b] > ready) ready = u->bEnd[b];
            /* Inherit the command's simulated time even when no build still occupies the pool. */
            d += ready - spawn;
        }
    }
    static uint64_t spare;
    if (u->nbr >= LF_IX_BRANCHES) { spare = d; return &spare; }
    u->brKey[u->nbr] = key;
    u->brDelay[u->nbr] = d;
    return &u->brDelay[u->nbr++];
}

/* Check `id` starts elaborating a command at `pos` that names an index, in the commands' own branch. */
LEAN_EXPORT lean_object *lf_ix_command(uint64_t id, uint64_t pos) {
    lf_ix_uses *u = lf_ix_uses_of(id);
    lf_ix_lock(u);
    uint64_t now = lf_ix_now();
    uint64_t delay = *lf_ix_delay(u, 2, 0);
    uint64_t sn = now + delay;
    uint32_t k = u->ncmd++ % LF_IX_COMMANDS;
    u->cmdPos[k] = pos;
    u->cmdTime[k] = sn;
    u->cmdDelay[k] = delay;
    lf_ix_unlock(u);
    return lean_box(0);
}

/* Whether a use of index `bit` now might be charged (`lf_ix_first`): stock's clock runs no earlier than this. */
LEAN_EXPORT uint8_t lf_ix_open(uint32_t bit) {
    uint64_t id = lf_tm_current ? lf_tm_current() : 0;
    lf_ix_uses *u = lf_ix_uses_of(id);
    if (!(__atomic_load_n(&u->bits, __ATOMIC_ACQUIRE) & bit)) return 1;
    uint64_t e = __atomic_load_n(&u->end[__builtin_ctz(bit)], __ATOMIC_RELAXED);
    return e == 0 || lf_ix_now() < e;
}

/* The calling thread uses the indexes of `mask` in branch `branch` (0: the commands' own) at `pos`; those of
   `nonempty` hold a value. Returns the heartbeats stock would have spent building those of them that are
   installed and that its check had not built by then on stock's clock. */
LEAN_EXPORT uint64_t lf_ix_first(uint32_t mask, uint32_t nonempty, uint64_t branch, uint64_t pos) {
    uint64_t id = lf_tm_current ? lf_tm_current() : 0;
    lf_ix_uses *u = lf_ix_uses_of(id);
    lf_ix_lock(u);
    uint64_t now = lf_ix_now();
    uint64_t *delay = lf_ix_delay(u, branch ? branch : 2, pos);
    uint64_t sn = now + *delay;
    __atomic_fetch_or(&u->bits, mask, __ATOMIC_ACQ_REL);
    uint64_t n = 0;
    for (int i = 0; i < 4; i++) {
        uint32_t b = 1u << i;
        if (!(mask & b) || (u->end[i] != 0 && sn >= u->end[i])) continue;
        uint64_t w = __atomic_load_n(&lf_ix_window[i], __ATOMIC_RELAXED);
        if (u->end[i] == 0 || sn + w < u->end[i]) u->end[i] = sn + w;
        if (!(nonempty & b)) continue;
        n += __atomic_load_n(&lf_ix_charge[i], __ATOMIC_RELAXED);
        if (w == 0) continue;
        if (u->nb < LF_IX_BUILDS) {
            u->bStart[u->nb] = sn;
            u->bEnd[u->nb++] = sn + w;
        }
        *delay += w;
        sn += w;
    }
    lf_ix_unlock(u);
    return n;
}

static uint64_t lf_ix_hb(void) {
    lean_object *n = lean_io_get_num_heartbeats();
    uint64_t v = lean_uint64_of_nat(n);
    lean_dec(n);
    return v;
}

LEAN_EXPORT lean_object *lf_ix_set_refs(lean_object *exact, lean_object *rw, lean_object *sf, lean_object *sqn) {
    lf_ix_exact_ref = exact;
    lf_ix_rw_ref = rw;
    lf_ix_sf_ref = sf;
    lf_ix_sqn_ref = sqn;
    return lean_box(0);
}

LEAN_EXPORT lean_object *lf_ix_set_measuring(uint8_t on) {
    lf_ix_measuring = on;
    return lean_box(0);
}

static int lf_ix_nonempty(lean_object *ref) {
    if (!ref) return 0;
    lean_object *v = lean_st_ref_get(ref);
    int r = !lean_is_scalar(v);
    lean_dec(v);
    return r;
}

static void lf_ix_suggestions(uint32_t mask) {
    uint64_t id = lf_tm_current ? lf_tm_current() : 0;
    if ((__atomic_load_n(&lf_ix_uses_of(id)->bits, __ATOMIC_ACQUIRE) & mask) == mask) return;
    uint32_t ne = (lf_ix_nonempty(lf_ix_sf_ref) ? LF_IX_SF : 0) | (lf_ix_nonempty(lf_ix_sqn_ref) ? LF_IX_SQN : 0);
    uint64_t n = lf_ix_first(mask, ne, 0, 0);
    if (n) lean_io_set_heartbeats(lean_uint64_to_nat(lf_ix_hb() + n));
}

/* Each export owns its imported/local cache values. Fields 2/3 identify the global refs and field 4
   links nested scopes. writeModule's export callbacks run on the calling thread. */
static __thread o lf_ix_export_scope;

/* The premise selectors' first uses (static link: their callers are MePo.c.o and SineQuaNon.c.o).
   Outside export, the first symbolFrequency call stands for both selector maps' first uses. */
extern o __real_l_Lean_LibrarySuggestions_symbolFrequency___redArg(o, o) __attribute__((weak));
extern o __real_l_Lean_LibrarySuggestions_symbolFrequencyMap___redArg(o) __attribute__((weak));
extern o __real_lean_st_ref_get(o) __attribute__((weak));
extern o __real_lean_st_ref_set(o, o) __attribute__((weak));

/* The cached getters can be inlined into stock callers; their runtime ref operations remain external
   calls. Outside export these wrappers allocate nothing and touch no charge state. */
static int lf_ix_export_ref_slot(o ref) {
    if (!lf_ix_export_scope) return -1;
    if (ref == lean_ctor_get(lf_ix_export_scope, 2)) return 0;
    if (ref == lean_ctor_get(lf_ix_export_scope, 3)) return 1;
    return -1;
}

LEAN_EXPORT o __wrap_lean_st_ref_get(o ref) {
    int slot = lf_ix_export_ref_slot(ref);
    if (slot >= 0) {
        o cached = lean_ctor_get(lf_ix_export_scope, slot);
        lean_inc(cached);
        return cached;
    }
    return __real_lean_st_ref_get(ref);
}

LEAN_EXPORT o __wrap_lean_st_ref_set(o ref, o value) {
    int slot = lf_ix_export_ref_slot(ref);
    if (slot >= 0) {
        o old = lean_ctor_get(lf_ix_export_scope, slot);
        lean_ctor_set(lf_ix_export_scope, slot, value);
        lean_dec(old);
        return lean_box(0);
    }
    return __real_lean_st_ref_set(ref, value);
}

LEAN_EXPORT o __wrap_l_Lean_LibrarySuggestions_symbolFrequency___redArg(o n, o s) {
    if (!lf_ix_export_scope) lf_ix_suggestions(LF_IX_SF | LF_IX_SQN);
    return __real_l_Lean_LibrarySuggestions_symbolFrequency___redArg(n, s);
}

LEAN_EXPORT o __wrap_l_Lean_LibrarySuggestions_symbolFrequencyMap___redArg(o s) {
    if (!lf_ix_export_scope) lf_ix_suggestions(LF_IX_SF);
    return __real_l_Lean_LibrarySuggestions_symbolFrequencyMap___redArg(s);
}

LEAN_EXPORT uint8_t lf_ix_wrapped(void) {
    return lf_dt_wrapped() && &__real_l_Lean_LibrarySuggestions_symbolFrequency___redArg != 0 &&
           &__real_l_Lean_LibrarySuggestions_symbolFrequencyMap___redArg != 0;
}

/* What stock's `symbolFrequencyMap` (which 0) and `sineQuaNonTriggerMap` (1) cost on their first call in a
   process beyond a later call, over `env`: the same calls as the compiled stock functions make when their
   reference is empty (SymbolFrequency.c, SineQuaNon.c of Lean 4.33.1), measured; plus the two cells the
   empty branch makes against the one of the other branch, and the closed term the empty branch makes
   once per process. */
extern o l_Array_instInhabited(o) __attribute__((weak));
extern o l_Lean_PersistentEnvExtension_getState___redArg(o, o, o, o, o) __attribute__((weak));
extern o l___private_Init_Data_Array_Basic_0__Array_foldlMUnsafe_fold___at___00Lean_LibrarySuggestions_symbolFrequencyMap_spec__2(
    o, size_t, size_t, o) __attribute__((weak));
extern o l___private_Init_Data_Array_Basic_0__Array_foldlMUnsafe_fold___at___00__private_Lean_LibrarySuggestions_SineQuaNon_0__Lean_LibrarySuggestions_SineQuaNon_sineQuaNonTriggerMap_spec__1(
    o, size_t, size_t, o) __attribute__((weak));

/* No global cache read/write, and no lf_ix_first: exporting is not a tactic's first index use. */
LEAN_EXPORT uint8_t lf_ix_export_begin(b_lean_obj_arg ext, b_lean_obj_arg env,
                                      b_lean_obj_arg sf_ref, b_lean_obj_arg local_ref) {
    if (!__real_l_Lean_LibrarySuggestions_symbolFrequency___redArg ||
        !__real_l_Lean_LibrarySuggestions_symbolFrequencyMap___redArg ||
        !__real_lean_st_ref_get || !__real_lean_st_ref_set ||
        !l_Array_instInhabited || !l_Lean_PersistentEnvExtension_getState___redArg ||
        !l___private_Init_Data_Array_Basic_0__Array_foldlMUnsafe_fold___at___00Lean_LibrarySuggestions_symbolFrequencyMap_spec__2)
        return 0;
    o inh = l_Array_instInhabited(lean_box(0));
    o mode = lean_ctor_get(lean_ctor_get(ext, 0), 2);
    lean_inc(env);
    o arr = l_Lean_PersistentEnvExtension_getState___redArg(inh, ext, env, mode, lean_box(0));
    size_t sz = lean_array_size(arr);
    o map = sz == 0 ? lean_box(1) :
        l___private_Init_Data_Array_Basic_0__Array_foldlMUnsafe_fold___at___00Lean_LibrarySuggestions_symbolFrequencyMap_spec__2(
            arr, 0, sz, lean_box(1));
    lean_dec(arr);
    lean_dec(inh);
    o some = lean_alloc_ctor(1, 1, 0);
    lean_ctor_set(some, 0, map);
    o scope = lean_alloc_ctor(0, 5, 0);
    lean_ctor_set(scope, 0, some);
    lean_ctor_set(scope, 1, lean_box(0));
    lean_inc(sf_ref);
    lean_ctor_set(scope, 2, sf_ref);
    lean_inc(local_ref);
    lean_ctor_set(scope, 3, local_ref);
    lean_ctor_set(scope, 4, lf_ix_export_scope ? lf_ix_export_scope : lean_box(0));
    lf_ix_export_scope = scope;
    return 1;
}

LEAN_EXPORT o lf_ix_export_end(void) {
    o scope = lf_ix_export_scope;
    o prev = lean_ctor_get(scope, 4);
    lean_inc(prev);
    lf_ix_export_scope = lean_is_scalar(prev) ? 0 : prev;
    lean_dec(scope);
    return lean_box(0);
}

LEAN_EXPORT uint64_t lf_ix_measure_fold(uint32_t which, b_lean_obj_arg ext, b_lean_obj_arg env) {
    if (!l_Array_instInhabited || !l_Lean_PersistentEnvExtension_getState___redArg) return 0;
    o (*fold)(o, size_t, size_t, o) =
        which == 0
            ? l___private_Init_Data_Array_Basic_0__Array_foldlMUnsafe_fold___at___00Lean_LibrarySuggestions_symbolFrequencyMap_spec__2
            : l___private_Init_Data_Array_Basic_0__Array_foldlMUnsafe_fold___at___00__private_Lean_LibrarySuggestions_SineQuaNon_0__Lean_LibrarySuggestions_SineQuaNon_sineQuaNonTriggerMap_spec__1;
    if (!fold) return 0;
    uint64_t h0 = lf_ix_hb();
    o inh = l_Array_instInhabited(lean_box(0));
    uint64_t once = lf_ix_hb() - h0;
    o mode = lean_ctor_get(lean_ctor_get(ext, 0), 2);
    lean_inc(env);
    h0 = lf_ix_hb();
    o arr = l_Lean_PersistentEnvExtension_getState___redArg(inh, ext, env, mode, lean_box(0));
    size_t sz = lean_array_size(arr);
    o m = sz == 0 ? lean_box(1) : fold(arr, 0, sz, lean_box(1));
    lean_dec(arr);
    uint64_t h1 = lf_ix_hb();
    lean_dec(m);
    lean_dec(inh);
    return (h1 - h0) + 1 + once;
}
