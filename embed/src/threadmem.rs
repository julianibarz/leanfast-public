//! The embedded engine's side of `lf_core::threadmem`: which check a thread works for, in either of
//! two forms of the runtime hook that makes Lean's pool tasks inherit it, and a log of the per-check
//! figures for measurements.
//!
//! - A Lean runtime built with shim/lean-819816b-task-check-tag.patch keeps the tag itself (per
//!   thread, copied into each task when it is created, set on the worker while it runs the task).
//!   Its observer reports every change to `lf_core::threadmem::switch`.
//! - The stock dynamic runtime (x86-64 Linux only): shim/lf_taskhook.c points the runtime's calls of
//!   its internal `alloc_task` at a wrapper, in memory, before Lean starts. `LF_TASK_HOOK=0` turns
//!   it off.
//!
//! Either way the host says what its own threads work for with `work_for`.

use lf_core::threadmem::{self, Sampler};
use std::io::Write;
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
use std::time::Instant;

/// `lean_task_check_set` of a patched runtime, or 0.
static RUNTIME_SET: AtomicUsize = AtomicUsize::new(0);

extern "C" fn observe(id: u64) {
    threadmem::switch(id);
    // SAFETY: lean/nativehook.c; thread-local and atomic counters only.
    unsafe { lf_native_on_switch(id) };
}

extern "C" {
    /// lean/nativehook.c: heartbeats per check (native library code, docs/native-libs.md).
    fn lf_native_on_switch(id: u64);
}

/// GMP's allocation through the runtime's park check, while installed (`install_gmp_hook`).
static GMP_HOOKED: AtomicUsize = AtomicUsize::new(0);
/// `lean_alloc_slow_path`, `__gmp_default_allocate`, `__gmp_default_reallocate`.
static GMP_FNS: [AtomicUsize; 3] = [AtomicUsize::new(0), AtomicUsize::new(0), AtomicUsize::new(0)];

extern "C" fn gmp_allocate(size: usize) -> *mut std::ffi::c_void {
    // SAFETY: set together in `install_gmp_hook` before this is reachable; the runtime's and GMP's
    // own signatures.
    unsafe {
        let slow: extern "C" fn() = std::mem::transmute(GMP_FNS[0].load(SeqCst));
        slow();
        let alloc: extern "C" fn(usize) -> *mut std::ffi::c_void = std::mem::transmute(GMP_FNS[1].load(SeqCst));
        alloc(size)
    }
}

extern "C" fn gmp_reallocate(p: *mut std::ffi::c_void, old: usize, new: usize) -> *mut std::ffi::c_void {
    // SAFETY: as in `gmp_allocate`.
    unsafe {
        let slow: extern "C" fn() = std::mem::transmute(GMP_FNS[0].load(SeqCst));
        slow();
        let realloc: extern "C" fn(*mut std::ffi::c_void, usize, usize) -> *mut std::ffi::c_void =
            std::mem::transmute(GMP_FNS[2].load(SeqCst));
        realloc(p, old, new)
    }
}

