/* Native code of library modules (Leanfast/Native.lean, docs/native-libs.md): the two questions the
   patched IR interpreter asks (embed/runtime/lean-819816b-interp-native-lib.patch), the loader, and
   the calls into a library's constant initializers.

   Nothing here takes a lock. The library ranges are written before they are counted and never
   change afterwards. A section that must run library code interpreted ("interpret only") is marked
   on the calling thread, and, where the runtime carries a check tag per thread and task
   (lean_task_check_get, embed/runtime/lean-819816b-task-check-tag.patch), by that tag in a slot
   table, so that tasks started inside the section, on whatever thread, are covered too.
   The toolchain's compiler ships without libc headers, hence the prototypes. */
#include <lean/lean.h>
#include <stdint.h>
#include <stdatomic.h>

extern void *dlopen(const char *path, int flags);
extern void *dlsym(void *handle, const char *name);
extern char *dlerror(void);
extern int sched_yield(void);
#define LF_RTLD_NOW 2
#define LF_RTLD_GLOBAL 0x100

/* <link.h>, 64-bit ELF */
typedef struct { uint32_t p_type, p_flags; uint64_t p_offset, p_vaddr, p_paddr, p_filesz, p_memsz, p_align; } lf_phdr;
struct lf_phdr_info { uint64_t dlpi_addr; const char *dlpi_name; const lf_phdr *dlpi_phdr; uint16_t dlpi_phnum; };
extern int dl_iterate_phdr(int (*cb)(struct lf_phdr_info *, size_t, void *), void *data);

#define LF_MAX_LIBS 16
static struct { uintptr_t lo, hi; void *handle; } lf_libs[LF_MAX_LIBS];
static _Atomic int lf_nlibs;

uint8_t lf_native_in_lib(void *addr) {
  int n = atomic_load_explicit(&lf_nlibs, memory_order_acquire);
  for (int i = 0; i < n; i++)
    if ((uintptr_t)addr >= lf_libs[i].lo && (uintptr_t)addr < lf_libs[i].hi) return 1;
  return 0;
}

extern uint64_t lean_task_check_get(void) __attribute__((weak));
extern uint64_t lean_task_check_set(uint64_t) __attribute__((weak));

#define LF_SLOTS 256
static _Atomic uint64_t lf_slots[LF_SLOTS];
static _Atomic int lf_active;
static _Thread_local unsigned lf_tl_interp;
/* ids for sections entered on a thread without a tag; the host's own ids are small */
static _Atomic uint64_t lf_own_id = (uint64_t)1 << 62;

uint8_t lf_native_interp_only(void) {
  if (lf_tl_interp) return 1;
  if (!atomic_load_explicit(&lf_active, memory_order_acquire) || !lean_task_check_get) return 0;
  uint64_t id = lean_task_check_get();
  if (!id) return 0;
  for (int i = 0; i < LF_SLOTS; i++)
    if (atomic_load_explicit(&lf_slots[i], memory_order_relaxed) == id) return 1;
  return 0;
}

/* enter : BaseIO UInt64. The token to give to `leave`: slot + 1 in the low 16 bits, bit 16 set when
   the section gave the thread a tag of its own. */
LEAN_EXPORT uint64_t lf_native_interp_enter(void) {
  lf_tl_interp++;
  if (!lean_task_check_get) return 0;
  uint64_t id = lean_task_check_get(), own = 0;
  if (!id && lean_task_check_set) {
    id = atomic_fetch_add(&lf_own_id, 1);
    lean_task_check_set(id);
    own = 1 << 16;
  }
  if (!id) return 0;
  for (;;) {
    for (int i = 0; i < LF_SLOTS; i++) {
      uint64_t free_ = 0;
      if (atomic_compare_exchange_strong(&lf_slots[i], &free_, id)) {
        atomic_fetch_add(&lf_active, 1);
        return own | (uint64_t)(i + 1);
      }
    }
    sched_yield();
  }
}

