/* The kernel-accept cache (Leanfast/DeclCache.lean): the hook on the elaborator's kernel entry, the
   in-memory table, SHA-256, and per-check counters.

   Every declaration the elaborator gives the kernel goes through `lean_elab_add_decl`
   (Lean.Environment.addDeclCheck). The hook `lf_dc_hook` replaces it in two ways:
   - static link (LF_STATIC_LEAN=1): `-Wl,--wrap=lean_elab_add_decl` sends the callers (Environment.c.o in
     libLean.a; the definition is in elab_environment.cpp.o of libleancpp.a) to `__wrap_lean_elab_add_decl`,
     and `__real_lean_elab_add_decl` is the stock function;
   - libleanshared (x86-64 Linux, pinned toolchain only): it is linked -Bsymbolic, so its two call sites
     (in addDeclCheck._boxed and Environment.addDeclCore) are pointed at a jump stub to the hook, as
     embed/shim/lf_taskhook.c does for alloc_task; the stock function stays as it is and is what a miss calls.
   Elsewhere nothing is installed and the cache stays off.

   The table never takes a lock: slots are claimed with a compare-and-swap, a result is published with one,
   and waiters sleep on a futex word with a time bound (Linux; elsewhere they do not wait).
   The toolchain's compiler ships without libc headers, hence the prototypes. */
#include <lean/lean.h>
#include <stdint.h>
#include <stdatomic.h>

extern void *dlsym(void *handle, const char *name);
extern void *mmap(void *addr, size_t len, int prot, int flags, int fd, long off);
extern int mprotect(void *addr, size_t len, int prot);
extern long sysconf(int name);
extern void *calloc(size_t, size_t);
extern void *malloc(size_t);
extern void free(void *);
extern long syscall(long, ...);
#define memcpy __builtin_memcpy
#define memcmp __builtin_memcmp

typedef lean_object *(*lf_add_fn)(lean_object *, size_t, size_t, lean_object *, lean_object *);

static lf_add_fn lf_real;
static int lf_dc_mode = -1;   /* -1 not installed, 1 linker wrap, 2 patched call sites */
static int lf_dc_on = 0;

extern lean_object *lf_decl_add(lean_object *env, size_t hb, size_t rd, lean_object *decl, lean_object *tk,
                                uint64_t a0, uint64_t k0);
extern lean_object *lean_io_get_num_heartbeats(void);
extern lean_object *lean_io_set_heartbeats(lean_object *);

/* Two counters: the allocation heartbeats (`IO.getNumHeartbeats`, what `maxHeartbeats` limits in Lean code)
   and the kernel's (runtime/interrupt.cpp), which `check_heartbeat` counts since the pool task started and
   compares with `maxHeartbeats` * 1000: the kernel's deterministic timeout. */
static uint64_t lf_hb_get(void) { return lean_uint64_of_nat_mk(lean_io_get_num_heartbeats()); }
static void lf_hb_set(uint64_t v) { lean_io_set_heartbeats(lean_uint64_to_nat(v)); }

/* The kernel's counter is a static thread-local without accessors; its offset from the thread pointer is
   read off the code of the exported `lean::inc_heartbeat()` (lf_kb_find), on x86-64 Linux only. */
static long lf_kb_off;
static size_t *lf_kb_ptr(void) {
    char *tp;
#if defined(__linux__) && defined(__x86_64__)
    __asm__("mov %%fs:0, %0" : "=r"(tp));
#else
    tp = 0;
#endif
    return (size_t *)(tp + lf_kb_off);
}
static lean_object *lf_dc_hook(lean_object *env, size_t hb, size_t rd, lean_object *decl, lean_object *tk) {
    if (!lf_dc_on) return lf_real(env, hb, rd, decl, tk);
    uint64_t a0 = lf_hb_get();
    size_t *kp = lf_kb_ptr();
    uint64_t k0 = *kp;
    /* borrowed here, owned by an exported Lean function */
    lean_inc(decl);
    lean_inc(tk);
    lean_object *p = lf_decl_add(env, hb, rd, decl, tk, a0, k0);
    lean_object *r = lean_ctor_get(p, 0);
    lean_object *q = lean_ctor_get(p, 1);
    uint64_t a1 = lean_unbox_uint64(lean_ctor_get(q, 0));
    uint64_t k1 = lean_unbox_uint64(lean_ctor_get(q, 1));
    lean_inc(r);
    lean_dec(p);
    /* last, after everything the cache allocated: the caller sees what the kernel would have left */
    lf_hb_set(a1);
    *kp = k1;
    return r;
}

