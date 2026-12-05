/*
 * C side of the Lean embedding. lean.h is mostly `static inline`, so everything that touches a
 * Lean object's representation lives here and is compiled by the toolchain's own clang
 * (`bin/leanc -c`), which has no libc headers: only <lean/lean.h> may be included.
 */
#include <lean/lean.h>

/* libc: the toolchain's compiler ships without libc headers */
int dup(int);
int dup2(int, int);
int close(int);
int open(const char *, int, ...);
int mkstemp(char *);
int unlink(const char *);
long long lseek(int, long long, int);
int fflush(void *);
int setvbuf(void *, char *, int, size_t);
char *getenv(const char *);
#ifdef __APPLE__
extern void *__stdoutp;
#define LF_STDOUT __stdoutp
#else
extern void *stdout;
#define LF_STDOUT stdout
#endif

/* libleanshared */
void lean_initialize(void);
lean_object *lean_internal_set_thread_stack_size(size_t sz);
void lean_initialize_thread(void);
void lean_finalize_thread(void);
lean_object *lean_io_promise_new(void);
lean_object *lean_io_promise_resolve(lean_object *value, lean_object *promise);
lean_object *lean_io_promise_result_opt(lean_object *promise);
/* lean::save_stack_info(bool main): a C++ symbol without a C name. */
void _ZN4lean15save_stack_infoEb(bool is_main);

/* engine objects (lean/Leanfast/Export.lean) */
lean_object *initialize_Leanfast_Export(uint8_t builtin);
lean_object *lf_init_search_path(lean_object *sysroot);
lean_object *lf_engine_new(lean_object *store_dir);
lean_object *lf_engine_check(lean_object *engine, lean_object *file_name, lean_object *contents,
                             lean_object *main_module, lean_object *lean_path,
                             lean_object *options, uint8_t flags, lean_object *cancel_tk);
lean_object *lf_main_module(lean_object *file, lean_object *cwd);
lean_object *lf_result_out(lean_object *r);
uint32_t lf_result_code(lean_object *r);
lean_object *lf_result_stats(lean_object *r);
uint8_t lf_result_fallback(lean_object *r);
lean_object *lf_io_error_to_string(lean_object *e);
lean_object *lf_engine_probe(lean_object *engine);
lean_object *lf_cancel_new(void);
lean_object *lf_cancel_set(lean_object *tk);
uint8_t lf_cancel_is_set(lean_object *tk);
uint64_t lf_engine_release_memory(lean_object *engine, uint8_t wait);
lean_object *lf_collect_thread(void);
uint64_t lf_engine_check_memory(lean_object *engine, lean_object *cancel_tk);
lean_object *lf_engine_forget_check(lean_object *engine, lean_object *cancel_tk);
uint64_t lf_memory_now(void);
lean_object *lf_engine_status(lean_object *engine);
lean_object *lf_engine_release_report(lean_object *engine);
lean_object *lf_merge_header_stats(lean_object *stats, lean_object *header, uint64_t header_ms,
                                   uint64_t lock_wait_ms);

typedef struct {
    lean_object *out;   /* ByteArray, owned */
    lean_object *stats; /* String, owned */
    uint32_t code;
    uint8_t fallback;
} lf_shim_result;

static lean_object *mk_str(const uint8_t *p, size_t n) {
    return lean_mk_string_from_bytes((const char *)p, n);
}

/* Consumes an IO result. Returns the value, or NULL with *err set to an owned String. */
static lean_object *take(lean_object *res, lean_object **err) {
    if (lean_io_result_is_ok(res)) return lean_io_result_take_value(res);
    lean_object *e = lean_io_result_get_error(res);
    lean_inc(e);
    lean_dec_ref(res);
    *err = lf_io_error_to_string(e);
    return NULL;
}

/*
 * The start-up sequence of `lean_main` (src/util/shell.cpp) and of a compiled Lean program's
 * `main`, in the same order. Must run once, before any other call here.
 * Returns 0, or a step number with *err set.
 */
int lf_shim_start(const uint8_t *sysroot, size_t sysroot_len, unsigned task_workers,
                  size_t thread_stack_bytes, lean_object **err) {
    lean_initialize(); /* runtime, Init, Std, Lean (builtin initializers), kernel, library */
    if (!take(initialize_Leanfast_Export(1), err)) return 1;
    if (!take(lf_init_search_path(mk_str(sysroot, sysroot_len)), err)) return 2;
    /* no lean_enable_initializer_execution: Lean's initializer flag is left to the checked files
       (Leanfast.Image, `withImportingOnly`) */
    if (thread_stack_bytes) lean_internal_set_thread_stack_size(thread_stack_bytes);
    lean_io_mark_end_initialization();
    lean_init_task_manager_using(task_workers);
    return 0;
}