LEAN_EXPORT lean_object *lf_native_interp_leave(uint64_t token) {
  lf_tl_interp--;
  unsigned slot = token & 0xffff;
  if (slot) {
    atomic_store(&lf_slots[slot - 1], 0);
    atomic_fetch_sub(&lf_active, 1);
  }
  if (token & (1 << 16)) lean_task_check_set(0);
  return lean_box(0);
}

/* Whether the interpreter of this executable narrows its symbol lookups (the patch is linked in) and
   the runtime carries check tags (without them an interpret-only section would not cover its tasks). */
LEAN_EXPORT uint8_t lf_native_supported(void) {
  return dlsym(0, "lean_lf_native_interp_support") != 0 && lean_task_check_get && lean_task_check_set;
}

struct lf_find { uintptr_t addr, lo, hi; int found; };
/* the object one of whose segments contains `addr`: the bounds of all its segments */
static int lf_find_cb(struct lf_phdr_info *info, size_t size, void *data) {
  struct lf_find *f = (struct lf_find *)data;
  int mine = 0;
  uintptr_t lo = 0, hi = 0;
  for (int i = 0; i < info->dlpi_phnum; i++) {
    const lf_phdr *p = &info->dlpi_phdr[i];
    if (p->p_type != 1 /* PT_LOAD */) continue;
    uintptr_t a = info->dlpi_addr + p->p_vaddr, b = a + p->p_memsz;
    if (f->addr >= a && f->addr < b) mine = 1;
    if (lo == hi || a < lo) lo = a;
    if (b > hi) hi = b;
  }
  if (!mine) return 0;
  f->lo = lo; f->hi = hi; f->found = 1;
  return 1;
}

/* open (path anchor : @& String) : BaseIO String. "" when the library is loaded and its address range
   registered; otherwise why not. `anchor` is a symbol the library defines; every reference of the
   library is resolved now (RTLD_NOW), so a missing symbol fails here and not in a check. */
LEAN_EXPORT lean_object *lf_native_open(b_lean_obj_arg path, b_lean_obj_arg anchor) {
  int n = atomic_load(&lf_nlibs);
  if (n >= LF_MAX_LIBS) return lean_mk_string("too many native libraries");
  void *h = dlopen(lean_string_cstr(path), LF_RTLD_NOW | LF_RTLD_GLOBAL);
  if (!h) { const char *e = dlerror(); return lean_mk_string(e ? e : "dlopen failed"); }
  void *a = dlsym(h, lean_string_cstr(anchor));
  if (!a) return lean_mk_string("the library does not define its anchor symbol");
  struct lf_find f = {(uintptr_t)a, 0, 0, 0};
  dl_iterate_phdr(lf_find_cb, &f);
  if (!f.found) return lean_mk_string("the library's segments were not found");
  lf_libs[n].lo = f.lo; lf_libs[n].hi = f.hi; lf_libs[n].handle = h;
  atomic_store_explicit(&lf_nlibs, n + 1, memory_order_release);
  return lean_mk_string("");
}

/* defines (sym : @& String) : Bool: a loaded library defines the symbol. */
LEAN_EXPORT uint8_t lf_native_defines(b_lean_obj_arg sym) {
  int n = atomic_load_explicit(&lf_nlibs, memory_order_acquire);
  for (int i = 0; i < n; i++) {
    void *a = dlsym(lf_libs[i].handle, lean_string_cstr(sym));
    if (a && lf_native_in_lib(a)) return 1;
  }
  return 0;
}

/* callInit (sym : @& String) : IO Bool: runs a module's constant initializer `lean_object *sym(uint8_t)`;
   false when no library defines it. */
LEAN_EXPORT lean_object *lf_native_call_init(b_lean_obj_arg sym) {
  int n = atomic_load_explicit(&lf_nlibs, memory_order_acquire);
  for (int i = 0; i < n; i++) {
    void *a = dlsym(lf_libs[i].handle, lean_string_cstr(sym));
    if (!a || !lf_native_in_lib(a)) continue;
    lean_object *r = ((lean_object *(*)(uint8_t))a)(0);
    if (lean_io_result_is_ok(r)) { lean_dec_ref(r); return lean_io_result_mk_ok(lean_box(1)); }
    return r;
  }
  return lean_io_result_mk_ok(lean_box(0));
}