/* Present only when linked with --wrap=lean_elab_add_decl. */
extern lean_object *__real_lean_elab_add_decl(lean_object *, size_t, size_t, lean_object *, lean_object *)
    __attribute__((weak));

LEAN_EXPORT lean_object *__wrap_lean_elab_add_decl(lean_object *env, size_t hb, size_t rd, lean_object *decl,
                                                   lean_object *tk) {
    if (!lf_dc_on) return __real_lean_elab_add_decl(env, hb, rd, decl, tk);
    return lf_dc_hook(env, hb, rd, decl, tk);
}

/* `realIO`: the stock kernel entry from counters `a0`, `k0` (decl and tk borrowed, env owned, as
   lean_elab_add_decl), and the counters it leaves. */
LEAN_EXPORT lean_object *lf_dc_real_io(lean_object *env, size_t hb, size_t rd, b_lean_obj_arg decl, b_lean_obj_arg tk,
                                       uint64_t a0, uint64_t k0) {
    size_t *kp = lf_kb_ptr();
    lf_hb_set(a0);
    *kp = k0;
    lean_object *r = lf_real(env, hb, rd, decl, tk);
    uint64_t a1 = lf_hb_get();
    uint64_t k1 = *kp;
    lean_object *q = lean_alloc_ctor(0, 2, 0);
    lean_ctor_set(q, 0, lean_box_uint64(a1));
    lean_ctor_set(q, 1, lean_box_uint64(k1));
    lean_object *p = lean_alloc_ctor(0, 2, 0);
    lean_ctor_set(p, 0, r);
    lean_ctor_set(p, 1, q);
    return p;
}

/* `kernelIO`: the kernel's own entry (`Kernel.Environment.addDeclCore`; kenv owned, decl and tk borrowed),
   whether it accepted, and the kernel and allocation heartbeats it used. */
extern lean_object *lean_add_decl(lean_object *, size_t, size_t, b_lean_obj_arg, b_lean_obj_arg);
LEAN_EXPORT lean_object *lf_dc_kernel_io(lean_object *kenv, size_t hb, size_t rd, b_lean_obj_arg decl,
                                         b_lean_obj_arg tk) {
    size_t *kp = lf_kb_ptr();
    uint64_t a0 = lf_hb_get();
    uint64_t k0 = *kp;
    lean_object *r = lean_add_decl(kenv, hb, rd, decl, tk);
    uint64_t k1 = *kp;
    uint64_t a1 = lf_hb_get();
    uint8_t ok = lean_ptr_tag(r) == 1;
    lean_dec(r);
    lean_object *q = lean_alloc_ctor(0, 2, 0);
    lean_ctor_set(q, 0, lean_box_uint64(k1 - k0));
    lean_ctor_set(q, 1, lean_box_uint64(a1 - a0));
    lean_object *p = lean_alloc_ctor(0, 2, 0);
    lean_ctor_set(p, 0, lean_box(ok));
    lean_ctor_set(p, 1, q);
    return p;
}

LEAN_EXPORT uint64_t lf_dc_kb_get(void) { return *lf_kb_ptr(); }
LEAN_EXPORT lean_object *lf_dc_kb_set(uint64_t v) { *lf_kb_ptr() = v; return lean_box(0); }