/// Big-Nat limbs come from GMP, which allocates with glibc's malloc (the runtime never sets GMP's
/// memory functions), past the hook on mimalloc's slow path: a given-up check growing a big Nat was
/// never parked. Here GMP's allocate and reallocate call the runtime's `lean_alloc_slow_path` first
/// (the park check only: the thread's check tag, the host's `lf_alloc_slow_hook`, the deferral
/// rules; no heartbeat, no allocation count), then GMP's own defaults, which call glibc's malloc and
/// realloc and fail as stock does. Freeing is not touched: GMP's default free (glibc's free) frees
/// limbs allocated before or after this, and both functions keep allocating from glibc.
///
/// Before Lean starts, and only when the runtime has the park check (series patch 5) and GMP still
/// has its defaults. `LF_GMP_HOOK=0` turns it off. Sets `__gmp_allocate_func` /
/// `__gmp_reallocate_func` as `mp_set_memory_functions` does (that function is not linked in).
fn install_gmp_hook() {
    if std::env::var_os("LF_GMP_HOOK").is_some_and(|v| v == "0") {
        return;
    }
    // SAFETY: lookups by name; GMP's globals are function pointers of these signatures.
    unsafe {
        let sym = |n: &std::ffi::CStr| libc::dlsym(libc::RTLD_DEFAULT, n.as_ptr());
        let slow = sym(c"lean_alloc_slow_path");
        let (def_alloc, def_realloc) = (sym(c"__gmp_default_allocate"), sym(c"__gmp_default_reallocate"));
        let (alloc_func, realloc_func) = (sym(c"__gmp_allocate_func"), sym(c"__gmp_reallocate_func"));
        if [slow, def_alloc, def_realloc, alloc_func, realloc_func].iter().any(|p| p.is_null()) {
            return;
        }
        let alloc_func = alloc_func as *mut *mut libc::c_void;
        let realloc_func = realloc_func as *mut *mut libc::c_void;
        if *alloc_func != def_alloc || *realloc_func != def_realloc {
            return;
        }
        GMP_FNS[0].store(slow as usize, SeqCst);
        GMP_FNS[1].store(def_alloc as usize, SeqCst);
        GMP_FNS[2].store(def_realloc as usize, SeqCst);
        *alloc_func = gmp_allocate as *mut libc::c_void;
        *realloc_func = gmp_reallocate as *mut libc::c_void;
        GMP_HOOKED.store(1, SeqCst);
    }
}

/// Whether GMP's allocations go through the runtime's park check (`install_gmp_hook`).
pub fn gmp_hooked() -> bool {
    GMP_HOOKED.load(SeqCst) != 0
}

/// `mi_option_purge_delay` in mimalloc's `mi_option_e` (2.x: the order is fixed; options are only
/// appended or deprecated in place).
const MI_OPTION_PURGE_DELAY: libc::c_int = 15;
/// The purge delay set at start (`set_purge_delay`), or `i64::MIN` when mimalloc's options are not
/// there (lr-alloc replaces mimalloc's allocation; the options may still be linked, unused).
static PURGE_DELAY_MS: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(i64::MIN);

/// mimalloc gives freed pages back to the system 10 ms after they empty (its default purge delay)
/// and faults them in again on the next allocation: a check that churns through arrays touches
/// many times what it holds, and the per-check figure (what its threads touched) counts every one.
/// A delay of 1000 ms keeps pages that are reused within a second: the footprint still falls within
/// about a second of memory being freed (so it stays a reading of live memory, not a high-water
/// mark, which -1, no purging at all, would make it), and most of the churn's faults are gone.
/// `LF_MI_PURGE_DELAY_MS` sets another value (-1 for experiments only). Before Lean starts; mimalloc
/// reads the option at each purge, so setting it now takes effect.
fn set_purge_delay() {
    let ms = std::env::var("LF_MI_PURGE_DELAY_MS").ok().and_then(|v| v.trim().parse::<i64>().ok()).unwrap_or(1000);
    // SAFETY: lookups by name; mimalloc's `void mi_option_set(mi_option_t, long)` and
    // `long mi_option_get(mi_option_t)`.
    unsafe {
        let set = libc::dlsym(libc::RTLD_DEFAULT, c"mi_option_set".as_ptr());
        let get = libc::dlsym(libc::RTLD_DEFAULT, c"mi_option_get".as_ptr());
        if set.is_null() || get.is_null() {
            return;
        }
        let set: extern "C" fn(libc::c_int, libc::c_long) = std::mem::transmute(set);
        let get: extern "C" fn(libc::c_int) -> libc::c_long = std::mem::transmute(get);
        set(MI_OPTION_PURGE_DELAY, ms as libc::c_long);
        PURGE_DELAY_MS.store(get(MI_OPTION_PURGE_DELAY) as i64, SeqCst);
    }
}