/* First call on a thread that will run Lean code: records the stack bounds `check_stack` uses.
 * The thread's stack must be at least the size given to lf_shim_start plus Lean's 128 KiB buffer. */
void lf_shim_thread_enter(void) {
    lean_initialize_thread();
    _ZN4lean15save_stack_infoEb(false);
}

void lf_shim_thread_exit(void) { lean_finalize_thread(); }

/* Returns the engine, or NULL. It is shared by every check thread and lives as long as the process,
 * so it is marked persistent rather than multi-threaded: every check's closures capture it and its
 * options, and a persistent object's reference count is never written. Its refs stay thread-safe
 * (the runtime treats a persistent ref as multi-threaded); what is stored in them later is marked
 * multi-threaded as usual. Must happen before any other thread can see it. */
lean_object *lf_shim_engine_new(const uint8_t *store, size_t store_len, lean_object **err) {
    lean_object *e = take(lf_engine_new(mk_str(store, store_len)), err);
    if (e) lean_mark_persistent(e);
    return e;
}

/* A token is set from a different thread than the one that checks, hence multi-threaded. */
lean_object *lf_shim_cancel_new(void) {
    lean_object *tk = lf_cancel_new();
    lean_mark_mt(tk);
    return tk;
}

void lf_shim_cancel_set(lean_object *tk) {
    lean_inc(tk);
    lf_cancel_set(tk);
}

uint8_t lf_shim_cancel_is_set(lean_object *tk) {
    lean_inc(tk);
    return lf_cancel_is_set(tk);
}

/* `engine` and `cancel_tk` are borrowed. `flags` as in Leanfast.Export.engineCheck. */
void lf_shim_check(lean_object *engine, const uint8_t *file, size_t file_len,
                   const uint8_t *contents, size_t contents_len, const uint8_t *main_mod,
                   size_t main_mod_len, const uint8_t *lean_path, size_t lean_path_len,
                   const uint8_t *options, size_t options_len,
                   uint8_t flags, lean_object *cancel_tk, lf_shim_result *res) {
    lean_object *bytes = lean_alloc_sarray(1, contents_len, contents_len);
    __builtin_memcpy(lean_sarray_cptr(bytes), contents, contents_len);
    lean_inc(engine);
    lean_inc(cancel_tk);
    lean_object *r = lf_engine_check(engine, mk_str(file, file_len), bytes,
                                     mk_str(main_mod, main_mod_len),
                                     mk_str(lean_path, lean_path_len),
                                     mk_str(options, options_len), flags, cancel_tk);
    lean_inc(r);
    res->out = lf_result_out(r);
    lean_inc(r);
    res->code = lf_result_code(r);
    lean_inc(r);
    res->stats = lf_result_stats(r);
    res->fallback = lf_result_fallback(r);
}

/* Owned String: module name components separated by NUL; empty for `_stdin`. */
lean_object *lf_shim_main_module(const uint8_t *file, size_t file_len, const uint8_t *cwd,
                                 size_t cwd_len) {
    return lf_main_module(mk_str(file, file_len), mk_str(cwd, cwd_len));
}

/*
 * The process's own stdout. A checked file can write to it from threads Lean does not redirect
 * (task pool threads); such bytes belong to no check. fd 1 is pointed at an unlinked file and
 * the C stream is made unbuffered, so "how much was written so far" is one lseek without any
 * user-space lock. fd 0 becomes /dev/null: a checked file must not read the host's input.
 * *out_fd and *in_fd receive the original descriptors. Returns 0 on failure.
 */
static int lf_stdout_captured = 0;

int lf_shim_capture_stdio(int *out_fd, int *in_fd) {
    char path[4096];
    const char *dir = getenv("TMPDIR");
    const char *name = "/lf-stdout-XXXXXX";
    size_t n = 0;
    if (!dir || !*dir) dir = "/tmp";
    for (; *dir && n < sizeof path - 32; dir++) path[n++] = *dir;
    for (; *name; name++) path[n++] = *name;
    path[n] = 0;
    fflush(0);
    int out = dup(1), in = dup(0), fd = mkstemp(path), nul = open("/dev/null", 0 /* O_RDONLY */);
    if (out < 0 || in < 0 || fd < 0 || nul < 0) return 0;
    unlink(path);
    if (dup2(fd, 1) < 0 || dup2(nul, 0) < 0) return 0;
    close(fd);
    close(nul);
    setvbuf(LF_STDOUT, 0, 2 /* _IONBF */, 0);
    *out_fd = out;
    *in_fd = in;
    lf_stdout_captured = 1;
    return 1;
}