#if defined(__linux__) && defined(__x86_64__)
#define PROT_READ 1
#define PROT_WRITE 2
#define PROT_EXEC 4
#define MAP_PRIVATE 0x02
#define MAP_ANONYMOUS 0x20
#define MAP_FIXED_NOREPLACE 0x100000
#define MAP_FAILED ((void *)-1)
#define _SC_PAGESIZE 30
#define RTLD_DEFAULT ((void *)0)

static int32_t rel32(const uint8_t *p) {
    int32_t v;
    memcpy(&v, p, 4);
    return v;
}

/* The call sites, as objdump shows them in the pinned libleanshared (4.33.1, 819816b2). */
static const struct { const char *fn; size_t off; } lf_sites[] = {
    {"l___private_Lean_Environment_0__Lean_Environment_addDeclCheck___boxed", 0x39},
    {"l_Lean_Environment_addDeclCore", 0x435},
};

static int lf_patch_dynamic(void) {
    uint8_t *target = dlsym(RTLD_DEFAULT, "lean_elab_add_decl");
    if (!target) return 1;
    uint8_t *sites[2];
    for (int i = 0; i < 2; i++) {
        uint8_t *fn = dlsym(RTLD_DEFAULT, lf_sites[i].fn);
        if (!fn) return 1;
        uint8_t *s = fn + lf_sites[i].off;
        if (s[0] != 0xe8 || s + 5 + rel32(s + 1) != target) return 1;
        sites[i] = s;
    }
    long page = sysconf(_SC_PAGESIZE);
    uint8_t *stub = MAP_FAILED;
    for (intptr_t d = 1 << 20; d < ((intptr_t)7 << 28) && stub == MAP_FAILED; d += 1 << 20) {
        for (int up = 0; up < 2 && stub == MAP_FAILED; up++) {
            uintptr_t at = up ? (uintptr_t)sites[0] + d : (uintptr_t)sites[0] - d;
            void *p = mmap((void *)(at & ~(uintptr_t)(page - 1)), page, PROT_READ | PROT_WRITE,
                           MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED_NOREPLACE, -1, 0);
            if (p != MAP_FAILED) stub = p;
        }
    }
    if (stub == MAP_FAILED) return 2;
    for (int i = 0; i < 2; i++) {
        intptr_t off = (intptr_t)stub - (intptr_t)(sites[i] + 5);
        if (off != (int32_t)off) return 2;
    }
    /* movabs rax, lf_dc_hook; jmp rax */
    uint64_t to = (uint64_t)(uintptr_t)lf_dc_hook;
    stub[0] = 0x48;
    stub[1] = 0xb8;
    memcpy(stub + 2, &to, 8);
    stub[10] = 0xff;
    stub[11] = 0xe0;
    if (mprotect(stub, page, PROT_READ | PROT_EXEC) != 0) return 3;
    lf_real = (lf_add_fn)target;
    for (int i = 0; i < 2; i++) {
        uint8_t *pg = (uint8_t *)((uintptr_t)sites[i] & ~(uintptr_t)(page - 1));
        size_t span = (size_t)(sites[i] + 5 - pg) > (size_t)page ? 2 * page : page;
        if (mprotect(pg, span, PROT_READ | PROT_WRITE | PROT_EXEC) != 0) return 3;
        int32_t off = (int32_t)((intptr_t)stub - (intptr_t)(sites[i] + 5));
        memcpy(sites[i] + 1, &off, 4);
        mprotect(pg, span, PROT_READ | PROT_EXEC);
    }
    return 0;
}

/* `incq %fs:(%rax)` after loading the offset from the GOT (libleanshared, initial-exec TLS), or
   `incq %fs:OFF` (linked into the executable, local-exec TLS). */
static int lf_kb_find(void) {
    uint8_t *p = dlsym(RTLD_DEFAULT, "_ZN4lean13inc_heartbeatEv");
    if (!p) return 0;
    if (p[0] == 0xf3 && p[1] == 0x0f && p[2] == 0x1e && p[3] == 0xfa) p += 4;
    static const uint8_t ie[4] = {0x64, 0x48, 0xff, 0x00}, le[5] = {0x64, 0x48, 0xff, 0x04, 0x25};
    if (p[0] == 0x48 && p[1] == 0x8b && p[2] == 0x05 && memcmp(p + 7, ie, 4) == 0) {
        int64_t off;
        memcpy(&off, p + 7 + rel32(p + 3), 8);
        lf_kb_off = (long)off;
    } else if (memcmp(p, le, 5) == 0) {
        lf_kb_off = (long)rel32(p + 5);
    } else {
        return 0;
    }
    return 1;
}

