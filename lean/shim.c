/* Process-level standard streams for `lfengine serve`.

   A checked file can write to the process's stdout from threads Lean does not redirect, and such bytes can
   neither be attributed to a check nor replayed. `lf_capture_stdio` points fd 1 at an unlinked file, so that
   "has anything been written" is one lock-free `lseek`, and moves the request/reply channel to private
   descriptors. fd 0 becomes /dev/null: a checked file must not read requests.

   The toolchain's compiler ships without libc headers, hence the prototypes. */
#include <lean/lean.h>

int dup(int);
int dup2(int, int);
int close(int);
int open(const char *, int, ...);
int mkstemp(char *);
int unlink(const char *);
long read(int, void *, size_t);
long write(int, const void *, size_t);
long long lseek(int, long long, int);
int fflush(void *);
char * getenv(const char *);

static int lf_out = 1;
static int lf_in = 0;

LEAN_EXPORT uint8_t lf_capture_stdio(void) {
    char path[4096];
    const char * dir = getenv("TMPDIR");
    const char * name = "/lfengine-stdout-XXXXXX";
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
    lf_out = out;
    lf_in = in;
    return 1;
}

/* Bytes written to the process's stdout so far; 0 when it is not the capture file. */
LEAN_EXPORT uint64_t lf_stdout_leaked(void) {
    fflush(0);
    long long off = lseek(1, 0, 1 /* SEEK_CUR */);
    return off < 0 ? 0 : (uint64_t) off;
}

/* A call interrupted by a signal returns -1 before anything was transferred; it is repeated. The error
   number is not looked at (no libc headers), so the number of repeats without progress is bounded. */
#define LF_RETRIES 1000

LEAN_EXPORT lean_obj_res lf_reply(b_lean_obj_arg s) {
    const char * p = lean_string_cstr(s);
    size_t n = lean_string_size(s) - 1;
    int failed = 0;
    while (n > 0 && failed < LF_RETRIES) {
        long k = write(lf_out, p, n);
        if (k <= 0) { failed++; continue; }
        failed = 0;
        p += k;
        n -= (size_t) k;
    }
    return lean_box(0);
}

/* The next request line (with its newline), or "" at end of input. Single reader. */
LEAN_EXPORT lean_obj_res lf_read_line(void) {
    static char buf[1 << 16];
    static size_t have = 0;
    for (;;) {
        for (size_t i = 0; i < have; i++) {
            if (buf[i] == '\n') {
                lean_obj_res r = lean_mk_string_from_bytes(buf, i + 1);
                have -= i + 1;
                for (size_t j = 0; j < have; j++) buf[j] = buf[i + 1 + j];
                return r;
            }
        }
        if (have == sizeof buf) have = 0; /* over-long request: drop it */
        long k = -1;
        for (int failed = 0; k < 0 && failed < LF_RETRIES; failed++)
            k = read(lf_in, buf + have, sizeof buf - have);
        if (k <= 0) return lean_mk_string_from_bytes("", 0);
        have += (size_t) k;
    }
}

/* Diagnostics: which heap objects one value reaches that the values walked before it do not.
   `lf_walk_reset` forgets what was walked; `lf_walk` walks a value and gives the bytes of the objects that
   are new; `lf_drill` does the same and describes where they are, as paths of field indices down to `depth`.
   Objects of compact regions and objects made persistent are not counted. */
void * calloc(size_t, size_t);
void * realloc(void *, size_t);
void free(void *);
int snprintf(char *, size_t, const char *, ...);

static size_t * lf_seen; static size_t lf_seen_cap, lf_seen_n;

static int lf_mark(lean_object * o) {
    if (lf_seen_n * 2 >= lf_seen_cap) {
        size_t cap = lf_seen_cap ? lf_seen_cap * 2 : (1u << 20), i;
        size_t * t = calloc(cap, sizeof(size_t));
        for (i = 0; i < lf_seen_cap; i++) if (lf_seen[i]) {
            size_t h = (lf_seen[i] >> 3) * 0x9E3779B97F4A7C15ull & (cap - 1);
            while (t[h]) h = (h + 1) & (cap - 1);
            t[h] = lf_seen[i];
        }
        free(lf_seen); lf_seen = t; lf_seen_cap = cap;
    }
    size_t p = (size_t) o, h = (p >> 3) * 0x9E3779B97F4A7C15ull & (lf_seen_cap - 1);
    while (lf_seen[h]) { if (lf_seen[h] == p) return 0; h = (h + 1) & (lf_seen_cap - 1); }
    lf_seen[h] = p; lf_seen_n++;
    return 1;
}