/* Heartbeats per check: the runtime counts small allocations per thread; a thread's count between two
   changes of its check tag is added to the check it worked for. `lf_native_on_switch` is the
   runtime's tag observer (called on the thread whose tag changed, with the new tag): the host's own
   observer calls it (embed/src/threadmem.rs); without a host it is registered here.

   A heartbeat limit is not a limit on that sum. Lean compares a limit with the count of one thread
   since the command's elaboration began there, and a task that carries elaboration on starts with
   what its parent had used (`Core.wrapAsync` adds it to the task's thread). So what a command is
   judged by is the largest count of one run: the thread that elaborated it, between
   `lf_native_cmd_begin` and `lf_native_cmd_end`, or one task, from the tag change at its start to
   the one at its end, which comes before the task's result is visible. A task's run is recorded in
   the ring of its check when it ends, with a sequence number and the number of the last command that
   had begun when the run began. A command takes the largest run that was recorded while it and its
   tasks ran and that began after the command did: its own tasks are all among those. So are tasks
   of other commands that began and ended in that time; they can only make the figure larger. Runs
   below LF_RUN_FLOOR are not recorded: a ring holds the last LF_RING runs, and small tasks are
   many. */
extern uint64_t _ZN4lean18get_num_heartbeatsEv(void) __attribute__((weak)); /* lean::get_num_heartbeats() */
extern void lean_task_check_set_observer(void (*f)(uint64_t)) __attribute__((weak));
extern uint64_t lf_tm_current(void) __attribute__((weak));

#define LF_CHECKS 256
#define LF_RING 256
#define LF_RUN_FLOOR ((uint64_t)1 << 16)
static _Atomic uint64_t lf_ck_id[LF_CHECKS];
static _Atomic uint64_t lf_ck_hb[LF_CHECKS];
static _Atomic uint64_t lf_ck_reads[LF_CHECKS];
static _Atomic uint64_t lf_ck_seq[LF_CHECKS];
static _Atomic uint64_t lf_ck_cmd[LF_CHECKS];
static _Atomic uint64_t lf_ck_ring[LF_CHECKS][LF_RING];
static _Atomic uint64_t lf_ck_ring_cmd[LF_CHECKS][LF_RING];
static _Atomic int lf_ck_active;
static _Atomic int lf_observer_set;
/* the thread's check, its count when its share was last added to the check's sum, its count when its
   present run began, and the check's command number then */
static _Thread_local uint64_t lf_tl_id, lf_tl_h0, lf_tl_run0, lf_tl_cmd0;
/* the run that the thread left for a task of another check (a synchronous task runs inline, on the
   thread that completes what it waited for): its check, its length so far, its command number */
static _Thread_local uint64_t lf_tl_left_id, lf_tl_left_len, lf_tl_left_cmd0;
/* the thread's count at `lf_native_cmd_begin` */
static _Thread_local uint64_t lf_tl_cmd_h0;

static inline uint64_t lf_hb_now(void) {
  return _ZN4lean18get_num_heartbeatsEv ? _ZN4lean18get_num_heartbeatsEv() : 0;
}

static int lf_ck_slot(uint64_t id) {
  if (!id || !atomic_load_explicit(&lf_ck_active, memory_order_acquire)) return -1;
  for (int i = 0; i < LF_CHECKS; i++)
    if (atomic_load_explicit(&lf_ck_id[i], memory_order_relaxed) == id) return i;
  return -1;
}

/* `n` more heartbeats for the check's sum; a run of `run` heartbeats that began at command `cmd0` has
   ended */
