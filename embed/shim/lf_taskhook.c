/*
 * Tasks of Lean's pool work for the check that started them, for the per-thread memory figures
 * (rust/lf-core/src/threadmem.rs): a task created while its thread works for check X runs with its
 * pool thread working for X, and so does every task it creates in turn.
 *
 * Every task of the runtime is made by one internal function, `lean::alloc_task(closure, prio,
 * keep_alive)` (runtime/object.cpp), called from `lean_task_spawn_core`, `lean_task_map_core` and
 * `lean_task_bind_core` and from nowhere else. libleanshared is linked with -Bsymbolic, so calls
 * inside it cannot be interposed by symbol; instead the three call sites are pointed at a
 * replacement, through a jump stub within 2 GiB of them, before Lean starts. The replacement wraps
 * the closure in one that switches the running thread to X and back.
 *
 * Installed only where the code is exactly as expected (x86-64 Linux, the pinned toolchain's
 * instruction bytes); otherwise nothing is changed and the status says why.
 */
#include <lean/lean.h>
#include <stdint.h>

int lf_taskhook_status = -1;

#if defined(LF_STATIC_LEAN)
/* Lean linked statically (embed/build.rs): the runtime either has the task-check tag itself
   (threadmem.rs uses it and never calls this) or has none, and its code is not the one the
   patterns below were taken from. */
int lf_taskhook_install(void) { return lf_taskhook_status = 5; }
#elif defined(__linux__) && defined(__x86_64__)
/* leanc has no libc headers: the declarations and constants of x86-64 Linux glibc. */
extern void *dlsym(void *handle, const char *name);
extern void *mmap(void *addr, size_t len, int prot, int flags, int fd, long off);
extern int mprotect(void *addr, size_t len, int prot);
extern long sysconf(int name);
#define RTLD_DEFAULT ((void *)0)
#define PROT_READ 1
#define PROT_WRITE 2
#define PROT_EXEC 4
#define MAP_PRIVATE 0x02
#define MAP_ANONYMOUS 0x20
#define MAP_FIXED_NOREPLACE 0x100000
#define MAP_FAILED ((void *)-1)
#define _SC_PAGESIZE 30
#define memcpy __builtin_memcpy
#define memcmp __builtin_memcmp

extern uint64_t lf_tm_current(void);
extern uint64_t lf_tm_switch(uint64_t id);

typedef lean_object *(*lf_alloc_task_fn)(lean_object *, unsigned, uint8_t);
static lf_alloc_task_fn lf_alloc_task;

static lean_object *lf_task_for_check(lean_object *id, lean_object *c, lean_object *unit) {
    uint64_t prev = lf_tm_switch(lean_unbox(id));
    lean_object *r = lean_apply_1(c, unit);
    lf_tm_switch(prev);
    return r;
}

static lean_object *lf_alloc_task_hook(lean_object *c, unsigned prio, uint8_t keep_alive) {
    uint64_t id = lf_tm_current();
    if (id != 0 && id <= LEAN_MAX_SMALL_NAT) {
        lean_object *w = lean_alloc_closure((void *)lf_task_for_check, 3, 2);
        lean_closure_set(w, 0, lean_box(id));
        lean_closure_set(w, 1, c);
        c = w;
    }
    return lf_alloc_task(c, prio, keep_alive);
}

/* push rbp; push r15; push r14; push rbx; push rax; mov ebx,edx; mov ebp,esi; mov r15,rdi; */
static const uint8_t lf_alloc_task_prologue[] = {0x55, 0x41, 0x57, 0x41, 0x56, 0x53, 0x50,
                                                 0x89, 0xd3, 0x89, 0xf5, 0x49, 0x89, 0xff};

static int32_t rel32(const uint8_t *p) {
    int32_t v;
    memcpy(&v, p, 4);
    return v;
}