/* `Engine.leaked` (Leanfast.Export.hostStdoutLeaked). Called by every check thread. */
uint64_t lf_host_stdout_leaked(void) {
    if (!lf_stdout_captured) return 0;
    long long off = lseek(1, 0, 1 /* SEEK_CUR */);
    return off < 0 ? 0 : (uint64_t)off;
}

/*
 * Goes through the process-wide structures a stopped thread may have left locked: the task
 * manager (mutex and condition variable, by resolving a fresh promise) and the engine's shared
 * references. Returns when all of them answered; blocks for as long as one is held.
 */
void lf_shim_probe(lean_object *engine) {
    lean_object *p = lean_io_promise_new();
    lean_io_promise_resolve(lean_box(0), p);
    lean_dec(p);
    /* Tests only: LEANFAST_TEST_NO_REF_PROBE=1 leaves out the shared references, so that the
       runtime's stop window (lf_shim_stop_unsafe) is the only thing keeping a stop out of them. */
    const char *off = getenv("LEANFAST_TEST_NO_REF_PROBE");
    if (off && off[0] == '1') return;
    lean_inc(engine);
    lf_engine_probe(engine);
}

/*
 * Called from the stop signal's handler (async-signal-safe: no allocation, no locks). Nonzero
 * when the interrupted thread must not be stopped at `pc`: it holds a runtime lock, an MT
 * reference taken out, or is inside the reference functions (patch 6, lean-819816b-stop-window:
 * 1 defer count, 2 reference window, 3 task-manager lock). With a runtime that lacks the patch
 * (the stock dynamic libleanshared) the weak symbol is absent and this says 0; the probe is then
 * the only line. In a static link two more reasons come first (4 and 5, below).
 */
extern int lean_stop_unsafe_here(uintptr_t pc) __attribute__((weak));

/* Static link (embed/build.rs `lean_text.ld`): the executable's Lean code (Lean's archives, the engine's
   modules, GMP) is gathered in section lean_text between these two symbols. Code outside it (Rust,
   this shim, libc++, libc++abi, libunwind, libuv, OpenSSL) may hold a lock of its own at any point, so
   a stop there is refused (4). Absent (dynamic link): only the runtime's answer counts. */
extern char lf_lean_text_start[] __attribute__((weak));
extern char lf_lean_text_end[] __attribute__((weak));
/* Static link: the locks this thread holds now, counted by lf_locks.c's wrappers of the pthread, shared
   mutex and static-init guard calls (5 when nonzero). Stays 0 in a dynamic link. */
__thread unsigned lf_locks_held __attribute__((tls_model("initial-exec"))) = 0;
/* The allocation park's check (embed/src/threadmem.rs lf_alloc_slow_hook): nonzero, not parked now. A
   shared Lean reference taken (`IO.Ref.modify`) is the runtime's own deferral: lr_refs' take enters
   lean_alloc_park_defer, its set leaves it. */
unsigned lf_shim_holds(void) { return lf_locks_held; }

int lf_shim_stop_unsafe(uintptr_t pc) {
    if (lf_lean_text_start && (pc < (uintptr_t)lf_lean_text_start || pc >= (uintptr_t)lf_lean_text_end)) return 4;
    if (lf_locks_held) return 5;
    return lean_stop_unsafe_here ? lean_stop_unsafe_here(pc) : 0;
}

/* Tests and status: the bounds of lean_text (0, 0 in a dynamic link). */
void lf_shim_lean_text(uintptr_t *start, uintptr_t *end) {
    *start = (uintptr_t)lf_lean_text_start;
    *end = (uintptr_t)lf_lean_text_end;
}

/*
 * Tests only (LEANFAST_TEST_STALL, embed/src/engine.rs): waits in Lean's task manager for the result
 * of a promise that nothing resolves and nothing drops (a dropped promise resolves its result), as a
 * check whose tasks wait on each other would. Call it on a thread that has called
 * lf_shim_thread_enter. Does not return.
 */
static lean_object *lf_never_resolved;

void lf_shim_test_stall(void) {
    lean_object *p = lean_io_promise_new();
    lean_inc(p);
    lf_never_resolved = p;
    lean_object *t = lean_io_promise_result_opt(p);
    for (;;) lean_task_get(t);
}

