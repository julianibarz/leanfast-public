/*
 * Static link only (LF_STATIC_LEAN=1, embed/build.rs): every lock call of the executable's C and C++ code
 * (`-Wl,--wrap=` on the pthread mutex and rwlock calls, libc++'s shared_mutex and the C++ static-init
 * guards) counts in `lf_locks_held`, per thread, while the lock is held. The careful stop refuses a thread
 * whose count is not 0 (lf_shim.c `lf_shim_stop_unsafe`), so a check thread is never left stopped with a
 * lock taken: Lean's C++ (the interpreter's symbol cache, timers, external classes), libc++ (std::mutex),
 * libuv, OpenSSL, mimalloc's abandoned lists, libunwind's caches, and any lock added later.
 *
 * The count changes here, after the lock is taken and after it is released. These functions are outside
 * the executable's Lean code (section lean_text), where a stop is refused anyway, so no instruction runs
 * with a lock held and the count at 0. Rust's own locks (futexes, not pthread) are not counted: Rust code
 * is outside lean_text as a whole.
 */
#include <stdint.h>

extern __thread unsigned lf_locks_held __attribute__((tls_model("initial-exec")));

static inline void held(int r) { if (r == 0) lf_locks_held++; }
static inline void freed(int r) { if (r == 0 && lf_locks_held) lf_locks_held--; }

#define WRAP1(name)                                                                               \
    int __real_##name(void *);                                                                     \
    int __wrap_##name(void *l) { int r = __real_##name(l); held(r); return r; }
#define WRAP2(name)                                                                               \
    int __real_##name(void *, const void *);                                                       \
    int __wrap_##name(void *l, const void *t) { int r = __real_##name(l, t); held(r); return r; }
WRAP1(pthread_mutex_lock)
WRAP1(pthread_mutex_trylock)
WRAP2(pthread_mutex_timedlock)
WRAP1(pthread_rwlock_rdlock)
WRAP1(pthread_rwlock_wrlock)
WRAP1(pthread_rwlock_tryrdlock)
WRAP1(pthread_rwlock_trywrlock)
WRAP2(pthread_rwlock_timedrdlock)
WRAP2(pthread_rwlock_timedwrlock)

int __real_pthread_mutex_unlock(void *);
int __wrap_pthread_mutex_unlock(void *m) { int r = __real_pthread_mutex_unlock(m); freed(r); return r; }
int __real_pthread_rwlock_unlock(void *);
int __wrap_pthread_rwlock_unlock(void *l) { int r = __real_pthread_rwlock_unlock(l); freed(r); return r; }

/* libc++'s shared_mutex and shared_timed_mutex: a shared or exclusive hold is a state word, not a pthread
   lock (their internal mutex is held only inside these calls). */
#define WRAP_SM(cls, fn, len, kind)                                                                \
    kind __real__ZNSt3__1##cls##len##fn##Ev(void *);                                               \
    kind __wrap__ZNSt3__1##cls##len##fn##Ev(void *s)
#define SM_LOCK(cls, len, fn) WRAP_SM(cls, fn, len, void) { __real__ZNSt3__1##cls##len##fn##Ev(s); lf_locks_held++; }
#define SM_TRY(cls, len, fn) WRAP_SM(cls, fn, len, _Bool) { _Bool ok = __real__ZNSt3__1##cls##len##fn##Ev(s); if (ok) lf_locks_held++; return ok; }
#define SM_UNLOCK(cls, len, fn) WRAP_SM(cls, fn, len, void) { __real__ZNSt3__1##cls##len##fn##Ev(s); if (lf_locks_held) lf_locks_held--; }
SM_LOCK(19__shared_mutex_base, 4, lock)
SM_LOCK(19__shared_mutex_base, 11, lock_shared)
SM_TRY(19__shared_mutex_base, 8, try_lock)
SM_TRY(19__shared_mutex_base, 15, try_lock_shared)
SM_UNLOCK(19__shared_mutex_base, 6, unlock)
SM_UNLOCK(19__shared_mutex_base, 13, unlock_shared)
SM_LOCK(18shared_timed_mutex, 4, lock)
SM_LOCK(18shared_timed_mutex, 11, lock_shared)
SM_TRY(18shared_timed_mutex, 8, try_lock)
SM_TRY(18shared_timed_mutex, 15, try_lock_shared)
SM_UNLOCK(18shared_timed_mutex, 6, unlock)
SM_UNLOCK(18shared_timed_mutex, 13, unlock_shared)

/* A function-local static being initialised: the thread that runs the initialiser holds the guard
   (others wait in __cxa_guard_acquire) from acquire returning 1 until release or abort. */
int __real___cxa_guard_acquire(uint64_t *);
void __real___cxa_guard_release(uint64_t *);
void __real___cxa_guard_abort(uint64_t *);
int __wrap___cxa_guard_acquire(uint64_t *g) { int r = __real___cxa_guard_acquire(g); if (r) lf_locks_held++; return r; }
void __wrap___cxa_guard_release(uint64_t *g) { __real___cxa_guard_release(g); if (lf_locks_held) lf_locks_held--; }
void __wrap___cxa_guard_abort(uint64_t *g) { __real___cxa_guard_abort(g); if (lf_locks_held) lf_locks_held--; }