static void lf_futex_wait(_Atomic uint32_t *w, uint32_t seen, uint64_t ns) {
    struct { long s, ns; } ts = {(long)(ns / 1000000000u), (long)(ns % 1000000000u)};
    syscall(202 /* futex */, w, 0 /* FUTEX_WAIT */, seen, &ts, 0, 0);
}
static void lf_futex_wake(_Atomic uint32_t *w) { syscall(202, w, 1 /* FUTEX_WAKE */, 0x7fffffff, 0, 0, 0); }
#define LF_CAN_WAIT 1
#else
static int lf_patch_dynamic(void) { return 4; }
static int lf_kb_find(void) { return 0; }
static void lf_futex_wake(_Atomic uint32_t *w) { (void)w; }
#define LF_CAN_WAIT 0
#endif

/* Installs the hook once, before any check; 0 when the hook is in place (`enable` then turns it on). */
static lean_external_class *lf_cell_class;
static void lf_cell_finalize(void *p);
static void lf_cell_foreach(void *p, b_lean_obj_arg f);

static uint32_t lf_install(void) {
    if (!lf_cell_class) lf_cell_class = lean_register_external_class(lf_cell_finalize, lf_cell_foreach);
    if (lf_dc_mode > 0) return 0;
    if (!lf_kb_find()) return 5;
    if (&__real_lean_elab_add_decl != 0) {
        lf_real = __real_lean_elab_add_decl;
        lf_dc_mode = 1;
        return 0;
    }
    int r = lf_patch_dynamic();
    if (r == 0) lf_dc_mode = 2;
    return (uint32_t)r;
}

LEAN_EXPORT uint32_t lf_dc_install(void) {
    return lf_install();
}

LEAN_EXPORT uint32_t lf_dc_mode_get(void) {
    return lf_dc_mode < 0 ? 0 : (uint32_t)lf_dc_mode;
}

LEAN_EXPORT lean_object *lf_dc_enable(uint8_t on) {
    lf_dc_on = on && lf_dc_mode > 0;
    return lean_box(0);
}

/* ---- SHA-256 (FIPS 180-4) ---- */
static const uint32_t K256[64] = {
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2};

#define ROR(x, n) (((x) >> (n)) | ((x) << (32 - (n))))

static void sha256_block(uint32_t h[8], const uint8_t *p) {
    uint32_t w[64];
    for (int i = 0; i < 16; i++)
        w[i] = (uint32_t)p[4 * i] << 24 | (uint32_t)p[4 * i + 1] << 16 | (uint32_t)p[4 * i + 2] << 8 | p[4 * i + 3];
    for (int i = 16; i < 64; i++) {
        uint32_t s0 = ROR(w[i - 15], 7) ^ ROR(w[i - 15], 18) ^ (w[i - 15] >> 3);
        uint32_t s1 = ROR(w[i - 2], 17) ^ ROR(w[i - 2], 19) ^ (w[i - 2] >> 10);
        w[i] = w[i - 16] + s0 + w[i - 7] + s1;
    }
    uint32_t a = h[0], b = h[1], c = h[2], d = h[3], e = h[4], f = h[5], g = h[6], k = h[7];
    for (int i = 0; i < 64; i++) {
        uint32_t t1 = k + (ROR(e, 6) ^ ROR(e, 11) ^ ROR(e, 25)) + ((e & f) ^ (~e & g)) + K256[i] + w[i];
        uint32_t t2 = (ROR(a, 2) ^ ROR(a, 13) ^ ROR(a, 22)) + ((a & b) ^ (a & c) ^ (b & c));
        k = g; g = f; f = e; e = d + t1; d = c; c = b; b = a; a = t1 + t2;
    }
    h[0] += a; h[1] += b; h[2] += c; h[3] += d; h[4] += e; h[5] += f; h[6] += g; h[7] += k;
}