/*
 * Memory (Leanfast.Export). `engine` and `cancel_tk` are borrowed. These run Lean code: call them
 * on a thread that has called lf_shim_thread_enter.
 */

/* Lets go of the kept states; the memory goes back to the system on a thread of the engine's
 * own. Returns the engine's estimate of the bytes of the states. */
uint64_t lf_shim_release_memory(lean_object *engine) {
    lean_inc(engine);
    return lf_engine_release_memory(engine, 0);
}

/* The calling thread's allocator heap gives back what is free in it. */
void lf_shim_collect_thread(void) { lf_collect_thread(); }

/* The engine's estimate of what the running check with this token holds; 0 if none runs. */
uint64_t lf_shim_check_memory(lean_object *engine, lean_object *cancel_tk) {
    lean_inc(engine);
    lean_inc(cancel_tk);
    return lf_engine_check_memory(engine, cancel_tk);
}

/* The check with this token never returns (its thread was stopped by force). */
void lf_shim_forget_check(lean_object *engine, lean_object *cancel_tk) {
    lean_inc(engine);
    lean_inc(cancel_tk);
    lf_engine_forget_check(engine, cancel_tk);
}

/* The memory of the process as the engine measures it (Leanfast.memoryNow). */
uint64_t lf_shim_memory_now(void) { return lf_memory_now(); }

/* Owned String: the engine's figures as a JSON object (Leanfast.Engine.status). */
lean_object *lf_shim_engine_status(lean_object *engine) {
    lean_inc(engine);
    return lf_engine_status(engine);
}

/* Owned String: the last release's census and allocator figures as JSON (Leanfast.Engine.releaseCounted). */
lean_object *lf_shim_release_report(lean_object *engine) {
    lean_inc(engine);
    return lf_engine_release_report(engine);
}

/* Consumes both strings; returns an owned String (Leanfast.Export.mergeHeaderStats). */
lean_object *lf_shim_merge_stats(lean_object *stats, lean_object *header, uint64_t header_ms,
                                 uint64_t lock_wait_ms) {
    return lf_merge_header_stats(stats, header, header_ms, lock_wait_ms);
}

const uint8_t *lf_shim_bytes(lean_object *byte_array, size_t *len) {
    *len = lean_sarray_size(byte_array);
    return lean_sarray_cptr(byte_array);
}

const uint8_t *lf_shim_str(lean_object *s, size_t *len) {
    *len = lean_string_size(s) - 1;
    return (const uint8_t *)lean_string_cstr(s);
}

void lf_shim_inc(lean_object *o) { lean_inc(o); }
void lf_shim_dec(lean_object *o) { lean_dec(o); }

/*
 * A way off a thread's stack without unwinding: lf_shim_escape(buf) abandons every frame above
 * lf_shim_run_guarded(buf, ...) and makes it return 1. The signal mask is not saved or restored.
 * `buf` has room for LF_JMP_WORDS (32) pointers: see `Slot::jmp` in src/engine.rs.
 *
 * The toolchain ships no <setjmp.h>. Linux: the compiler builtins (5 words). macOS: clang has no
 * __builtin_setjmp for arm64 there, so libSystem's _setjmp/_longjmp, declared by hand; their
 * buffer is 48 ints on arm64 and 37 ints on x86_64.
 */
#if defined(__APPLE__) || defined(LF_LIBC_SETJMP) /* the second: to test this branch on Linux */
int _setjmp(int *) __attribute__((returns_twice));
_Noreturn void _longjmp(int *, int);

int lf_shim_run_guarded(void **buf, void (*f)(void *), void *arg) {
    if (_setjmp((int *)buf) == 0) {
        f(arg);
        return 0;
    }
    return 1;
}

_Noreturn void lf_shim_escape(void **buf) { _longjmp((int *)buf, 1); }
#else
int lf_shim_run_guarded(void **buf, void (*f)(void *), void *arg) {
    if (__builtin_setjmp(buf) == 0) {
        f(arg);
        return 0;
    }
    return 1;
}

_Noreturn void lf_shim_escape(void **buf) { __builtin_longjmp(buf, 1); }
#endif