/// mimalloc's purge delay as set at start, if mimalloc's options are there.
pub fn purge_delay_ms() -> Option<i64> {
    Some(PURGE_DELAY_MS.load(SeqCst)).filter(|v| *v != i64::MIN)
}

/// Before Lean starts: the runtime's own tag if it has one, else the in-memory patch (unless
/// `LF_TASK_HOOK=0`). Whether pool tasks are covered goes to `threadmem::set_pool_covered`. GMP's
/// allocations through the park check (`install_gmp_hook`); mimalloc's purge delay
/// (`set_purge_delay`).
pub fn install() {
    set_purge_delay();
    install_gmp_hook();
    // SAFETY: lookups by name; the signatures are those of the runtime patch.
    unsafe {
        let set = libc::dlsym(libc::RTLD_DEFAULT, c"lean_task_check_set".as_ptr());
        let observer = libc::dlsym(libc::RTLD_DEFAULT, c"lean_task_check_set_observer".as_ptr());
        if !set.is_null() && !observer.is_null() {
            let register: extern "C" fn(extern "C" fn(u64)) = std::mem::transmute(observer);
            register(observe);
            RUNTIME_SET.store(set as usize, SeqCst);
            threadmem::set_pool_covered(true);
            crate::reclaim::install(true);
            return;
        }
        if std::env::var_os("LF_TASK_HOOK").is_none_or(|v| v != "0") {
            threadmem::set_pool_covered(lf_taskhook_install() == 0);
        }
    }
}

/// The calling thread works for check `id` (0: none) from now on, and so do the tasks it creates.
/// Returns the previous check, to be passed back when the work ends. No allocation.
pub fn work_for(id: u64) -> u64 {
    match RUNTIME_SET.load(SeqCst) {
        0 => threadmem::switch(id),
        f => {
            // SAFETY: `lean_task_check_set(uint64_t) -> uint64_t` of the patched runtime.
            let set: extern "C" fn(u64) -> u64 = unsafe { std::mem::transmute(f) };
            set(id)
        }
    }
}

/// The runtime's allocation slow path asks this (the patched runtime holds a weak reference;
/// called only for a nonzero check tag, with the calling thread's tag): nonzero parks the thread for
/// good, the runtime doing the parking. A thread of a check that was cancelled and given up
/// (`lf_core::threadmem::give_up`) is parked, so that it stops growing the process. Lock-free,
/// allocation-free.
#[no_mangle]
pub extern "C" fn lf_alloc_slow_hook(check_tag: u64) -> std::os::raw::c_int {
    // Not while it holds a lock (static link: lf_locks.c counts the pthread, shared-mutex and
    // static-init guard calls; `Std.Mutex` too): parked there, every thread that wants that lock
    // would wait for good. It parks at a later slow path, with nothing held. (A taken Lean reference,
    // `IO.Ref.modify` over an allocation, the runtime defers itself: lr_refs' take enters
    // `lean_alloc_park_defer`, its set leaves it.)
    // SAFETY: embed/shim/lf_shim.c; reads a thread-local counter.
    if check_tag != 0 && unsafe { lf_shim_holds() } != 0 {
        threadmem::park_deferred_held(check_tag);
        return 0;
    }
    threadmem::park_on_alloc(check_tag) as std::os::raw::c_int
}

extern "C" {
    /// embed/shim/lf_shim.c: the counted locks the calling thread holds now (0 in a dynamic link).
    fn lf_shim_holds() -> u32;
}

/// The check the calling thread works for (0: none). For Lean code that starts a task: the task
/// passes it to `lf_tm_switch`.
#[no_mangle]
pub extern "C" fn lf_tm_current() -> u64 {
    threadmem::current()
}

/// The calling thread works for check `id` from now on; returns the check it worked for, to be
/// passed back when the work ends.
#[no_mangle]
pub extern "C" fn lf_tm_switch(id: u64) -> u64 {
    work_for(id)
}