static void sha256(const uint8_t *m, size_t n, uint8_t out[32]) {
    uint32_t h[8] = {0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19};
    size_t i = 0;
    for (; i + 64 <= n; i += 64) sha256_block(h, m + i);
    uint8_t tail[128] = {0};
    size_t r = n - i;
    memcpy(tail, m + i, r);
    tail[r] = 0x80;
    size_t tl = r + 1 + 8 <= 64 ? 64 : 128;
    uint64_t bits = (uint64_t)n * 8;
    for (int j = 0; j < 8; j++) tail[tl - 1 - j] = (uint8_t)(bits >> (8 * j));
    sha256_block(h, tail);
    if (tl == 128) sha256_block(h, tail + 64);
    for (int j = 0; j < 8; j++) {
        out[4 * j] = (uint8_t)(h[j] >> 24); out[4 * j + 1] = (uint8_t)(h[j] >> 16);
        out[4 * j + 2] = (uint8_t)(h[j] >> 8); out[4 * j + 3] = (uint8_t)h[j];
    }
}

LEAN_EXPORT lean_object *lf_dc_sha256(b_lean_obj_arg ba) {
    lean_object *r = lean_alloc_sarray(1, 32, 32);
    sha256(lean_sarray_cptr(ba), lean_sarray_size(ba), lean_sarray_cptr(r));
    return r;
}

/* ---- the table ---- */
typedef struct { uint64_t k, a, ms; } lf_result;
typedef struct {
    uint8_t key[32];
    _Atomic(lf_result *) res;        /* set once: the kernel accepted it */
    _Atomic uint64_t pending_ns;     /* when a check started on it, 0 if none is known to be running */
    _Atomic uint32_t gen;            /* bumped on every publish or failure; waiters sleep on it */
} lf_entry;

#define LF_SLOTS (1u << 20)
#define LF_PROBES 64
static _Atomic(lf_entry *) lf_table[LF_SLOTS];

/* The entry of `key`, inserted when absent. Bit 0 set: this call claimed it (it is now pending under `now`).
   0: no room within LF_PROBES slots. */
static size_t lf_begin(b_lean_obj_arg key, uint64_t now, uint64_t stale_ns) {
    const uint8_t *k = lean_sarray_cptr(key);
    uint64_t h;
    memcpy(&h, k, 8);
    lf_entry *fresh = 0;
    for (uint32_t i = 0; i < LF_PROBES; i++) {
        _Atomic(lf_entry *) *slot = &lf_table[(h + i) & (LF_SLOTS - 1)];
        lf_entry *e = atomic_load_explicit(slot, memory_order_acquire);
        if (!e) {
            if (!fresh) {
                fresh = calloc(1, sizeof(lf_entry));
                if (!fresh) return 0;
                memcpy(fresh->key, k, 32);
                atomic_store_explicit(&fresh->pending_ns, now, memory_order_relaxed);
            }
            lf_entry *expected = 0;
            if (atomic_compare_exchange_strong_explicit(slot, &expected, fresh, memory_order_acq_rel,
                                                        memory_order_acquire))
                return (size_t)fresh | 1;
            e = expected;
        }
        if (memcmp(e->key, k, 32) != 0) continue;
        if (fresh) free(fresh);
        if (atomic_load_explicit(&e->res, memory_order_acquire)) return (size_t)e;
        uint64_t p = atomic_load_explicit(&e->pending_ns, memory_order_acquire);
        if ((p == 0 || now - p > stale_ns) &&
            atomic_compare_exchange_strong_explicit(&e->pending_ns, &p, now, memory_order_acq_rel, memory_order_acquire))
            return (size_t)e | 1;
        return (size_t)e;
    }
    if (fresh) free(fresh);
    return 0;
}