/*
 * `IO.Process.exit` and `IO.Process.forceExit` end only the check that called them.
 *
 * Lean's `lean_io_exit` and `lean_io_force_exit` (runtime/io.cpp) are `push %rax; call exit@plt` and
 * `push %rax; call _Exit@plt`. libleanshared is linked -Bsymbolic, so a definition of `lean_io_exit` here
 * would not be seen (not even by the interpreter's dlsym); `exit` and `_Exit` are not in it, so its
 * calls to them find the executable's definitions below first (the executable exports them). Called from
 * one of those two places, they make that function return the IO error of `lf_exit_error` (the engine's
 * `exitMarker`) to its caller instead: the error goes up through the file's code like any other, to
 * the command, and the engine ends the check there. Called from anywhere else, they are glibc's.
 * Linux x86-64 only; the code bytes are checked before the sites are armed.
 */
lean_object *lf_exit_error(uint8_t code, uint8_t force);
void *dlsym(void *handle, const char *name);

void *lf_real_exit;
void *lf_real_Exit;
/* The return addresses of the two calls, or 0. */
unsigned long lf_exit_site;
unsigned long lf_Exit_site;

#if defined(__x86_64__) && defined(__linux__)
static unsigned long site_of(const char *fn) {
    const unsigned char *p = (const unsigned char *)dlsym((void *)0, fn);
    /* push %rax; call rel32 */
    return (p && p[0] == 0x50 && p[1] == 0xe8) ? (unsigned long)(p + 6) : 0;
}

__attribute__((constructor)) static void lf_arm_exit(void) {
    lf_real_exit = dlsym((void *)-1l, "exit");
    lf_real_Exit = dlsym((void *)-1l, "_Exit");
    if (lf_real_exit) lf_exit_site = site_of("lean_io_exit");
    if (lf_real_Exit) lf_Exit_site = site_of("lean_io_force_exit");
}

__attribute__((used)) static lean_object *lf_exit_value(int code) { return lf_exit_error((uint8_t)code, 0); }
__attribute__((used)) static lean_object *lf_Exit_value(int code) { return lf_exit_error((uint8_t)code, 1); }

/* At entry: (%rsp) the return address into lean_io_exit, 8(%rsp) what it pushed, 16(%rsp) its own
 * return address. lf_exit_value keeps the callee-saved registers, so the caller finds them as a return
 * from lean_io_exit leaves them. */
__asm__(
    ".text\n"
    ".globl exit\n"
    ".type exit,@function\n"
    "exit:\n"
    "  movq (%rsp), %rax\n"
    "  cmpq lf_exit_site(%rip), %rax\n"
    "  jne 1f\n"
    "  testq %rax, %rax\n"
    "  je 1f\n"
    "  subq $8, %rsp\n"
    "  call lf_exit_value\n"
    "  addq $24, %rsp\n"
    "  ret\n"
    "1:\n"
    "  jmpq *lf_real_exit(%rip)\n"
    ".size exit, .-exit\n"
    ".globl _Exit\n"
    ".type _Exit,@function\n"
    "_Exit:\n"
    "  movq (%rsp), %rax\n"
    "  cmpq lf_Exit_site(%rip), %rax\n"
    "  jne 2f\n"
    "  testq %rax, %rax\n"
    "  je 2f\n"
    "  subq $8, %rsp\n"
    "  call lf_Exit_value\n"
    "  addq $24, %rsp\n"
    "  ret\n"
    "2:\n"
    "  jmpq *lf_real_Exit(%rip)\n"
    ".size _Exit, .-_Exit\n");
#endif

/*
 * `abort` on a check thread ends only that check (engine.rs, `fatal`): libc++abi calls it through
 * libleanshared's PLT when a C++ exception is not caught (the interpreter's "deep recursion" is one:
 * stock dies with SIGABRT there), as does Lean's stack overflow handler. Exported, like `exit`, so
 * those calls find it first; in a static link, the calls are the executable's own. When the engine
 * does not take the abort (another thread, outside a check's killable window, not from Lean's code),
 * it is glibc's. glibc's own aborts (heap corruption) do not come here.
 */
#if defined(__linux__)
void lf_embed_fatal(unsigned long pc);
static void (*lf_real_abort_fn)(void);

__attribute__((constructor)) static void lf_arm_abort(void) {
    lf_real_abort_fn = (void (*)(void))dlsym((void *)-1l, "abort");
}

__attribute__((noreturn, used)) void lf_shim_real_abort(void) {
    if (lf_real_abort_fn) lf_real_abort_fn();
    __builtin_trap();
}

__attribute__((visibility("default"), noreturn, used)) void abort(void) {
    lf_embed_fatal((unsigned long)__builtin_return_address(0));
    lf_shim_real_abort();
}
#endif