/* the object fields of `o`: returns their number, sets *fs (a task's value and the like go through tmp) */
static size_t lf_fields(lean_object * o, lean_object *** fs, lean_object ** tmp) {
    unsigned tag = lean_ptr_tag(o);
    if (tag <= LeanMaxCtorTag) { *fs = lean_ctor_obj_cptr(o); return lean_ctor_num_objs(o); }
    switch (tag) {
    case LeanClosure: *fs = lean_closure_arg_cptr(o); return lean_closure_num_fixed(o);
    case LeanArray: *fs = lean_array_cptr(o); return lean_array_size(o);
    case LeanThunk: tmp[0] = lean_to_thunk(o)->m_value; tmp[1] = lean_to_thunk(o)->m_closure; *fs = tmp; return 2;
    case LeanTask: {
        lean_task_imp * imp = lean_to_task(o)->m_imp;
        tmp[0] = lean_to_task(o)->m_value; tmp[1] = imp ? imp->m_closure : 0; *fs = tmp; return 2;
    }
    case LeanRef: tmp[0] = lean_to_ref(o)->m_value; *fs = tmp; return 1;
    case LeanPromise: tmp[0] = (lean_object *) lean_to_promise(o)->m_result; *fs = tmp; return 1;
    default: return 0;
    }
}

static int lf_counts(lean_object * o) { return o && !lean_is_scalar(o) && !lean_is_persistent(o); }

static size_t lf_walk_core(lean_object * root) {
    size_t total = 0, cap = 1024, n = 0;
    lean_object ** stack = calloc(cap, sizeof(lean_object *));
    if (lf_counts(root) && lf_mark(root)) stack[n++] = root;
    while (n) {
        lean_object * o = stack[--n], ** fs, * tmp[2];
        size_t k = lf_fields(o, &fs, tmp), i;
        total += lean_object_byte_size(o);
        for (i = 0; i < k; i++) if (lf_counts(fs[i]) && lf_mark(fs[i])) {
            if (n == cap) { cap *= 2; stack = realloc(stack, cap * sizeof(lean_object *)); }
            stack[n++] = fs[i];
        }
    }
    free(stack);
    return total;
}

LEAN_EXPORT lean_obj_res lf_walk_reset(void) {
    free(lf_seen); lf_seen = 0; lf_seen_cap = lf_seen_n = 0;
    return lean_box(0);
}

LEAN_EXPORT uint64_t lf_walk(b_lean_obj_arg root) { return lf_walk_core(root); }

static char * lf_text; static size_t lf_text_n, lf_text_cap;

static size_t lf_drill_core(lean_object * o, unsigned depth, size_t least, char * path, size_t plen) {
    if (!lf_counts(o)) return 0;
    if (depth == 0) return lf_walk_core(o);
    if (!lf_mark(o)) return 0;
    lean_object ** fs, * tmp[2];
    size_t k = lf_fields(o, &fs, tmp), i, total = lean_object_byte_size(o);
    for (i = 0; i < k; i++) {
        size_t l = plen + (size_t) snprintf(path + plen, 200 - plen, ".%zu", i);
        size_t b = l < 180 ? lf_drill_core(fs[i], depth - 1, least, path, l) : lf_walk_core(fs[i]);
        path[l] = 0;
        if (b >= least) {
            if (lf_text_n + 300 > lf_text_cap) { lf_text_cap = lf_text_cap * 2 + 4096; lf_text = realloc(lf_text, lf_text_cap); }
            lf_text_n += (size_t) snprintf(lf_text + lf_text_n, 300, "%s %zu tag %u\n", path, b,
                                           lean_is_scalar(fs[i]) ? 999 : lean_ptr_tag(fs[i]));
        }
        total += b;
    }
    path[plen] = 0;
    return total;
}

LEAN_EXPORT lean_obj_res lf_drill(b_lean_obj_arg root, uint32_t depth, uint64_t least) {
    char path[256]; path[0] = 0;
    lf_text_n = 0;
    size_t total = lf_drill_core(root, depth, least, path, 0);
    if (lf_text_n + 300 > lf_text_cap) { lf_text_cap = lf_text_cap * 2 + 4096; lf_text = realloc(lf_text, lf_text_cap); }
    lf_text_n += (size_t) snprintf(lf_text + lf_text_n, 300, "total %zu\n", total);
    return lean_mk_string_from_bytes(lf_text, lf_text_n);
}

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