static void lf_ck_add(uint64_t id, uint64_t n, uint64_t run, uint64_t cmd0) {
  if (!n && run < LF_RUN_FLOOR) return;
  int i = lf_ck_slot(id);
  if (i < 0) return;
  if (n) atomic_fetch_add_explicit(&lf_ck_hb[i], n, memory_order_relaxed);
  if (run >= LF_RUN_FLOOR) {
    uint64_t s = atomic_fetch_add_explicit(&lf_ck_seq[i], 1, memory_order_relaxed);
    atomic_store_explicit(&lf_ck_ring_cmd[i][s % LF_RING], cmd0, memory_order_relaxed);
    atomic_store_explicit(&lf_ck_ring[i][s % LF_RING], run, memory_order_release);
  }
}

/* a count that code set back (`IO.setNumHeartbeats`; Lean does it after realizing a constant) counts
   as no progress */
static inline uint64_t lf_since(uint64_t now, uint64_t then) { return now > then ? now - then : 0; }

LEAN_EXPORT void lf_native_on_switch(uint64_t id) {
  uint64_t now = lf_hb_now();
  uint64_t back_id = lf_tl_left_id, back_len = lf_tl_left_len, back_cmd0 = lf_tl_left_cmd0;
  lf_tl_left_id = 0;
  if (lf_tl_id) {
    uint64_t run = lf_since(now, lf_tl_run0);
    lf_ck_add(lf_tl_id, lf_since(now, lf_tl_h0), run, lf_tl_cmd0);
    /* from one check straight to another: a task of the other runs inline, and this run goes on after
       it; what is recorded now is then recorded again, longer, when it ends */
    if (id) { lf_tl_left_id = lf_tl_id; lf_tl_left_len = run; lf_tl_left_cmd0 = lf_tl_cmd0; }
  }
  lf_tl_id = id;
  lf_tl_h0 = now;
  if (id && id == back_id) {
    lf_tl_run0 = now > back_len ? now - back_len : 0;
    lf_tl_cmd0 = back_cmd0;
  } else {
    int i = lf_ck_slot(id);
    lf_tl_run0 = now;
    lf_tl_cmd0 = i < 0 ? 0 : atomic_load_explicit(&lf_ck_cmd[i], memory_order_acquire);
  }
}

/* cmdBegin (token) : BaseIO UInt64. The calling thread begins the elaboration of a command: the
   command's number, larger than that of every command of the check before. What the thread did
   before is not one run with what follows. */
LEAN_EXPORT uint64_t lf_native_cmd_begin(uint64_t token) {
  unsigned slot = token & 0xffff;
  lf_tl_run0 = lf_tl_cmd_h0 = lf_hb_now();
  if (!slot) return 0;
  lf_tl_cmd0 = atomic_fetch_add_explicit(&lf_ck_cmd[slot - 1], 1, memory_order_acq_rel) + 1;
  return lf_tl_cmd0;
}

/* cmdEnd : BaseIO UInt64. The elaboration that began with `lf_native_cmd_begin` has returned: what
   the calling thread used for it. */
LEAN_EXPORT uint64_t lf_native_cmd_end(void) {
  uint64_t now = lf_hb_now();
  lf_tl_run0 = now;
  return lf_since(now, lf_tl_cmd_h0);
}

LEAN_EXPORT uint64_t lf_native_check_enter(void) {
  if (!lean_task_check_get) return 0;
  if (!lf_tm_current && lean_task_check_set_observer && !atomic_exchange(&lf_observer_set, 1))
    lean_task_check_set_observer(lf_native_on_switch);
  uint64_t id = lean_task_check_get(), own = 0;
  if (!id && lean_task_check_set) {
    id = atomic_fetch_add(&lf_own_id, 1);
    lean_task_check_set(id);
    own = 1 << 16;
  }
  if (!id) return 0;
  for (int i = 0; i < LF_CHECKS; i++) {
    uint64_t free_ = 0;
    if (atomic_compare_exchange_strong(&lf_ck_id[i], &free_, id)) {
      atomic_store(&lf_ck_hb[i], 0);
      atomic_store(&lf_ck_reads[i], 0);
      atomic_store(&lf_ck_seq[i], 0);
      atomic_store(&lf_ck_cmd[i], 0);
      for (int k = 0; k < LF_RING; k++) atomic_store_explicit(&lf_ck_ring[i][k], 0, memory_order_relaxed);
      atomic_fetch_add(&lf_ck_active, 1);
      return own | (uint64_t)(i + 1);
    }
  }
  return own;
}