extern "C" {
    /// embed/shim/lf_taskhook.c: makes pool tasks work for the check that created them.
    pub fn lf_taskhook_install() -> i32;
    static lf_taskhook_status: i32;
}

/// Whether pool tasks are counted for the check that created them, and if not, why.
pub fn task_hook() -> Result<(), &'static str> {
    if RUNTIME_SET.load(SeqCst) != 0 {
        return Ok(());
    }
    match unsafe { lf_taskhook_status } {
        0 => Ok(()),
        1 => Err("the runtime's task functions are not the expected code"),
        2 => Err("no memory for the jump stub near libleanshared"),
        3 => Err("the runtime's code could not be made writable"),
        4 => Err("not available on this platform"),
        5 => Err("static link with a runtime that has no task-check tag (lean_task_check_set)"),
        _ => Err("turned off (LF_TASK_HOOK=0)"),
    }
}

/// `LF_THREADMEM_LOG=FILE`: one JSON line per round of the memory thread (every 200 ms while checks
/// run) with the engine's figure and the threads' figure of every check.
pub struct MemLog {
    out: std::fs::File,
    sampler: Sampler,
    epoch: Instant,
    page: u64,
}

impl MemLog {
    pub fn from_env() -> Option<MemLog> {
        let path = std::env::var_os("LF_THREADMEM_LOG")?;
        let out = std::fs::OpenOptions::new().create(true).append(true).open(path).ok()?;
        Some(MemLog { out, sampler: Sampler::new(), epoch: Instant::now(), page: threadmem::page_size() })
    }

    pub fn round(&mut self, engine: impl Iterator<Item = (u64, u64)>) {
        let engine: Vec<(u64, u64)> = engine.collect();
        let t0 = Instant::now();
        let growth = self.sampler.sample();
        let cost_us = t0.elapsed().as_micros();
        let mb = |b: u64| (b as f64 / 1048576.0 * 10.0).round() / 10.0;
        let mut checks = Vec::new();
        let mut ids: Vec<u64> = engine.iter().map(|e| e.0).chain(growth.iter().map(|g| g.id)).collect();
        ids.sort_unstable();
        ids.dedup();
        for id in ids {
            let e = engine.iter().find(|e| e.0 == id).map(|e| mb(e.1).to_string()).unwrap_or("null".into());
            let g = growth.iter().find(|g| g.id == id);
            let (t, d, n, ended) = g.map(|g| (mb(g.bytes).to_string(), mb(g.delta).to_string(), g.threads, g.ended)).unwrap_or(("null".into(), "null".into(), 0, false));
            checks.push(format!("{{\"id\":{id},\"engine_mb\":{e},\"thread_mb\":{t},\"delta_mb\":{d},\"threads\":{n},\"ended\":{ended}}}"));
        }
        let proc_faults = threadmem::thread_faults(0).unwrap_or(0);
        let line = format!(
            "{{\"t_ms\":{},\"footprint_mb\":{},\"proc_faulted_mb\":{},\"charged_total_mb\":{},\"anon_huge_mb\":{},\"sample_us\":{cost_us},\"checks\":[{}]}}\n",
            self.epoch.elapsed().as_millis(),
            mb(crate::footprint::lf_host_footprint()),
            mb(proc_faults * self.page),
            mb(threadmem::charged_bytes_total()),
            mb(anon_huge()),
            checks.join(",")
        );
        let _ = self.out.write_all(line.as_bytes());
    }
}

fn anon_huge() -> u64 {
    let s = std::fs::read_to_string("/proc/self/smaps_rollup").unwrap_or_default();
    s.lines()
        .find(|l| l.starts_with("AnonHugePages:"))
        .and_then(|l| l.split_whitespace().nth(1)?.parse::<u64>().ok())
        .map_or(0, |kb| kb * 1024)
}