/* The only `call rel32` to `target` in the first `len` bytes of `fn`, or NULL. */
static uint8_t *find_call(uint8_t *fn, size_t len, uint8_t *target) {
    uint8_t *found = NULL;
    for (size_t i = 0; i + 5 <= len; i++) {
        if (fn[i] == 0xe8 && fn + i + 5 + rel32(fn + i + 1) == target) {
            if (found) return NULL;
            found = fn + i;
        }
    }
    return found;
}

/* 0: installed; 1: a function or call site is not as expected; 2: no memory for the stub near
 * libleanshared; 3: the code could not be made writable. */
int lf_taskhook_install(void) {
    uint8_t *spawn = dlsym(RTLD_DEFAULT, "lean_task_spawn_core");
    uint8_t *map = dlsym(RTLD_DEFAULT, "lean_task_map_core");
    uint8_t *bind = dlsym(RTLD_DEFAULT, "lean_task_bind_core");
    if (!spawn || !map || !bind) return lf_taskhook_status = 1;
    /* the first call in lean_task_spawn_core goes to alloc_task */
    uint8_t *target = NULL;
    for (size_t i = 0; i + 5 <= 64; i++) {
        if (spawn[i] == 0xe8) {
            target = spawn + i + 5 + rel32(spawn + i + 1);
            break;
        }
    }
    if (!target || memcmp(target, lf_alloc_task_prologue, sizeof lf_alloc_task_prologue) != 0)
        return lf_taskhook_status = 1;
    uint8_t *sites[3] = {find_call(spawn, 160, target), find_call(map, 160, target), find_call(bind, 160, target)};
    for (int i = 0; i < 3; i++)
        if (!sites[i]) return lf_taskhook_status = 1;
    long page = sysconf(_SC_PAGESIZE);
    uint8_t *stub = MAP_FAILED;
    /* the first free page found 1 MiB apart above and below, within 1.75 GiB */
    for (intptr_t d = 1 << 20; d < ((intptr_t)7 << 28) && stub == MAP_FAILED; d += 1 << 20) {
        for (int up = 0; up < 2 && stub == MAP_FAILED; up++) {
            uintptr_t at = up ? (uintptr_t)target + d : (uintptr_t)target - d;
            void *p = mmap((void *)(at & ~(uintptr_t)(page - 1)), page, PROT_READ | PROT_WRITE,
                           MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED_NOREPLACE, -1, 0);
            if (p != MAP_FAILED) stub = p;
        }
    }
    if (stub == MAP_FAILED) return lf_taskhook_status = 2;
    /* movabs rax, lf_alloc_task_hook; jmp rax */
    uint64_t to = (uint64_t)(uintptr_t)lf_alloc_task_hook;
    stub[0] = 0x48;
    stub[1] = 0xb8;
    memcpy(stub + 2, &to, 8);
    stub[10] = 0xff;
    stub[11] = 0xe0;
    if (mprotect(stub, page, PROT_READ | PROT_EXEC) != 0) return lf_taskhook_status = 3;
    lf_alloc_task = (lf_alloc_task_fn)target;
    for (int i = 0; i < 3; i++) {
        intptr_t off = (intptr_t)stub - (intptr_t)(sites[i] + 5);
        if (off != (int32_t)off) return lf_taskhook_status = 2;
    }
    for (int i = 0; i < 3; i++) {
        uint8_t *pg = (uint8_t *)((uintptr_t)sites[i] & ~(uintptr_t)(page - 1));
        size_t span = (size_t)(sites[i] + 5 - pg) > (size_t)page ? 2 * page : page;
        if (mprotect(pg, span, PROT_READ | PROT_WRITE | PROT_EXEC) != 0) return lf_taskhook_status = 3;
        int32_t off = (int32_t)((intptr_t)stub - (intptr_t)(sites[i] + 5));
        memcpy(sites[i] + 1, &off, 4);
        mprotect(pg, span, PROT_READ | PROT_EXEC);
    }
    return lf_taskhook_status = 0;
}
#else
/* 4: not available on this platform. */
int lf_taskhook_install(void) { return lf_taskhook_status = 4; }
#endif