LEAN_EXPORT lean_object *lf_native_check_leave(uint64_t token) {
  unsigned slot = token & 0xffff;
  if (slot) {
    atomic_store(&lf_ck_id[slot - 1], 0);
    atomic_fetch_sub(&lf_ck_active, 1);
  }
  if (token & (1 << 16)) lean_task_check_set(0);
  return lean_box(0);
}

/* The check's heartbeats so far; the calling thread's share since its last tag change is added first. */
LEAN_EXPORT uint64_t lf_native_check_hb(uint64_t token) {
  unsigned slot = token & 0xffff;
  if (!slot) return 0;
  uint64_t id = atomic_load(&lf_ck_id[slot - 1]);
  if (lf_tl_id == id) {
    uint64_t now = lf_hb_now();
    atomic_fetch_add_explicit(&lf_ck_hb[slot - 1], lf_since(now, lf_tl_h0), memory_order_relaxed);
    lf_tl_h0 = now;
  }
  return atomic_load(&lf_ck_hb[slot - 1]);
}

/* The number of runs recorded for the check so far. */
LEAN_EXPORT uint64_t lf_native_check_seq(uint64_t token) {
  unsigned slot = token & 0xffff;
  return slot ? atomic_load_explicit(&lf_ck_seq[slot - 1], memory_order_acquire) : 0;
}

/* The largest run recorded with a sequence number in [seq0, seq1) that began at command `cmd` or
   later; all ones when the ring no longer holds them all. A run whose number is taken and whose
   length is not written yet belongs to a task that has not ended: not to a command whose tasks have. */
LEAN_EXPORT uint64_t lf_native_check_peak(uint64_t token, uint64_t seq0, uint64_t seq1, uint64_t cmd) {
  unsigned slot = token & 0xffff;
  if (!slot || seq1 <= seq0) return 0;
  if (seq1 - seq0 > LF_RING) return ~(uint64_t)0;
  uint64_t top = 0;
  for (uint64_t s = seq0; s < seq1; s++) {
    uint64_t v = atomic_load_explicit(&lf_ck_ring[slot - 1][s % LF_RING], memory_order_acquire);
    if (v > top && atomic_load_explicit(&lf_ck_ring_cmd[slot - 1][s % LF_RING], memory_order_relaxed) >= cmd) top = v;
  }
  return top;
}

LEAN_EXPORT uint64_t lf_native_run_floor(void) { return LF_RUN_FLOOR; }

/* Code that may run library code natively read the heartbeat count: library code itself (compiled with
   lean_io_get_num_heartbeats renamed to lf_native_hb_read) or interpreted code (the patched interpreter
   calls lf_native_hb_note). Counted per check; not in an interpret-only section, where the count is the
   one stock Lean has. */
extern lean_object *lean_io_get_num_heartbeats(void);

LEAN_EXPORT void lf_native_hb_note(void) {
  if (!lean_task_check_get || !atomic_load_explicit(&lf_ck_active, memory_order_acquire)) return;
  if (lf_native_interp_only()) return;
  uint64_t id = lean_task_check_get();
  if (!id) return;
  for (int i = 0; i < LF_CHECKS; i++)
    if (atomic_load_explicit(&lf_ck_id[i], memory_order_relaxed) == id) {
      atomic_fetch_add_explicit(&lf_ck_reads[i], 1, memory_order_relaxed);
      return;
    }
}

/* Referenced by the loaded library, so it must be in the executable's dynamic symbol table whatever
   visibility this file is compiled with. */
__attribute__((visibility("default"))) lean_object *lf_native_hb_read(void) {
  lf_native_hb_note();
  return lean_io_get_num_heartbeats();
}

LEAN_EXPORT uint64_t lf_native_check_reads(uint64_t token) {
  unsigned slot = token & 0xffff;
  return slot ? atomic_load(&lf_ck_reads[slot - 1]) : 0;
}