LEAN_EXPORT size_t lf_dc_begin(b_lean_obj_arg key, uint64_t now, uint64_t stale_ns) {
    return lf_begin(key, now, stale_ns);
}

static lf_entry *E(size_t e) { return (lf_entry *)(e & ~(size_t)1); }

LEAN_EXPORT uint8_t lf_dc_done(size_t e) {
    return atomic_load_explicit(&E(e)->res, memory_order_acquire) != 0;
}
LEAN_EXPORT uint64_t lf_dc_k(size_t e) {
    lf_result *r = atomic_load_explicit(&E(e)->res, memory_order_acquire);
    return r ? r->k : 0;
}
LEAN_EXPORT uint64_t lf_dc_a(size_t e) {
    lf_result *r = atomic_load_explicit(&E(e)->res, memory_order_acquire);
    return r ? r->a : 0;
}
LEAN_EXPORT uint64_t lf_dc_ms(size_t e) {
    lf_result *r = atomic_load_explicit(&E(e)->res, memory_order_acquire);
    return r ? r->ms : 0;
}

/* Sleeps until the entry is published, its check fails, or `ns` pass. */
LEAN_EXPORT lean_object *lf_dc_wait(size_t e, uint64_t ns) {
#if LF_CAN_WAIT
    lf_entry *x = E(e);
    uint32_t g = atomic_load_explicit(&x->gen, memory_order_acquire);
    if (!atomic_load_explicit(&x->res, memory_order_acquire) && atomic_load_explicit(&x->pending_ns, memory_order_acquire))
        lf_futex_wait(&x->gen, g, ns);
#else
    (void)e; (void)ns;
#endif
    return lean_box(0);
}

/* First result wins; the others are dropped. */
LEAN_EXPORT lean_object *lf_dc_publish(size_t e, uint64_t k, uint64_t a, uint64_t ms) {
    lf_entry *x = E(e);
    lf_result *r = malloc(sizeof(lf_result));
    if (r) {
        r->k = k; r->a = a; r->ms = ms;
        lf_result *none = 0;
        if (!atomic_compare_exchange_strong_explicit(&x->res, &none, r, memory_order_acq_rel, memory_order_acquire))
            free(r);
    }
    atomic_store_explicit(&x->pending_ns, 0, memory_order_release);
    atomic_fetch_add_explicit(&x->gen, 1, memory_order_acq_rel);
    lf_futex_wake(&x->gen);
    return lean_box(0);
}

LEAN_EXPORT lean_object *lf_dc_fail(size_t e) {
    lf_entry *x = E(e);
    atomic_store_explicit(&x->pending_ns, 0, memory_order_release);
    atomic_fetch_add_explicit(&x->gen, 1, memory_order_acq_rel);
    lf_futex_wake(&x->gen);
    return lean_box(0);
}

/* ---- per-check counters: an external object, so that late kernel tasks keep it alive ---- */
#define LF_CELL_N 14
static void lf_cell_finalize(void *p) { free(p); }
static void lf_cell_foreach(void *p, b_lean_obj_arg f) { (void)p; (void)f; }

LEAN_EXPORT lean_object *lf_dc_cell_new(void) {
    _Atomic uint64_t *c = calloc(LF_CELL_N, sizeof(uint64_t));
    return lean_alloc_external(lf_cell_class, c);
}
LEAN_EXPORT lean_object *lf_dc_cell_add(b_lean_obj_arg cell, uint32_t i, uint64_t v) {
    if (i < LF_CELL_N) atomic_fetch_add_explicit(&((_Atomic uint64_t *)lean_get_external_data(cell))[i], v, memory_order_relaxed);
    return lean_box(0);
}
LEAN_EXPORT uint64_t lf_dc_cell_get(b_lean_obj_arg cell, uint32_t i) {
    uint64_t v = i < LF_CELL_N ? atomic_load_explicit(&((_Atomic uint64_t *)lean_get_external_data(cell))[i], memory_order_relaxed) : 0;
    return v;
}
